use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, Mode, MountOption, OpenAccMode, OpenFlags, Owner, RenameFlags,
    ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, SecurityContext, SessionACL, SetAttr,
    WriteFlags,
};
use futures_util::StreamExt;
use tracing::{info, warn};
use vfs_core::{
    split_parent_and_name, ListOptions, NodeKind, ProviderHealth, ResolvedReadHandle, VfsEngine,
    VfsError, VfsNode, VfsResult,
};

use crate::inode::{InodeTable, VirtualTarget, ROOT_INO};
use crate::manager::unmount_os_path;
use crate::model::{BackendProbe, MountBackendKind};
use crate::noise_filter::is_macos_junk_name;
use crate::staging::WriteStagingStore;

const ATTR_TTL: Duration = Duration::from_secs(60);
/// 内存属性快取 TTL（供 readdir 后紧跟的数百次 smbd / Infuse lookup 与 getattr 零阻塞命中）
const INODE_ATTR_CACHE_TTL: Duration = Duration::from_secs(30);
/// FUSE 活跃只读句柄前台租约有效期（确保经 macFUSE / SMB 观影时后台预热稳态让路）
const FUSE_READ_LEASE_TTL: Duration = Duration::from_secs(4);
/// 只读句柄起始编号（高位隔离，不与写入暂存使用的 inode 编号重叠）
const READ_FH_BASE: u64 = 1_u64 << 32;

/// 探测本机 macFUSE / Linux FUSE 挂载环境
pub fn probe_fuse_backend() -> BackendProbe {
    #[cfg(target_os = "macos")]
    {
        let fskit_fw = Path::new(
            "/Library/Filesystems/macfuse.fs/Contents/Frameworks/MFMount.framework/MFMount",
        )
        .exists();
        let legacy_macfuse = Path::new("/Library/Filesystems/macfuse.fs").exists();
        let summary = if fskit_fw {
            "已检测到 macFUSE 5.5+ FSKit 后端（MFMount.framework），可直接原生挂载，无需降低内核安全策略。".to_string()
        } else if legacy_macfuse {
            "检测到旧版 macFUSE，fuser 0.23 需要 macFUSE 5.5+ FSKit 支持，请升级 macFUSE。".to_string()
        } else {
            "本机未安装 macFUSE（已编译内置 FUSE 引擎，安装 macFUSE 5.5+ 后即可直接启用）。".to_string()
        };
        BackendProbe {
            backend: MountBackendKind::Fuse,
            label: "方案 2 · macFUSE 原生磁盘挂载".to_string(),
            available: fskit_fw,
            requires_driver: true,
            summary,
            install_hint: (!fskit_fw).then(|| {
                "brew install --cask macfuse（安装后前往「系统设置 → 通用 → 登录项与扩展」启用 macFUSE 扩展）"
                    .to_string()
            }),
        }
    }

    #[cfg(target_os = "linux")]
    {
        let available = Path::new("/dev/fuse").exists();
        BackendProbe {
            backend: MountBackendKind::Fuse,
            label: "方案 2 · Linux FUSE 原生挂载".to_string(),
            available,
            requires_driver: false,
            summary: if available {
                "已检测到 /dev/fuse，可直接挂载。".to_string()
            } else {
                "未检测到 /dev/fuse 设备。".to_string()
            },
            install_hint: (!available).then(|| "请安装 fuse3 并加载 fuse 内核模块".to_string()),
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        BackendProbe {
            backend: MountBackendKind::Fuse,
            label: "方案 2 · FUSE 挂载".to_string(),
            available: false,
            requires_driver: true,
            summary: "当前操作系统不支持 FUSE 挂载，请改用 WebDAV 或 WinFsp。".to_string(),
            install_hint: None,
        }
    }
}

/// 活跃的 FUSE 挂载句柄
pub struct FuseMountHandle {
    pub local_dir: PathBuf,
    staging: Arc<WriteStagingStore>,
    session: Option<BackgroundSession>,
}

impl FuseMountHandle {
    pub async fn unmount(mut self) -> VfsResult<()> {
        self.staging.flush_all().await;
        let dir = self.local_dir.clone();
        if let Some(session) = self.session.take() {
            let _ = tokio::task::spawn_blocking(move || drop(session)).await;
        }
        let _ = unmount_os_path(&dir).await;
        Ok(())
    }
}

/// 通过 `fuser 0.23` 启动 FUSE 后台挂载会话（零编译期 libfuse 依赖，支持 SMB `allow_other` 共享）
#[allow(clippy::too_many_arguments)]
pub async fn mount_fuse_session(
    engine: Arc<VfsEngine>,
    source_mount_id: Option<String>,
    local_dir: PathBuf,
    volume_name: String,
    read_only: bool,
    ignore_macos_junk: bool,
    allow_other: bool,
) -> VfsResult<FuseMountHandle> {
    let probe = probe_fuse_backend();
    if !probe.available {
        let hint = probe.install_hint.unwrap_or_default();
        return Err(VfsError::Unsupported(format!("{} {}", probe.summary, hint)));
    }

    let rt = tokio::runtime::Handle::current();
    let inodes = Arc::new(InodeTable::new(source_mount_id.clone()));
    let staging = WriteStagingStore::new(Arc::clone(&engine), Arc::clone(&inodes));
    let fs = VfsFuseFs::new(
        engine,
        inodes,
        Arc::clone(&staging),
        source_mount_id,
        rt,
        read_only,
        ignore_macos_junk,
    );

    let cfg = build_fuse_config(&volume_name, read_only, ignore_macos_junk, allow_other);

    let mount_path = local_dir.clone();
    let session = tokio::task::spawn_blocking(move || fuser::spawn_mount(fs, &mount_path, &cfg))
        .await
        .map_err(|e| VfsError::Internal(format!("启动 FUSE 线程异常: {e}")))?
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("needs to be enabled in System Settings") {
                VfsError::Config(
                    "macFUSE 扩展尚未启用：请前往「系统设置 → 通用 → 登录项与扩展 → 文件系统扩展」开启 macFUSE 扩展后重试"
                        .to_string(),
                )
            } else {
                VfsError::Internal(format!("FUSE 挂载失败: {msg}"))
            }
        })?;

    info!(dir = %local_dir.display(), read_only, allow_other, "FUSE 本地磁盘挂载成功");
    Ok(FuseMountHandle {
        local_dir,
        staging,
        session: Some(session),
    })
}

