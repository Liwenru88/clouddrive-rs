use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use md5::{Digest as Md5Digest, Md5};
use sha1::Sha1;
use tracing::{debug, error, info, warn};
use vfs_core::{
    FileHashes, MemoryPoolGuard, NodeKind, UploadPayload, VfsEngine, VfsError, VfsEvent, VfsNode,
    VfsResult,
};

use crate::inode::InodeTable;

/// macOS 临时垃圾文件（`._*` / `.DS_Store`）在内存暂存池中的最低保留宽限期，
/// 避免访达复制收尾阶段读取或 `setattr` 临时资源分叉时过早遭遇 `ESTALE`
const JUNK_MIN_RETENTION: Duration = Duration::from_secs(10);
/// 超限拒收提示的去重窗口（防止访达连续重试写入同一超限文件造成通知风暴）
const REJECT_EVENT_DEDUP_WINDOW: Duration = Duration::from_secs(5);
/// 超限条目残余清理时间（确保访达取消/清理期间后续残片快速拿到 `EFBIG` 后自动回收）
const REJECTED_CLEANUP_DELAY: Duration = Duration::from_secs(5);

/// 暂存文件状态快照（供 `getattr` / `lookup` / `readdir` 实时读取，不持有长锁）
#[derive(Debug, Clone)]
pub struct StagedSnapshot {
    pub ino: u64,
    pub mount_id: String,
    pub parent_path: String,
    pub file_name: String,
    pub virtual_path: String,
    pub size: u64,
    pub modified_at: DateTime<Utc>,
    pub discard_on_commit: bool,
}

impl StagedSnapshot {
    pub fn to_vfs_node(&self) -> VfsNode {
        VfsNode {
            id: format!("staged:{}", self.ino),
            parent_id: self.parent_path.clone(),
            name: self.file_name.clone(),
            kind: NodeKind::File,
            size: self.size,
            modified_at: Some(self.modified_at),
            hash: None,
            extra: HashMap::new(),
        }
    }
}

struct StagedEntry {
    ino: u64,
    mount_id: String,
    parent_path: String,
    file_name: String,
    virtual_path: String,
    /// 纯内存写入缓冲（彻底 0 临时文件落盘）
    buf: Vec<u8>,
    /// 上传期间保留零拷贝 `Bytes` 视图，供 OS 在上传完成前仍可安全 `read_at`
    uploading_bytes: Option<Bytes>,
    /// 已在全局内存配额池中预约并计入 `pool_used` 的字节数
    reserved_bytes: u64,
    /// 是否严格顺序追加写（满足时可直接复用增量计算的 MD5/SHA1，免二次扫描）
    is_sequential: bool,
    md5: Md5,
    sha1: Sha1,
    size: u64,
    modified_at: DateTime<Utc>,
    generation: u64,
    discard_on_commit: bool,
    overwrite_existing: bool,
    uploading: bool,
    /// 超限拒收标记：立即释放内存并阻断后续残片写入与定时提交
    rejected: bool,
    rejected_limit: u64,
    rejected_reason: Option<String>,
}

impl StagedEntry {
    fn snapshot(&self) -> StagedSnapshot {
        StagedSnapshot {
            ino: self.ino,
            mount_id: self.mount_id.clone(),
            parent_path: self.parent_path.clone(),
            file_name: self.file_name.clone(),
            virtual_path: self.virtual_path.clone(),
            size: self.size,
            modified_at: self.modified_at,
            discard_on_commit: self.discard_on_commit,
        }
    }
}

/// 纯内存写暂存池（供 NFSv3 与 macFUSE 共享，零本地临时磁盘写入）
///
/// 核心机制：
/// 1. 写入请求全程驻留内存 `Vec<u8>`，受单文件上限（默认 256 MiB）与总内存池上限（默认 1 GiB）双重红线保护；
/// 2. 顺序写期间同步增量计算 MD5 / SHA1，提交时零拷贝转为 `Bytes` 连同预计算哈希直传云盘；
/// 3. 一旦超限：立即清空内存并原子归还配额，标记 `rejected`，返回 `VfsError::PayloadTooLarge`（FUSE=`EFBIG` / NFS=`NFS3ERR_FBIG`），
///    并经 5 秒防抖广播 `VfsEvent::UploadRejected` 引导用户改用软件原生拖放或访达右键零落盘流式上传；
/// 4. 对 macOS `._*` / `.DS_Store` 垃圾文件同样纯内存吸收并在宽限期后静默丢弃归还配额。
pub struct WriteStagingStore {
    engine: Arc<VfsEngine>,
    inodes: Arc<InodeTable>,
    entries: RwLock<HashMap<u64, StagedEntry>>,
    pool_used: Arc<AtomicU64>,
    reject_dedup: Mutex<HashMap<(String, String), Instant>>,
}

