use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures_core::Stream;
use tokio::sync::{broadcast, mpsc};

use crate::bandwidth::BandwidthThrottle;
use crate::error::{VfsError, VfsResult};
use crate::model::{
    DownloadTarget, ListOptions, ProviderHealth, TransferSourceMode, TransferStage, VfsEvent,
    VfsNode,
};

/// 统一异步字节流类型
pub type ByteStream = Pin<Box<dyn Stream<Item = VfsResult<Bytes>> + Send>>;

/// 凭据更新回调（例如夸克驱动在 `Set-Cookie` 刷新 `__puus` 后回写 SQLite）
pub type CookieUpdateCallback = Arc<dyn Fn(String) + Send + Sync>;

/// 驱动实例化上下文，用于向具体驱动安全注入凭据持久化与事件通知能力
#[derive(Clone, Default)]
pub struct ProviderContext {
    pub mount_id: String,
    pub on_cookie_updated: Option<CookieUpdateCallback>,
    pub events: Option<broadcast::Sender<VfsEvent>>,
}

/// 预计算或流式扫描得到的文件完整性摘要（避免 Stage 1 与 Stage 2 重复算哈希）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    pub size: u64,
    pub md5_hex: String,
    pub sha1_hex: String,
}

/// 全局内存上传配额 RAII 守卫：Drop 时自动原子归还所预约字节数，杜绝取消/异常泄漏配额
#[derive(Debug)]
pub struct MemoryPoolGuard {
    pool_used: Arc<AtomicU64>,
    reserved_bytes: u64,
}

impl MemoryPoolGuard {
    pub fn new(pool_used: Arc<AtomicU64>, reserved_bytes: u64) -> Self {
        Self {
            pool_used,
            reserved_bytes,
        }
    }

    pub fn reserved_bytes(&self) -> u64 {
        self.reserved_bytes
    }

    /// 显式解除自动归还（用于把所有权转交或调整配额时）
    pub fn disarm(mut self) -> u64 {
        let bytes = self.reserved_bytes;
        self.reserved_bytes = 0;
        bytes
    }
}

impl Drop for MemoryPoolGuard {
    fn drop(&mut self) {
        if self.reserved_bytes > 0 {
            let release = self.reserved_bytes;
            let _ = self
                .pool_used
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_sub(release))
                });
        }
    }
}

/// 统一上传数据载荷（零临时文件落盘）
#[derive(Debug)]
pub enum UploadPayload {
    /// 纯内存零拷贝载荷（来自挂载盘写入或 Web 小文件流）
    Memory {
        data: Bytes,
        /// 若写入为严格顺序追加，可直接复用增量计算的 MD5/SHA1
        precomputed_hash: Option<FileHashes>,
        /// 绑定到上传生命周期结束自动归还全局内存配额
        _guard: Option<MemoryPoolGuard>,
    },
    /// 本地原文件流式载荷（来自原生拖放 / 剪贴板粘贴 / 访达右键 / 本地文件选择器）
    LocalFile {
        path: PathBuf,
        precomputed_hash: Option<FileHashes>,
    },
}

impl UploadPayload {
    pub fn memory(
        data: Bytes,
        precomputed_hash: Option<FileHashes>,
        guard: Option<MemoryPoolGuard>,
    ) -> Self {
        Self::Memory {
            data,
            precomputed_hash,
            _guard: guard,
        }
    }

    pub fn local_file(path: PathBuf) -> Self {
        Self::LocalFile {
            path,
            precomputed_hash: None,
        }
    }

    pub fn source_mode(&self) -> TransferSourceMode {
        match self {
            Self::Memory { .. } => TransferSourceMode::Memory,
            Self::LocalFile { .. } => TransferSourceMode::LocalStream,
        }
    }

    pub fn precomputed_hash(&self) -> Option<&FileHashes> {
        match self {
            Self::Memory {
                precomputed_hash, ..
            }
            | Self::LocalFile {
                precomputed_hash, ..
            } => precomputed_hash.as_ref(),
        }
    }