struct CachedHealth {
    health: ProviderHealth,
    fetched_at: Instant,
}

struct OpenReadHandle {
    resolved: ResolvedReadHandle,
    lease_id: Option<u64>,
}

/// 将 `VfsEngine` + `WriteStagingStore` 适配为 `fuser 0.23` 用户态文件系统（优化本地扫盘与 macOS SMB 重导出）
struct VfsFuseFs {
    engine: Arc<VfsEngine>,
    inodes: Arc<InodeTable>,
    staging: Arc<WriteStagingStore>,
    source_mount_id: Option<String>,
    rt: tokio::runtime::Handle,
    read_only: bool,
    ignore_macos_junk: bool,
    uid: u32,
    gid: u32,
    cached_health: Arc<Mutex<Option<CachedHealth>>>,
    health_refreshing: Arc<AtomicBool>,
    /// `readdir`/`readdirplus` 回填的短时 inode 属性快取，免去紧随其后的大量 `getattr` 异步调度
    attr_cache: Mutex<HashMap<u64, (FileAttr, Instant)>>,
    /// 已打开只读句柄表（复用 `ResolvedReadHandle` 与前台读租约，消除每次 64~128 KiB 重复 stat）
    open_reads: Mutex<HashMap<u64, OpenReadHandle>>,
    next_fh: AtomicU64,
}

impl VfsFuseFs {
    fn new(
        engine: Arc<VfsEngine>,
        inodes: Arc<InodeTable>,
        staging: Arc<WriteStagingStore>,
        source_mount_id: Option<String>,
        rt: tokio::runtime::Handle,
        read_only: bool,
        ignore_macos_junk: bool,
    ) -> Self {
        #[cfg(unix)]
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        #[cfg(not(unix))]
        let (uid, gid) = (0, 0);

        Self {
            engine,
            inodes,
            staging,
            source_mount_id,
            rt,
            read_only,
            ignore_macos_junk,
            uid,
            gid,
            cached_health: Arc::new(Mutex::new(None)),
            health_refreshing: Arc::new(AtomicBool::new(false)),
            attr_cache: Mutex::new(HashMap::new()),
            open_reads: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(READ_FH_BASE),
        }
    }

    fn get_cached_attr(&self, ino: u64) -> Option<FileAttr> {
        let guard = self.attr_cache.lock().ok()?;
        let (attr, ts) = guard.get(&ino)?;
        if ts.elapsed() <= INODE_ATTR_CACHE_TTL {
            Some(*attr)
        } else {
            None
        }
    }

    fn put_cached_attr(&self, ino: u64, attr: FileAttr) {
        if let Ok(mut guard) = self.attr_cache.lock() {
            if guard.len() > 32_768 {
                let ttl = INODE_ATTR_CACHE_TTL;
                guard.retain(|_, (_, ts)| ts.elapsed() <= ttl);
            }
            guard.insert(ino, (attr, Instant::now()));
        }
    }