impl WriteStagingStore {
    pub fn new(engine: Arc<VfsEngine>, inodes: Arc<InodeTable>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            inodes,
            entries: RwLock::new(HashMap::new()),
            pool_used: Arc::new(AtomicU64::new(0)),
            reject_dedup: Mutex::new(HashMap::new()),
        })
    }

    /// 返回当前挂载盘纯内存暂存与在途内存上传合计占用的配额字节数
    pub fn pool_used_bytes(&self) -> u64 {
        self.pool_used.load(Ordering::Acquire)
    }

    /// CAS 原子申请全局内存池增量配额；超限返回 `false`
    fn try_reserve_quota(&self, delta: u64, pool_limit: u64) -> bool {
        if delta == 0 {
            return true;
        }
        let mut cur = self.pool_used.load(Ordering::Acquire);
        loop {
            let Some(next) = cur.checked_add(delta) else {
                return false;
            };
            if next > pool_limit {
                return false;
            }
            match self.pool_used.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    fn release_quota(&self, bytes: u64) {
        if bytes > 0 {
            let _ = self
                .pool_used
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_sub(bytes))
                });
        }
    }

    fn emit_rejected_dedup(
        &self,
        mount_id: &str,
        parent_path: &str,
        virtual_path: &str,
        file_name: &str,
        observed_bytes: u64,
        limit_bytes: u64,
        reason: &str,
    ) {
        let key = (mount_id.to_string(), virtual_path.to_string());
        let should_emit = if let Ok(mut dedup) = self.reject_dedup.lock() {
            let now = Instant::now();
            dedup.retain(|_, ts| now.duration_since(*ts) < REJECT_EVENT_DEDUP_WINDOW);
            if dedup.contains_key(&key) {
                false
            } else {
                dedup.insert(key, now);
                true
            }
        } else {
            true
        };

        if should_emit {
            warn!(
                mount_id = %mount_id,
                path = %virtual_path,
                observed_bytes,
                limit_bytes,
                "挂载盘内存直传超限已拦截: {reason}"
            );
            self.engine.emit_event(VfsEvent::UploadRejected {
                mount_id: mount_id.to_string(),
                parent_path: parent_path.to_string(),
                file_name: file_name.to_string(),
                observed_bytes,
                limit_bytes,
                reason: reason.to_string(),
            });
        }
    }

    fn schedule_rejected_cleanup(self: &Arc<Self>, ino: u64) {
        let store = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(REJECTED_CLEANUP_DELAY).await;
            let removed_reserved = store
                .entries
                .write()
                .ok()
                .and_then(|mut map| {
                    if map.get(&ino).is_some_and(|e| e.rejected) {
                        map.remove(&ino).map(|e| e.reserved_bytes)
                    } else {
                        None
                    }
                });
            if let Some(res) = removed_reserved {
                store.release_quota(res);
                store.inodes.remove_ino(ino);
            }
        });
    }

    pub async fn create_staged(
        self: &Arc<Self>,
        ino: u64,
        mount_id: String,
        parent_path: String,
        file_name: String,
        discard_on_commit: bool,
        overwrite_existing: bool,
        auto_debounce: Option<Duration>,
    ) -> VfsResult<StagedSnapshot> {
        let virtual_path = InodeTable::join_child_path(&parent_path, &file_name);
        let now = Utc::now();
        let entry = StagedEntry {
            ino,
            mount_id,
            parent_path,
            file_name,
            virtual_path,
            buf: Vec::new(),
            uploading_bytes: None,
            reserved_bytes: 0,
            is_sequential: true,
            md5: Md5::new(),
            sha1: Sha1::new(),
            size: 0,
            modified_at: now,
            generation: 1,
            discard_on_commit,
            overwrite_existing,
            uploading: false,
            rejected: false,
            rejected_limit: 0,
            rejected_reason: None,
        };
        let snap = entry.snapshot();

        let prev_reserved = {
            let mut guard = self
                .entries
                .write()
                .map_err(|_| VfsError::Internal("staging 锁中毒".to_string()))?;
            guard.insert(ino, entry).map(|prev| prev.reserved_bytes)
        };
        if let Some(old_bytes) = prev_reserved {
            self.release_quota(old_bytes);
        }

        if let Some(delay) = auto_debounce {
            let effective = if discard_on_commit {
                delay.max(JUNK_MIN_RETENTION)
            } else {
                delay
            };
            self.schedule_debounced_commit(ino, 1, effective);
        }

        Ok(snap)
    }

    pub fn get_by_ino(&self, ino: u64) -> Option<StagedSnapshot> {
        self.entries
            .read()
            .ok()
            .and_then(|map| map.get(&ino).filter(|e| !e.rejected).map(StagedEntry::snapshot))
    }

    /// 判断该 inode 是否已因超出内存上传红线被拒收，防止 FUSE/NFS 后续残片重试误重建条目
    pub fn is_rejected(&self, ino: u64) -> bool {
        self.entries
            .read()
            .ok()
            .and_then(|map| map.get(&ino).map(|e| e.rejected))
            .unwrap_or(false)
    }

    pub fn get_by_path(&self, mount_id: &str, virtual_path: &str) -> Option<StagedSnapshot> {
        self.entries.read().ok().and_then(|map| {
            map.values()
                .find(|e| !e.rejected && e.mount_id == mount_id && e.virtual_path == virtual_path)
                .map(StagedEntry::snapshot)
        })
    }

    /// 列出指定父目录下所有非垃圾且未被拒收的暂存条目（用于在 `readdir` 中合并展示）
    pub fn list_in_dir(&self, mount_id: &str, parent_path: &str) -> Vec<StagedSnapshot> {
        self.entries
            .read()
            .ok()
            .map(|map| {
                map.values()
                    .filter(|e| {
                        !e.rejected
                            && !e.discard_on_commit
                            && e.mount_id == mount_id
                            && e.parent_path == parent_path
                    })
                    .map(StagedEntry::snapshot)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 在指定偏移写入纯内存缓冲；超出单文件或全局内存池上限时立即拒收、释放内存并广播引导事件
    pub async fn write_at(
        self: &Arc<Self>,
        ino: u64,
        offset: u64,
        data: &[u8],
        debounce: Option<Duration>,
    ) -> VfsResult<StagedSnapshot> {
        let perf = self.engine.get_performance_settings().await;
        let max_file_bytes = perf.mount_upload_max_file_bytes.max(1024 * 1024);
        let pool_limit_bytes = perf.mount_upload_memory_pool_bytes.max(max_file_bytes);

        let new_end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| VfsError::InvalidPath("写入偏移溢出".to_string()))?;

        let outcome: Result<(StagedSnapshot, u64, bool), (String, String, String, String, u64, String)> = {
            let mut guard = self
                .entries
                .write()
                .map_err(|_| VfsError::Internal("staging 锁中毒".to_string()))?;
            let entry = guard
                .get_mut(&ino)
                .ok_or_else(|| VfsError::NotFound(format!("未找到暂存文件 ino={ino}")))?;

            if entry.rejected {
                let reason = entry
                    .rejected_reason
                    .clone()
                    .unwrap_or_else(|| "文件超过挂载盘纯内存直传上限".to_string());
                return Err(VfsError::PayloadTooLarge {
                    file_name: entry.file_name.clone(),
                    observed_bytes: new_end,
                    limit_bytes: entry.rejected_limit.max(max_file_bytes),
                    reason,
                });
            }

            // 1. 校验单文件纯内存上限
            if !entry.discard_on_commit && new_end > max_file_bytes {
                let freed = entry.reserved_bytes;
                entry.reserved_bytes = 0;
                entry.buf = Vec::new();
                entry.uploading_bytes = None;
                entry.size = 0;
                entry.rejected = true;
                entry.rejected_limit = max_file_bytes;
                let reason = format!(
                    "超过挂载盘单文件纯内存上限（{} MiB），请拖入 SkyDock 窗口或使用访达右键「上传到 SkyDock」流式上传",
                    max_file_bytes / (1024 * 1024)
                );
                entry.rejected_reason = Some(reason.clone());
                self.release_quota(freed);
                Err((
                    entry.mount_id.clone(),
                    entry.parent_path.clone(),
                    entry.virtual_path.clone(),
                    entry.file_name.clone(),
                    max_file_bytes,
                    reason,
                ))
            } else {
                // 若正在上传且又有新写入，先将旧视图拷回可写 Vec 以便继续修改
                if entry.buf.is_empty() && entry.uploading_bytes.is_some() {
                    if let Some(ref bytes) = entry.uploading_bytes {
                        let extra = bytes.len() as u64;
                        if !self.try_reserve_quota(extra, pool_limit_bytes) {
                            let reason = format!(
                                "挂载盘并发内存上传池已满（上限 {} MiB），请改用软件或访达右键流式上传",
                                pool_limit_bytes / (1024 * 1024)
                            );
                            return Err(VfsError::PayloadTooLarge {
                                file_name: entry.file_name.clone(),
                                observed_bytes: new_end,
                                limit_bytes: pool_limit_bytes,
                                reason,
                            });
                        }
                        entry.reserved_bytes = entry.reserved_bytes.saturating_add(extra);
                        entry.buf = bytes.to_vec();
                        entry.is_sequential = false;
                    }
                }

                let target_len = (new_end as usize).max(entry.buf.len());
                let delta = (target_len as u64).saturating_sub(entry.reserved_bytes);
                if delta > 0 && !self.try_reserve_quota(delta, pool_limit_bytes) {
                    let freed = entry.reserved_bytes;
                    entry.reserved_bytes = 0;
                    entry.buf = Vec::new();
                    entry.uploading_bytes = None;
                    entry.size = 0;
                    entry.rejected = true;
                    entry.rejected_limit = pool_limit_bytes;
                    let reason = format!(
                        "挂载盘并发内存上传池已满（上限 {} MiB），请改用 SkyDock 窗口拖放或访达右键流式上传",
                        pool_limit_bytes / (1024 * 1024)
                    );
                    entry.rejected_reason = Some(reason.clone());
                    self.release_quota(freed);
                    Err((
                        entry.mount_id.clone(),
                        entry.parent_path.clone(),
                        entry.virtual_path.clone(),
                        entry.file_name.clone(),
                        pool_limit_bytes,
                        reason,
                    ))
                } else {
                    entry.reserved_bytes = entry.reserved_bytes.saturating_add(delta);
                    let off = offset as usize;
                    if off == entry.buf.len() {
                        entry.buf.extend_from_slice(data);
                        if entry.is_sequential {
                            entry.md5.update(data);
                            entry.sha1.update(data);
                        }
                    } else {
                        entry.is_sequential = false;
                        if target_len > entry.buf.len() {
                            entry.buf.resize(target_len, 0);
                        }
                        entry.buf[off..off + data.len()].copy_from_slice(data);
                    }

                    entry.size = entry.buf.len() as u64;
                    entry.modified_at = Utc::now();
                    entry.generation = entry.generation.saturating_add(1);
                    Ok((entry.snapshot(), entry.generation, entry.discard_on_commit))
                }
            }
        };

        match outcome {
            Ok((snap, gen_num, is_junk)) => {
                if let Some(delay) = debounce {
                    let effective = if is_junk {
                        delay.max(JUNK_MIN_RETENTION)
                    } else {
                        delay
                    };
                    self.schedule_debounced_commit(ino, gen_num, effective);
                }
                Ok(snap)
            }
            Err((mount_id, parent_path, virtual_path, file_name, limit_bytes, reason)) => {
                self.emit_rejected_dedup(
                    &mount_id,
                    &parent_path,
                    &virtual_path,
                    &file_name,
                    new_end,
                    limit_bytes,
                    &reason,
                );
                self.schedule_rejected_cleanup(ino);
                Err(VfsError::PayloadTooLarge {
                    file_name,
                    observed_bytes: new_end,
                    limit_bytes,
                    reason,
                })
            }
        }
    }

    pub async fn truncate(
        self: &Arc<Self>,
        ino: u64,
        new_size: u64,
        debounce: Option<Duration>,
    ) -> VfsResult<StagedSnapshot> {
        let perf = self.engine.get_performance_settings().await;
        let max_file_bytes = perf.mount_upload_max_file_bytes.max(1024 * 1024);
        let pool_limit_bytes = perf.mount_upload_memory_pool_bytes.max(max_file_bytes);

        let outcome: Result<(StagedSnapshot, u64, bool), (String, String, String, String, u64, String)> = {
            let mut guard = self
                .entries
                .write()
                .map_err(|_| VfsError::Internal("staging 锁中毒".to_string()))?;
            let entry = guard
                .get_mut(&ino)
                .ok_or_else(|| VfsError::NotFound(format!("未找到暂存文件 ino={ino}")))?;

            if entry.rejected {
                let reason = entry
                    .rejected_reason
                    .clone()
                    .unwrap_or_else(|| "文件超过挂载盘纯内存直传上限".to_string());
                return Err(VfsError::PayloadTooLarge {
                    file_name: entry.file_name.clone(),
                    observed_bytes: new_size,
                    limit_bytes: entry.rejected_limit.max(max_file_bytes),
                    reason,
                });
            }

            if !entry.discard_on_commit && new_size > max_file_bytes {
                let freed = entry.reserved_bytes;
                entry.reserved_bytes = 0;
                entry.buf = Vec::new();
                entry.uploading_bytes = None;
                entry.size = 0;
                entry.rejected = true;
                entry.rejected_limit = max_file_bytes;
                let reason = format!(
                    "预分配大小超过挂载盘单文件纯内存上限（{} MiB），请改用软件拖放或访达右键「上传到 SkyDock」流式上传",
                    max_file_bytes / (1024 * 1024)
                );
                entry.rejected_reason = Some(reason.clone());
                self.release_quota(freed);
                Err((
                    entry.mount_id.clone(),
                    entry.parent_path.clone(),
                    entry.virtual_path.clone(),
                    entry.file_name.clone(),
                    max_file_bytes,
                    reason,
                ))
            } else {
                let cur_reserved = entry.reserved_bytes;
                if new_size > cur_reserved {
                    let delta = new_size - cur_reserved;
                    if !self.try_reserve_quota(delta, pool_limit_bytes) {
                        let freed = entry.reserved_bytes;
                        entry.reserved_bytes = 0;
                        entry.buf = Vec::new();
                        entry.uploading_bytes = None;
                        entry.size = 0;
                        entry.rejected = true;
                        entry.rejected_limit = pool_limit_bytes;
                        let reason = format!(
                            "挂载盘并发内存上传池已满（上限 {} MiB），请改用软件或访达右键流式上传",
                            pool_limit_bytes / (1024 * 1024)
                        );
                        entry.rejected_reason = Some(reason.clone());
                        self.release_quota(freed);
                        return Err(VfsError::PayloadTooLarge {
                            file_name: entry.file_name.clone(),
                            observed_bytes: new_size,
                            limit_bytes: pool_limit_bytes,
                            reason,
                        });
                    }
                    entry.reserved_bytes = new_size;
                } else if new_size < cur_reserved {
                    let release = cur_reserved - new_size;
                    self.release_quota(release);
                    entry.reserved_bytes = new_size;
                }

                entry.buf.resize(new_size as usize, 0);
                if new_size == 0 {
                    entry.is_sequential = true;
                    entry.md5 = Md5::new();
                    entry.sha1 = Sha1::new();
                } else {
                    entry.is_sequential = false;
                }
                entry.size = new_size;
                entry.modified_at = Utc::now();
                entry.generation = entry.generation.saturating_add(1);
                Ok((entry.snapshot(), entry.generation, entry.discard_on_commit))
            }
        };

        match outcome {
            Ok((snap, gen_num, is_junk)) => {
                if let Some(delay) = debounce {
                    let effective = if is_junk {
                        delay.max(JUNK_MIN_RETENTION)
                    } else {
                        delay
                    };
                    self.schedule_debounced_commit(ino, gen_num, effective);
                }
                Ok(snap)
            }
            Err((mount_id, parent_path, virtual_path, file_name, limit_bytes, reason)) => {
                self.emit_rejected_dedup(
                    &mount_id,
                    &parent_path,
                    &virtual_path,
                    &file_name,
                    new_size,
                    limit_bytes,
                    &reason,
                );
                self.schedule_rejected_cleanup(ino);
                Err(VfsError::PayloadTooLarge {
                    file_name,
                    observed_bytes: new_size,
                    limit_bytes,
                    reason,
                })
            }
        }
    }

    pub async fn read_at(&self, ino: u64, offset: u64, count: usize) -> VfsResult<(Vec<u8>, bool)> {
        let guard = self
            .entries
            .read()
            .map_err(|_| VfsError::Internal("staging 锁中毒".to_string()))?;
        let entry = guard
            .get(&ino)
            .filter(|e| !e.rejected)
            .ok_or_else(|| VfsError::NotFound(format!("未找到暂存文件 ino={ino}")))?;

        let slice: &[u8] = if !entry.buf.is_empty() || entry.uploading_bytes.is_none() {
            &entry.buf
        } else {
            entry.uploading_bytes.as_deref().unwrap_or(&[])
        };
        let total_size = slice.len() as u64;
        if offset >= total_size || count == 0 {
            return Ok((Vec::new(), true));
        }
        let start = offset as usize;
        let end = (offset.saturating_add(count as u64).min(total_size)) as usize;
        let eof = (end as u64) >= total_size;
        Ok((slice[start..end].to_vec(), eof))
    }

    /// 递增代次（用于 macFUSE FSKit 在 `CREATE -> RELEASE` 后 3ms 立刻发起 `OPEN(O_WRONLY)` 时取消 0 字节延迟提交）
    pub fn touch_generation(&self, ino: u64) {
        if let Ok(mut guard) = self.entries.write() {
            if let Some(entry) = guard.get_mut(&ino) {
                if !entry.rejected {
                    entry.generation = entry.generation.saturating_add(1);
                }
            }
        }
    }

    /// 延迟防抖提交（用于 macFUSE FSKit 的 `CREATE -> 立即 RELEASE(size=0)` 与 macOS 隐藏垃圾文件宽限保留）
    pub fn schedule_deferred_commit(self: &Arc<Self>, ino: u64, delay: Duration) {
        let info = self.entries.read().ok().and_then(|map| {
            map.get(&ino)
                .filter(|e| !e.rejected && !e.uploading)
                .map(|e| (e.generation, e.discard_on_commit))
        });
        if let Some((gen_num, is_junk)) = info {
            let effective = if is_junk {
                delay.max(JUNK_MIN_RETENTION)
            } else {
                delay
            };
            self.schedule_debounced_commit(ino, gen_num, effective);
        }
    }

    /// 缩短防抖延时（例如 macOS 访达完成复制后会立刻调用 `setattr` 写入最终 mtime）
    ///
    /// 对 `discard_on_commit` 的 `._*` 临时文件与已被拒收条目不加速提交。
    pub fn accelerate_commit(self: &Arc<Self>, ino: u64, delay: Duration) {
        let gen_opt = self.entries.read().ok().and_then(|map| {
            map.get(&ino)
                .filter(|e| !e.discard_on_commit && !e.rejected)
                .map(|e| e.generation)
        });
        if let Some(gen_num) = gen_opt {
            self.schedule_debounced_commit(ino, gen_num, delay);
        }
    }

    fn schedule_debounced_commit(self: &Arc<Self>, ino: u64, expected_gen: u64, delay: Duration) {
        let store = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let should_run = store
                .entries
                .read()
                .ok()
                .and_then(|map| {
                    map.get(&ino)
                        .map(|e| e.generation == expected_gen && !e.uploading && !e.rejected)
                })
                .unwrap_or(false);
            if should_run {
                if let Err(err) = store.commit_now(ino).await {
                    error!(ino, "自动提交内存暂存文件上传失败: {err}");
                }
            }
        });
    }

    /// 立即将指定内存暂存文件零拷贝提交上传至上游网盘，完成后由 `MemoryPoolGuard` 自动归还配额
    pub async fn commit_now(self: &Arc<Self>, ino: u64) -> VfsResult<()> {
        enum CommitAction {
            Skip,
            Discard {
                file_name: String,
                reserved_bytes: u64,
            },
            Upload {
                mount_id: String,
                parent_path: String,
                file_name: String,
                virtual_path: String,
                payload: UploadPayload,
                overwrite: bool,
                start_gen: u64,
            },
        }

        let action = {
            let mut guard = self
                .entries
                .write()
                .map_err(|_| VfsError::Internal("staging 锁中毒".to_string()))?;
            let Some(entry) = guard.get_mut(&ino) else {
                return Ok(());
            };
            if entry.uploading || entry.rejected {
                CommitAction::Skip
            } else if entry.discard_on_commit {
                match guard.remove(&ino) {
                    Some(r) => CommitAction::Discard {
                        file_name: r.file_name,
                        reserved_bytes: r.reserved_bytes,
                    },
                    None => CommitAction::Skip,
                }
            } else {
                entry.uploading = true;
                let buf = std::mem::take(&mut entry.buf);
                let byte_len = buf.len() as u64;
                let precomputed_hash = if entry.is_sequential {
                    let md5_hex = format!("{:x}", entry.md5.clone().finalize());
                    let sha1_hex = format!("{:x}", entry.sha1.clone().finalize());
                    Some(FileHashes {
                        size: byte_len,
                        md5_hex,
                        sha1_hex,
                    })
                } else {
                    None
                };
                let bytes = Bytes::from(buf);
                entry.uploading_bytes = Some(bytes.clone());
                let reserved = entry.reserved_bytes;
                entry.reserved_bytes = 0;
                let pool_guard = MemoryPoolGuard::new(Arc::clone(&self.pool_used), reserved);
                let payload = UploadPayload::memory(bytes, precomputed_hash, Some(pool_guard));

                CommitAction::Upload {
                    mount_id: entry.mount_id.clone(),
                    parent_path: entry.parent_path.clone(),
                    file_name: entry.file_name.clone(),
                    virtual_path: entry.virtual_path.clone(),
                    payload,
                    overwrite: entry.overwrite_existing,
                    start_gen: entry.generation,
                }
            }
        };

        let (mount_id, parent_path, file_name, virtual_path, payload, overwrite, start_gen) =
            match action {
                CommitAction::Skip => return Ok(()),
                CommitAction::Discard {
                    file_name,
                    reserved_bytes,
                } => {
                    self.release_quota(reserved_bytes);
                    self.inodes.remove_ino(ino);
                    debug!(ino, file = %file_name, "已静默丢弃内存中的 macOS 隐藏临时文件并归还配额");
                    return Ok(());
                }
                CommitAction::Upload {
                    mount_id,
                    parent_path,
                    file_name,
                    virtual_path,
                    payload,
                    overwrite,
                    start_gen,
                } => (
                    mount_id,
                    parent_path,
                    file_name,
                    virtual_path,
                    payload,
                    overwrite,
                    start_gen,
                ),
            };

        // 若是显式覆盖同名云端文件，先移除旧节点避免网盘自动重命名为 "xxx (1)"
        if overwrite {
            if let Err(err) = self.engine.delete(&mount_id, &virtual_path).await {
                debug!(path = %virtual_path, "覆盖前删除旧节点跳过: {err}");
            }
        }

        let upload_res = self
            .engine
            .upload_payload_tracked(&mount_id, &parent_path, file_name.clone(), payload)
            .await;

        match upload_res {
            Ok(node) => {
                info!(
                    mount_id = %mount_id,
                    path = %virtual_path,
                    size = node.size,
                    "挂载盘纯内存写入文件已零落盘同步至云盘"
                );
                let mut reschedule_gen = None;
                if let Ok(mut guard) = self.entries.write() {
                    if let Some(entry) = guard.get_mut(&ino) {
                        if entry.generation == start_gen {
                            guard.remove(&ino);
                        } else {
                            // 上传期间又有新写入，保留并触发下一轮同步
                            entry.uploading = false;
                            entry.uploading_bytes = None;
                            entry.overwrite_existing = true;
                            reschedule_gen = Some(entry.generation);
                        }
                    }
                }
                if let Some(next_gen) = reschedule_gen {
                    self.schedule_debounced_commit(ino, next_gen, Duration::from_millis(800));
                }
                Ok(())
            }
            Err(err) => {
                warn!(path = %virtual_path, "同步内存写入文件至云盘失败: {err}");
                if let Ok(mut guard) = self.entries.write() {
                    if let Some(entry) = guard.get_mut(&ino) {
                        entry.uploading = false;
                        entry.uploading_bytes = None;
                    }
                }
                Err(err)
            }
        }
    }

    pub async fn discard(&self, ino: u64) {
        let removed = self
            .entries
            .write()
            .ok()
            .and_then(|mut map| map.remove(&ino));
        self.inodes.remove_ino(ino);
        if let Some(entry) = removed {
            self.release_quota(entry.reserved_bytes);
        }
    }

    /// 卸载前冲刷全部尚未上传且未被拒收的内存暂存文件
    pub async fn flush_all(self: &Arc<Self>) {
        let pending_inos: Vec<u64> = self
            .entries
            .read()
            .ok()
            .map(|map| {
                map.iter()
                    .filter(|(_, e)| !e.rejected)
                    .map(|(ino, _)| *ino)
                    .collect()
            })
            .unwrap_or_default();
        for ino in pending_inos {
            if let Err(err) = self.commit_now(ino).await {
                warn!(ino, "卸载前冲刷内存暂存文件失败: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::Path;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::mpsc;
    use vfs_core::{
        ByteStream, CachePolicy, CreateMountRequest, DownloadTarget, ListOptions, MiddlewareConfig,
        ProviderFactory, StorageProvider, UploadContext,
    };

    struct CapturingMemProvider {
        captured: StdMutex<Vec<(String, Vec<u8>, Option<FileHashes>)>>,
    }

    impl CapturingMemProvider {
        fn new() -> Self {
            Self {
                captured: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl StorageProvider for CapturingMemProvider {
        fn provider_type(&self) -> &'static str {
            "cap_mem"
        }

        async fn list_dir(&self, _dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            Ok(Vec::new())
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            Ok(VfsNode {
                id: node_id.to_string(),
                parent_id: "/".to_string(),
                name: "/".to_string(),
                kind: NodeKind::Directory,
                size: 0,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            })
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("mock".into()))
        }

        async fn read_range(&self, _node_id: &str, _start: u64, _end: u64) -> VfsResult<ByteStream> {
            Err(VfsError::Unsupported("mock".into()))
        }

        async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn delete(&self, _node_id: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn upload_file(
            &self,
            _parent_id: &str,
            _file_name: &str,
            _local_path: &Path,
            _progress_tx: mpsc::Sender<u64>,
        ) -> VfsResult<VfsNode> {
            Err(VfsError::Unsupported("should use upload_payload".into()))
        }

        async fn upload_payload(
            &self,
            parent_id: &str,
            file_name: &str,
            payload: UploadPayload,
            _ctx: UploadContext,
        ) -> VfsResult<VfsNode> {
            match payload {
                UploadPayload::Memory {
                    data,
                    precomputed_hash,
                    ..
                } => {
                    let size = data.len() as u64;
                    self.captured.lock().expect("lock").push((
                        file_name.to_string(),
                        data.to_vec(),
                        precomputed_hash,
                    ));
                    Ok(VfsNode {
                        id: format!("mem_{file_name}"),
                        parent_id: parent_id.to_string(),
                        name: file_name.to_string(),
                        kind: NodeKind::File,
                        size,
                        modified_at: Some(Utc::now()),
                        hash: None,
                        extra: HashMap::new(),
                    })
                }
                UploadPayload::LocalFile { .. } => {
                    Err(VfsError::Internal("expected memory payload".into()))
                }
            }
        }
    }

    struct CapturingFactory(Arc<CapturingMemProvider>);

    impl ProviderFactory for CapturingFactory {
        fn provider_type(&self) -> &'static str {
            "cap_mem"
        }

        fn create(&self, _config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
            Ok(Arc::clone(&self.0) as Arc<dyn StorageProvider>)
        }
    }

    #[tokio::test]
    async fn memory_staging_uploads_without_temp_files_and_rejects_oversize_with_event() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "cdrs_mem_staging_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).expect("mkdir tmp");
        let engine = VfsEngine::open_in_memory(tmp_dir.clone())
            .await
            .expect("engine");
        let provider = Arc::new(CapturingMemProvider::new());
        engine
            .register_factory(Arc::new(CapturingFactory(Arc::clone(&provider))))
            .await;

        let mount = engine
            .create_mount(CreateMountRequest {
                name: "CapMem".into(),
                mount_path: "/cap".into(),
                provider_type: "cap_mem".into(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy::default(),
                meta_ttl_secs: 60,
            })
            .await
            .expect("mount");

        // 调小上限为 1 MiB 单文件 / 2 MiB 总池便于单测验证拒收逻辑
        let mut perf = engine.get_performance_settings().await;
        perf.mount_upload_max_file_bytes = 1024 * 1024;
        perf.mount_upload_memory_pool_bytes = 2 * 1024 * 1024;
        engine
            .update_performance_settings(perf)
            .await
            .expect("update perf");

        let mut rx = engine.subscribe_events();
        let inodes = Arc::new(InodeTable::new(Some(mount.id.clone())));
        let staging = WriteStagingStore::new(Arc::clone(&engine), inodes);

        // 1. 顺序写入 512 KiB -> 零临时文件、预计算哈希准确、上传完成后配额归零
        let payload_bytes = vec![0xAB_u8; 512 * 1024];
        staging
            .create_staged(10, mount.id.clone(), "/".into(), "small.bin".into(), false, false, None)
            .await
            .expect("create small");
        staging
            .write_at(10, 0, &payload_bytes[..256 * 1024], None)
            .await
            .expect("w1");
        staging
            .write_at(10, 256 * 1024, &payload_bytes[256 * 1024..], None)
            .await
            .expect("w2");
        assert_eq!(staging.pool_used_bytes(), 512 * 1024);

        staging.commit_now(10).await.expect("commit small");
        assert_eq!(
            staging.pool_used_bytes(),
            0,
            "上传完成释放 MemoryPoolGuard 后配额必须归零"
        );
        assert!(
            !tmp_dir.join("staging").exists(),
            "纯内存上传不应创建 staging 临时目录或任何临时文件"
        );
        let captured = provider.captured.lock().expect("lock");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, "small.bin");
        assert_eq!(captured[0].1.len(), 512 * 1024);
        let expected_md5 = format!("{:x}", Md5::digest(&payload_bytes));
        assert_eq!(
            captured[0].2.as_ref().expect("precomputed hash").md5_hex,
            expected_md5
        );
        drop(captured);

        // 2. 写入超出 1 MiB 单文件红线 -> 返回 PayloadTooLarge、配额立即归零、广播 1 次 UploadRejected（重试不重复广播）
        staging
            .create_staged(11, mount.id.clone(), "/".into(), "huge.mp4".into(), false, false, None)
            .await
            .expect("create huge");
        staging
            .write_at(11, 0, &vec![1_u8; 600 * 1024], None)
            .await
            .expect("part 1 ok");
        let err = staging
            .write_at(11, 600 * 1024, &vec![2_u8; 600 * 1024], None)
            .await
            .unwrap_err();
        assert!(matches!(err, VfsError::PayloadTooLarge { .. }));
        assert_eq!(
            staging.pool_used_bytes(),
            0,
            "超限拒收后必须立即释放内存并归还配额"
        );
        // 访达后续残片重试应继续快速返回 PayloadTooLarge，且受 5s 防抖保护不产生第二次事件
        let err2 = staging
            .write_at(11, 1200 * 1024, &[3_u8; 64], None)
            .await
            .unwrap_err();
        assert!(matches!(err2, VfsError::PayloadTooLarge { .. }));

        let mut rejected_events = 0;
        while let Ok(ev) = rx.try_recv() {
            if let VfsEvent::UploadRejected { file_name, .. } = ev {
                if file_name == "huge.mp4" {
                    rejected_events += 1;
                }
            }
        }
        assert_eq!(rejected_events, 1, "同一超限文件 5 秒内仅应广播一次 UploadRejected");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