    pub fn set_precomputed_hash(&mut self, hashes: FileHashes) {
        match self {
            Self::Memory {
                precomputed_hash, ..
            }
            | Self::LocalFile {
                precomputed_hash, ..
            } => {
                *precomputed_hash = Some(hashes);
            }
        }
    }

    pub fn display_source(&self, fallback_name: &str) -> String {
        match self {
            Self::Memory { .. } => format!("memory://{fallback_name}"),
            Self::LocalFile { path, .. } => path.display().to_string(),
        }
    }

    pub async fn byte_len(&self) -> VfsResult<u64> {
        match self {
            Self::Memory { data, .. } => Ok(data.len() as u64),
            Self::LocalFile { path, .. } => Ok(tokio::fs::metadata(path).await?.len()),
        }
    }
}

/// 细粒度上传进度与阶段上报事件
#[derive(Debug, Clone)]
pub struct UploadProgressUpdate {
    pub stage: TransferStage,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub part_index: Option<u32>,
    pub part_total: Option<u32>,
}

/// 贯穿单次上传全生命周期的控制上下文（字节级进度 + 平滑限速 + 暂停/取消令牌）
#[derive(Clone)]
pub struct UploadContext {
    pub progress_tx: mpsc::Sender<UploadProgressUpdate>,
    pub throttle: Arc<BandwidthThrottle>,
    pub paused: Arc<AtomicBool>,
    pub cancelled: Arc<AtomicBool>,
}

impl UploadContext {
    pub fn new(
        progress_tx: mpsc::Sender<UploadProgressUpdate>,
        throttle: Arc<BandwidthThrottle>,
        paused: Arc<AtomicBool>,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            progress_tx,
            throttle,
            paused,
            cancelled,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn check_cancelled(&self) -> VfsResult<()> {
        if self.is_cancelled() {
            Err(VfsError::Cancelled("用户取消了上传任务".to_string()))
        } else {
            Ok(())
        }
    }

    /// 阻塞等待直至取消或解除暂停
    pub async fn wait_if_paused(&self) -> VfsResult<()> {
        while self.paused.load(Ordering::SeqCst) {
            self.check_cancelled()?;
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }
        self.check_cancelled()
    }

    /// 非阻塞节流推送进度更新（通道满时跳过中间采样，避免阻塞网络写循环）
    pub fn report(&self, update: UploadProgressUpdate) {
        let _ = self.progress_tx.try_send(update);
    }

    /// 确保关键阶段/最终完成事件可靠送达
    pub async fn report_reliable(&self, update: UploadProgressUpdate) {
        let _ = self.progress_tx.send(update).await;
    }
}

/// 存储驱动核心抽象接口
///
/// 约定：
/// - 夸克等 ID 型驱动的 `node_id` 为云端原生 ID（根目录默认为 `"0"`）；
/// - 本地文件夹、WebDAV 等路径型驱动的 `node_id` 约定为规范化相对路径（根目录为 `"/"`）。
#[async_trait]
pub trait StorageProvider: Send + Sync {
    /// 驱动唯一类型标识（如 `local` / `quark` / `webdav`）
    fn provider_type(&self) -> &'static str;

    /// 返回根目录对应的 `node_id`（路径型驱动返回 `"/"`，夸克返回 `"0"`）
    fn root_id(&self) -> &str {
        "/"
    }

    /// 驱动连通性与账号可用性检测
    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        Ok(ProviderHealth {
            ok: true,
            message: "ok".to_string(),
            total_bytes: None,
            used_bytes: None,
        })
    }

    /// 列举指定目录下的直接子节点
    async fn list_dir(&self, dir_id: &str, options: &ListOptions) -> VfsResult<Vec<VfsNode>>;