    fn invalidate_cached_attr(&self, ino: u64) {
        if let Ok(mut guard) = self.attr_cache.lock() {
            guard.remove(&ino);
        }
    }

    fn clear_attr_cache(&self) {
        if let Ok(mut guard) = self.attr_cache.lock() {
            guard.clear();
        }
    }

    fn dir_attr(&self, ino: u64, mtime: SystemTime) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size: 4096,
            blocks: 8,
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind: FileType::Directory,
            perm: if self.read_only { 0o555 } else { 0o755 },
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn node_to_attr(&self, ino: u64, node: &VfsNode) -> FileAttr {
        let mtime = node
            .modified_at
            .map(SystemTime::from)
            .unwrap_or_else(SystemTime::now);
        let is_dir = node.kind == NodeKind::Directory;
        let size = if is_dir { 4096 } else { node.size };
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind: if is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: match (is_dir, self.read_only) {
                (true, true) => 0o555,
                (true, false) => 0o755,
                (false, true) => 0o444,
                (false, false) => 0o644,
            },
            nlink: if is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

impl Filesystem for VfsFuseFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name_str = name.to_string_lossy();
        let Some(parent_target) = self.inodes.get(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };

        let result = self.rt.block_on(async {
            match parent_target.mount_id {
                None => {
                    if self.ignore_macos_junk && is_macos_junk_name(&name_str) {
                        return Err(VfsError::NotFound(name_str.to_string()));
                    }
                    let mounts = self.engine.list_active_mounts().await;
                    let found = mounts
                        .into_iter()
                        .find(|m| m.mount_path.trim_start_matches('/') == name_str.as_ref())
                        .ok_or(VfsError::NotFound(name_str.to_string()))?;
                    let ino = self
                        .inodes
                        .get_or_alloc(VirtualTarget::mount_path(found.id, "/".to_string()));
                    Ok(self.dir_attr(ino, SystemTime::from(found.updated_at)))
                }
                Some(mount_id) => {
                    let child_path = InodeTable::join_child_path(&parent_target.path, &name_str);
                    if let Some(staged) = self.staging.get_by_path(&mount_id, &child_path) {
                        return Ok(self.node_to_attr(staged.ino, &staged.to_vfs_node()));
                    }
                    if self.ignore_macos_junk && is_macos_junk_name(&name_str) {
                        return Err(VfsError::NotFound(name_str.to_string()));
                    }
                    let node = self.engine.stat(&mount_id, &child_path).await?;
                    let ino = self
                        .inodes
                        .get_or_alloc(VirtualTarget::mount_path(mount_id, child_path));
                    Ok(self.node_to_attr(ino, &node))
                }
            }
        });

        match result {
            Ok(attr) => {
                self.put_cached_attr(attr.ino.0, attr);
                reply.entry(&ATTR_TTL, &attr, Generation(0));
            }
            Err(err) => reply.error(map_vfs_to_errno(err)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        if let Some(staged) = self.staging.get_by_ino(ino.0) {
            reply.attr(&ATTR_TTL, &self.node_to_attr(ino.0, &staged.to_vfs_node()));
            return;
        }
        if let Some(cached) = self.get_cached_attr(ino.0) {
            reply.attr(&ATTR_TTL, &cached);
            return;
        }

        let Some(target) = self.inodes.get(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };

        let result = self.rt.block_on(async {
            match target.mount_id {
                None => Ok(self.dir_attr(ino.0, SystemTime::now())),
                Some(mount_id) => {
                    let node = self.engine.stat(&mount_id, &target.path).await?;
                    Ok(self.node_to_attr(ino.0, &node))
                }
            }
        });

        match result {
            Ok(attr) => {
                self.put_cached_attr(ino.0, attr);
                reply.attr(&ATTR_TTL, &attr);
            }
            Err(err) => reply.error(map_vfs_to_errno(err)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: SetAttr,
        _fh: Option<FileHandle>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        if self.read_only {
            reply.error(Errno::EROFS);
            return;
        }
        if self.staging.is_rejected(ino.0) {
            reply.error(Errno::EFBIG);
            return;
        }

        if let Some(new_size) = changes.size {
            let res = self.rt.block_on(async {
                if self.staging.get_by_ino(ino.0).is_some() {
                    let snap = self.staging.truncate(ino.0, new_size, None).await?;
                    return Ok::<FileAttr, VfsError>(
                        self.node_to_attr(ino.0, &snap.to_vfs_node()),
                    );
                }
                if new_size == 0 {
                    let target = self
                        .inodes
                        .get(ino.0)
                        .ok_or_else(|| VfsError::NotFound(ino.0.to_string()))?;
                    let mount_id = target
                        .mount_id
                        .ok_or_else(|| VfsError::InvalidPath("dir".to_string()))?;
                    let (parent_path, file_name) = split_parent_and_name(&target.path)
                        .ok_or_else(|| VfsError::InvalidPath(target.path.clone()))?;
                    let snap = self
                        .staging
                        .create_staged(ino.0, mount_id, parent_path, file_name, false, true, None)
                        .await?;
                    return Ok(self.node_to_attr(ino.0, &snap.to_vfs_node()));
                }
                Err(VfsError::Unsupported("暂不支持对未暂存远程文件非零截断".to_string()))
            });
            match res {
                Ok(attr) => reply.attr(&ATTR_TTL, &attr),
                Err(err) => reply.error(map_vfs_to_errno(err)),
            }
            return;
        }

        // 其他属性修改（chmod / utimes）直接返回当前最新属性
        if let Some(staged) = self.staging.get_by_ino(ino.0) {
            reply.attr(&ATTR_TTL, &self.node_to_attr(ino.0, &staged.to_vfs_node()));
            return;
        }
        let Some(target) = self.inodes.get(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let res = self.rt.block_on(async {
            match target.mount_id {
                None => Ok(self.dir_attr(ino.0, SystemTime::now())),
                Some(mount_id) => {
                    let node = self.engine.stat(&mount_id, &target.path).await?;
                    Ok(self.node_to_attr(ino.0, &node))
                }
            }
        });
        match res {
            Ok(attr) => reply.attr(&ATTR_TTL, &attr),
            Err(err) => reply.error(map_vfs_to_errno(err)),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: Mode,
        _umask: Mode,
        _flags: OpenFlags,
        _kill_suid_gid: bool,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        if self.read_only {
            reply.error(Errno::EROFS);
            return;
        }
        let Some(parent_target) = self.inodes.get(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(mount_id) = parent_target.mount_id else {
            reply.error(Errno::EACCES);
            return;
        };
        let name_str = name.to_string_lossy().to_string();
        let child_path = InodeTable::join_child_path(&parent_target.path, &name_str);
        let is_junk = self.ignore_macos_junk && is_macos_junk_name(&name_str);

        let res = self.rt.block_on(async {
            let exists_remotely = if is_junk {
                false
            } else {
                self.engine.stat(&mount_id, &child_path).await.is_ok()
            };
            let ino = self
                .inodes
                .get_or_alloc(VirtualTarget::mount_path(mount_id.clone(), child_path));
            let snap = self
                .staging
                .create_staged(
                    ino,
                    mount_id,
                    parent_target.path,
                    name_str,
                    is_junk,
                    exists_remotely,
                    None,
                )
                .await?;
            Ok::<(u64, FileAttr), VfsError>((ino, self.node_to_attr(ino, &snap.to_vfs_node())))
        });

        match res {
            Ok((ino, attr)) => reply.created(
                &ATTR_TTL,
                &attr,
                Generation(0),
                FileHandle(ino),
                FopenFlags::empty(),
            ),
            Err(err) => reply.error(map_vfs_to_errno(err)),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if self.staging.get_by_ino(ino.0).is_some() {
            if flags.acc_mode() != OpenAccMode::O_RDONLY {
                self.staging.touch_generation(ino.0);
            }
            reply.opened(FileHandle(ino.0), FopenFlags::FOPEN_KEEP_CACHE);
            return;
        }

        let Some(target) = self.inodes.get(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };

        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            self.staging.touch_generation(ino.0);
            self.invalidate_cached_attr(ino.0);
            reply.opened(FileHandle(ino.0), FopenFlags::FOPEN_KEEP_CACHE);
            return;
        }

        // 只读打开远程文件：一次性预解析节点与缓存规则并分配独立 fh，消除后续每秒上百次 read() 重复 stat
        if let Some(mount_id) = target.mount_id {
            match self
                .rt
                .block_on(self.engine.prepare_read_handle(&mount_id, &target.path))
            {
                Ok(resolved) => {
                    let fh_id = self.next_fh.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut map) = self.open_reads.lock() {
                        map.insert(
                            fh_id,
                            OpenReadHandle {
                                resolved,
                                lease_id: None,
                            },
                        );
                    }
                    reply.opened(FileHandle(fh_id), FopenFlags::FOPEN_KEEP_CACHE);
                    return;
                }
                Err(err) => {
                    reply.error(map_vfs_to_errno(err));
                    return;
                }
            }
        }

        reply.opened(FileHandle(ino.0), FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if self.staging.get_by_ino(ino.0).is_some() {
            match self
                .rt
                .block_on(self.staging.read_at(ino.0, offset, size as usize))
            {
                Ok((buf, _)) => reply.data(&buf),
                Err(err) => reply.error(map_vfs_to_errno(err)),
            }
            return;
        }

        let end = offset.saturating_add(size as u64);

        // 优先走 open() 预解析的有状态只读句柄（0 次重复 stat 与规则查找，且稳定维持前台读租约）
        let resolved_opt = self.open_reads.lock().ok().and_then(|mut map| {
            let entry = map.get_mut(&fh.0)?;
            if let Some(lease_id) = entry.lease_id {
                self.engine
                    .touch_foreground_lease(lease_id, FUSE_READ_LEASE_TTL);
            } else {
                entry.lease_id = Some(self.engine.acquire_foreground_lease(FUSE_READ_LEASE_TTL));
            }
            Some(entry.resolved.clone())
        });

        let result = if let Some(resolved) = resolved_opt {
            self.rt.block_on(async {
                let mut stream = self
                    .engine
                    .read_range_stream_resolved(&resolved, offset, end)
                    .await?;
                let mut buf = Vec::with_capacity((size as usize).min(1024 * 1024));
                while let Some(part) = stream.next().await {
                    buf.extend_from_slice(&part?);
                }
                Ok::<Vec<u8>, VfsError>(buf)
            })
        } else {
            let Some(target) = self.inodes.get(ino.0) else {
                reply.error(Errno::ENOENT);
                return;
            };
            let Some(mount_id) = target.mount_id else {
                reply.error(Errno::EISDIR);
                return;
            };
            self.rt.block_on(async {
                let (_, mut stream) = self
                    .engine
                    .read_range_stream(&mount_id, &target.path, offset, end)
                    .await?;
                let mut buf = Vec::with_capacity((size as usize).min(1024 * 1024));
                while let Some(part) = stream.next().await {
                    buf.extend_from_slice(&part?);
                }
                Ok::<Vec<u8>, VfsError>(buf)
            })
        };

        match result {
            Ok(buf) => reply.data(&buf),
            Err(err) => {
                warn!(ino = ino.0, offset, size, "FUSE read 读取数据流失败: {err}");
                reply.error(map_vfs_to_errno(err));
            }
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        if self.read_only {
            reply.error(Errno::EROFS);
            return;
        }
        if self.staging.is_rejected(ino.0) {
            reply.error(Errno::EFBIG);
            return;
        }

        let res = self.rt.block_on(async {
            if self.staging.get_by_ino(ino.0).is_none() {
                let target = self
                    .inodes
                    .get(ino.0)
                    .ok_or_else(|| VfsError::NotFound(ino.0.to_string()))?;
                let mount_id = target
                    .mount_id
                    .ok_or_else(|| VfsError::InvalidPath("dir".to_string()))?;
                let (parent_path, file_name) = split_parent_and_name(&target.path)
                    .ok_or_else(|| VfsError::InvalidPath(target.path.clone()))?;
                let is_junk = self.ignore_macos_junk && is_macos_junk_name(&file_name);
                self.staging
                    .create_staged(
                        ino.0,
                        mount_id,
                        parent_path,
                        file_name,
                        is_junk,
                        !is_junk,
                        None,
                    )
                    .await?;
            }
            self.staging.write_at(ino.0, offset, data, None).await?;
            Ok::<u32, VfsError>(data.len() as u32)
        });

        match res {
            Ok(written) => reply.written(written),
            Err(err) => reply.error(map_vfs_to_errno(err)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(open_read) = self.open_reads.lock().ok().and_then(|mut m| m.remove(&fh.0)) {
            if let Some(lease_id) = open_read.lease_id {
                self.engine.release_foreground_lease(lease_id);
            }
        }

        // 文件句柄关闭处理：
        // 1. 若已触发超限拒收，立即清理该条目；
        // 2. macFUSE 5.5 FSKit 在 CREATE 后会立刻发送一次 size=0 的 RELEASE，随后才发 OPEN(O_WRONLY)+WRITE；
        //    对 size==0 或 macOS 垃圾文件走短延迟防抖提交，避免提前上传 0 字节脏文件或重复上传；
        // 3. 真正写入完毕的可写句柄关闭时，立即触发纯内存零落盘上传。
        if self.staging.is_rejected(ino.0) {
            let staging = Arc::clone(&self.staging);
            let target_ino = ino.0;
            self.rt.spawn(async move {
                staging.discard(target_ino).await;
            });
        } else if let Some(snap) = self.staging.get_by_ino(ino.0) {
            if snap.discard_on_commit || snap.size == 0 {
                let _enter = self.rt.enter();
                self.staging
                    .schedule_deferred_commit(ino.0, Duration::from_millis(600));
            } else if flags.acc_mode() != OpenAccMode::O_RDONLY {
                let staging = Arc::clone(&self.staging);
                let target_ino = ino.0;
                self.rt.spawn(async move {
                    if let Err(err) = staging.commit_now(target_ino).await {
                        warn!(ino = target_ino, "FUSE release 后台上传失败: {err}");
                    }
                });
            }
        }
        reply.ok();
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let Some(parent) = self.inodes.get(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };

        let entries_res = self.rt.block_on(async {
            let mut entries = vec![
                (ino.0, FileType::Directory, ".".to_string()),
                (ROOT_INO, FileType::Directory, "..".to_string()),
            ];

            match parent.mount_id {
                None => {
                    let mut mounts = self.engine.list_active_mounts().await;
                    mounts.sort_by(|a, b| a.mount_path.cmp(&b.mount_path));
                    for m in mounts {
                        let name = m.mount_path.trim_start_matches('/').to_string();
                        let child_ino = self
                            .inodes
                            .get_or_alloc(VirtualTarget::mount_path(m.id, "/".to_string()));
                        entries.push((child_ino, FileType::Directory, name));
                    }
                }
                Some(mount_id) => {
                    let mut seen = HashSet::new();
                    for staged in self.staging.list_in_dir(&mount_id, &parent.path) {
                        seen.insert(staged.file_name.clone());
                        entries.push((staged.ino, FileType::RegularFile, staged.file_name));
                    }

                    let nodes = self
                        .engine
                        .list_dir(&mount_id, &parent.path, &ListOptions::default())
                        .await?;
                    for node in nodes {
                        if self.ignore_macos_junk && is_macos_junk_name(&node.name) {
                            continue;
                        }
                        if seen.contains(&node.name) {
                            continue;
                        }
                        let child_path = InodeTable::join_child_path(&parent.path, &node.name);
                        let child_ino = self
                            .inodes
                            .get_or_alloc(VirtualTarget::mount_path(mount_id.clone(), child_path));
                        self.put_cached_attr(child_ino, self.node_to_attr(child_ino, &node));
                        let ft = if node.kind == NodeKind::Directory {
                            FileType::Directory
                        } else {
                            FileType::RegularFile
                        };
                        entries.push((child_ino, ft, node.name));
                    }
                }
            }

            Ok::<Vec<(u64, FileType, String)>, VfsError>(entries)
        });

        let entries = match entries_res {
            Ok(list) => list,
            Err(err) => {
                reply.error(map_vfs_to_errno(err));
                return;
            }
        };

        for (idx, (child_ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            let full = reply.add(INodeNo(child_ino), (idx + 1) as u64, kind, name);
            if full {
                break;
            }
        }
        reply.ok();
    }

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let Some(parent) = self.inodes.get(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };

        let entries_res = self.rt.block_on(async {
            let now = SystemTime::now();
            let mut entries = vec![
                (".".to_string(), self.dir_attr(ino.0, now)),
                ("..".to_string(), self.dir_attr(ROOT_INO, now)),
            ];

            match parent.mount_id {
                None => {
                    let mut mounts = self.engine.list_active_mounts().await;
                    mounts.sort_by(|a, b| a.mount_path.cmp(&b.mount_path));
                    for m in mounts {
                        let name = m.mount_path.trim_start_matches('/').to_string();
                        let child_ino = self
                            .inodes
                            .get_or_alloc(VirtualTarget::mount_path(m.id, "/".to_string()));
                        let attr = self.dir_attr(child_ino, SystemTime::from(m.updated_at));
                        self.put_cached_attr(child_ino, attr);
                        entries.push((name, attr));
                    }
                }
                Some(mount_id) => {
                    let mut seen = HashSet::new();
                    for staged in self.staging.list_in_dir(&mount_id, &parent.path) {
                        seen.insert(staged.file_name.clone());
                        let attr = self.node_to_attr(staged.ino, &staged.to_vfs_node());
                        entries.push((staged.file_name, attr));
                    }

                    let nodes = self
                        .engine
                        .list_dir(&mount_id, &parent.path, &ListOptions::default())
                        .await?;
                    for node in nodes {
                        if self.ignore_macos_junk && is_macos_junk_name(&node.name) {
                            continue;
                        }
                        if seen.contains(&node.name) {
                            continue;
                        }
                        let child_path = InodeTable::join_child_path(&parent.path, &node.name);
                        let child_ino = self
                            .inodes
                            .get_or_alloc(VirtualTarget::mount_path(mount_id.clone(), child_path));
                        let attr = self.node_to_attr(child_ino, &node);
                        self.put_cached_attr(child_ino, attr);
                        entries.push((node.name, attr));
                    }
                }
            }
            Ok::<Vec<(String, FileAttr)>, VfsError>(entries)
        });

        let entries = match entries_res {
            Ok(list) => list,
            Err(err) => {
                reply.error(map_vfs_to_errno(err));
                return;
            }
        };

        for (idx, (name, attr)) in entries.into_iter().enumerate().skip(offset as usize) {
            let full = reply.add((idx + 1) as u64, name, &ATTR_TTL, &attr, Generation(0));
            if full {
                break;
            }
        }
        reply.ok();
    }

    /// 极速拒绝扩展属性查询（挡掉 macOS `smbd` 与访达遍历每个电影文件时的 xattr 元数据风暴）
    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        reply.error(Errno::NO_XATTR);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let block_size = 4096_u64;
        let mut total_bytes = 1024_u64 * 1024 * 1024 * 1024;
        let mut used_bytes = 0_u64;

        // 永不在 FUSE 内核线程上同步阻塞等待远程 check_mount_health：立刻返回缓存值，过期则在后台异步刷新
        if let Some(ref mount_id) = self.source_mount_id {
            let (cached, need_refresh) = self
                .cached_health
                .lock()
                .ok()
                .map(|g| match g.as_ref() {
                    Some(c) => (
                        Some(c.health.clone()),
                        c.fetched_at.elapsed() >= Duration::from_secs(60),
                    ),
                    None => (None, true),
                })
                .unwrap_or((None, false));

            if need_refresh
                && self
                    .health_refreshing
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let engine = Arc::clone(&self.engine);
                let mid = mount_id.clone();
                let cache = Arc::clone(&self.cached_health);
                let flag = Arc::clone(&self.health_refreshing);
                self.rt.spawn(async move {
                    if let Ok(h) = engine.check_mount_health(&mid).await {
                        if let Ok(mut g) = cache.lock() {
                            *g = Some(CachedHealth {
                                health: h,
                                fetched_at: Instant::now(),
                            });
                        }
                    }
                    flag.store(false, Ordering::Release);
                });
            }

            if let Some(h) = cached {
                if let Some(t) = h.total_bytes {
                    total_bytes = t;
                }
                if let Some(u) = h.used_bytes {
                    used_bytes = u;
                }
            }
        }

        let blocks = total_bytes / block_size;
        let free_blocks = total_bytes.saturating_sub(used_bytes) / block_size;
        reply.statfs(
            blocks,
            free_blocks,
            free_blocks,
            1_000_000,
            999_000,
            block_size as u32,
            255,
            block_size as u32,
        );
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: Mode,
        _umask: Mode,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if self.read_only {
            reply.error(Errno::EROFS);
            return;
        }
        let name_str = name.to_string_lossy();
        if self.ignore_macos_junk && is_macos_junk_name(&name_str) {
            reply.error(Errno::EACCES);
            return;
        }
        let Some(parent_target) = self.inodes.get(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(mount_id) = parent_target.mount_id else {
            reply.error(Errno::EACCES);
            return;
        };

        let child_path = InodeTable::join_child_path(&parent_target.path, &name_str);
        let res = self.rt.block_on(async {
            let node = self.engine.create_dir(&mount_id, &child_path).await?;
            let ino = self
                .inodes
                .get_or_alloc(VirtualTarget::mount_path(mount_id, child_path));
            Ok::<FileAttr, VfsError>(self.node_to_attr(ino, &node))
        });

        match res {
            Ok(attr) => reply.entry(&ATTR_TTL, &attr, Generation(0)),
            Err(err) => reply.error(map_vfs_to_errno(err)),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_entry(parent, name, reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_entry(parent, name, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        _flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if self.read_only {
            reply.error(Errno::EROFS);
            return;
        }
        if parent != newparent {
            reply.error(Errno::ENOSYS);
            return;
        }
        let Some(parent_target) = self.inodes.get(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(mount_id) = parent_target.mount_id else {
            reply.error(Errno::EACCES);
            return;
        };

        let old_name = name.to_string_lossy();
        let new_name = newname.to_string_lossy();
        let old_path = InodeTable::join_child_path(&parent_target.path, &old_name);
        let new_path = InodeTable::join_child_path(&parent_target.path, &new_name);

        let res = self
            .rt
            .block_on(self.engine.rename(&mount_id, &old_path, &new_name));
        match res {
            Ok(()) => {
                self.inodes.rename_prefix(&mount_id, &old_path, &new_path);
                self.clear_attr_cache();
                reply.ok();
            }
            Err(err) => reply.error(map_vfs_to_errno(err)),
        }
    }
}

impl VfsFuseFs {
    fn remove_entry(&self, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        if self.read_only {
            reply.error(Errno::EROFS);
            return;
        }
        let Some(parent_target) = self.inodes.get(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(mount_id) = parent_target.mount_id else {
            reply.error(Errno::EACCES);
            return;
        };
        let name_str = name.to_string_lossy();
        let child_path = InodeTable::join_child_path(&parent_target.path, &name_str);

        let res = self.rt.block_on(async {
            if let Some(staged) = self.staging.get_by_path(&mount_id, &child_path) {
                self.staging.discard(staged.ino).await;
                self.inodes.remove_prefix(&mount_id, &child_path);
                let _ = self.engine.delete(&mount_id, &child_path).await;
                return Ok(());
            }
            self.engine.delete(&mount_id, &child_path).await?;
            self.inodes.remove_prefix(&mount_id, &child_path);
            Ok::<(), VfsError>(())
        });

        match res {
            Ok(()) => {
                self.clear_attr_cache();
                reply.ok();
            }
            Err(err) => reply.error(map_vfs_to_errno(err)),
        }
    }
}

fn build_fuse_config(
    volume_name: &str,
    read_only: bool,
    ignore_macos_junk: bool,
    allow_other: bool,
) -> Config {
    let trimmed = volume_name.trim();
    let effective = if trimmed.is_empty() {
        "SkyDock"
    } else {
        trimmed
    };
    let safe_fsname = effective.replace(['\0', ',', '\\'], "_");

    let mut cfg = Config::default();
    cfg.acl = if allow_other {
        SessionACL::All
    } else {
        SessionACL::Owner
    };
    // 16 并发 FUSE 工作线程，防止 Infuse 本地扫盘或 macOS smbd 多路读流饿死 lookup/getattr
    cfg.n_threads = Some(16);
    cfg.mount_options.push(MountOption::FSName(safe_fsname));
    #[cfg(target_os = "macos")]
    {
        // macFUSE 依赖 volname= 设置访达/桌面显示的卷名称，缺省时会回退为 "macFUSE Volume"
        let safe_volname = effective.replace(['\0', ',', '\\', '/', ':'], "_");
        cfg.mount_options
            .push(MountOption::CUSTOM(format!("volname={safe_volname}")));
        if ignore_macos_junk {
            cfg.mount_options
                .push(MountOption::CUSTOM("noappledouble".to_string()));
            cfg.mount_options
                .push(MountOption::CUSTOM("noapplexattr".to_string()));
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = ignore_macos_junk;
    cfg.mount_options.push(MountOption::NoAtime);
    cfg.mount_options.push(if read_only {
        MountOption::RO
    } else {
        MountOption::RW
    });
    cfg
}

fn map_vfs_to_errno(err: VfsError) -> Errno {
    match err {
        VfsError::NotFound(_) | VfsError::MountNotFound(_) => Errno::ENOENT,
        VfsError::AlreadyExists(_) => Errno::EEXIST,
        VfsError::InvalidPath(_) => Errno::EINVAL,
        VfsError::Unsupported(_) => Errno::ENOSYS,
        VfsError::AuthExpired(_) => Errno::EACCES,
        VfsError::PayloadTooLarge { .. } => Errno::EFBIG,
        VfsError::Cancelled(_) => Errno::ECANCELED,
        _ => Errno::EIO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuse_config_sets_fsname_macos_volname_threads_and_smb_acl() {
        let cfg = build_fuse_config("QuarkDrive,Test/1:2", true, true, true);
        assert_eq!(cfg.acl, SessionACL::All);
        assert_eq!(cfg.n_threads, Some(16));
        assert!(cfg
            .mount_options
            .contains(&MountOption::FSName("QuarkDrive_Test/1:2".to_string())));
        assert!(cfg.mount_options.contains(&MountOption::RO));
        #[cfg(target_os = "macos")]
        {
            assert!(cfg
                .mount_options
                .contains(&MountOption::CUSTOM("volname=QuarkDrive_Test_1_2".to_string())));
            assert!(cfg
                .mount_options
                .contains(&MountOption::CUSTOM("noappledouble".to_string())));
        }

        let private_cfg = build_fuse_config("Private", false, false, false);
        assert_eq!(private_cfg.acl, SessionACL::Owner);
    }
}