    /// 查询单个节点元信息
    async fn stat(&self, node_id: &str) -> VfsResult<VfsNode>;

    /// 获取文件直链及访问所需的请求头
    async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget>;

    /// 批量解析多个文件直链并预灌驱动内部直链缓存（默认串行回退；夸克等支持原生批量 fids 的驱动可覆写）
    async fn resolve_downloads_batch(
        &self,
        node_ids: &[String],
    ) -> VfsResult<HashMap<String, DownloadTarget>> {
        let mut out = HashMap::with_capacity(node_ids.len());
        for id in node_ids {
            if let Ok(target) = self.resolve_download(id).await {
                out.insert(id.clone(), target);
            }
        }
        Ok(out)
    }

    /// 按半开字节区间 `[start, end)` 流式读取文件内容
    async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream>;

    /// 创建子目录
    async fn create_dir(&self, _parent_id: &str, _name: &str) -> VfsResult<VfsNode> {
        Err(VfsError::Unsupported(format!(
            "{} 暂不支持创建目录",
            self.provider_type()
        )))
    }

    /// 重命名节点
    async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()>;

    /// 删除节点
    async fn delete(&self, node_id: &str) -> VfsResult<()>;

    /// 可选 Stage 1 预处理（兼容旧签名：基于本地路径）
    async fn try_rapid_upload(
        &self,
        _parent_id: &str,
        _file_name: &str,
        _local_path: &Path,
    ) -> VfsResult<Option<VfsNode>> {
        Ok(None)
    }

    /// Stage 1 预处理（统一载荷版：支持内存零拷贝与本地流式，并可通过 `payload.set_precomputed_hash` 复用哈希避免 Stage 2 重算）
    async fn try_rapid_upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: &mut UploadPayload,
        _ctx: &UploadContext,
    ) -> VfsResult<Option<VfsNode>> {
        match payload {
            UploadPayload::LocalFile { path, .. } => {
                self.try_rapid_upload(parent_id, file_name, path).await
            }
            UploadPayload::Memory { .. } => Ok(None),
        }
    }

    /// 分片上传本地文件到指定父目录（兼容旧签名）
    async fn upload_file(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
        progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode>;

    /// 统一零落盘载荷上传（支持内存直传、64 KiB 字节级进度、平滑限速与毫秒级取消）
    async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        match payload {
            UploadPayload::LocalFile { path, .. } => {
                let total = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
                let (legacy_tx, mut legacy_rx) = mpsc::channel::<u64>(16);
                let ctx_fwd = ctx.clone();
                let fwd = tokio::spawn(async move {
                    let mut last = 0_u64;
                    while let Some(done) = legacy_rx.recv().await {
                        let delta = done.saturating_sub(last);
                        last = done;
                        ctx_fwd.throttle.consume(delta).await;
                        ctx_fwd.report(UploadProgressUpdate {
                            stage: TransferStage::Uploading,
                            done_bytes: done,
                            total_bytes: total,
                            part_index: None,
                            part_total: None,
                        });
                    }
                });
                let res = self.upload_file(parent_id, file_name, &path, legacy_tx).await;
                let _ = fwd.await;
                res
            }
            UploadPayload::Memory { .. } => Err(VfsError::Unsupported(format!(
                "{} 暂不支持纯内存直传载荷",
                self.provider_type()
            ))),
        }
    }
}

/// 驱动工厂：由上层应用注册具体驱动，保持 `vfs-core` 零具体驱动依赖
pub trait ProviderFactory: Send + Sync {
    fn provider_type(&self) -> &'static str;
    fn create(&self, config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>>;

    /// 带上下文实例化驱动（默认委托给 `create`，需 Cookie 回写或事件推送的驱动可覆写）
    fn create_with_context(
        &self,
        config: &serde_json::Value,
        _ctx: ProviderContext,
    ) -> VfsResult<Arc<dyn StorageProvider>> {
        self.create(config)
    }
}
