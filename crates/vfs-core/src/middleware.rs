use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use futures_core::Stream;
use tokio::sync::{broadcast, mpsc, Mutex, OwnedSemaphorePermit, Semaphore};

use crate::bandwidth::SourceAvailabilityTracker;
use crate::error::{VfsError, VfsResult};
use crate::model::{
    CryptoConfig, DownloadTarget, EventHookConfig, ListOptions, MiddlewareConfig, ProviderHealth,
    RateLimitConfig, RouteMode, VfsEvent, VfsNode,
};
use crate::provider::{ByteStream, StorageProvider, UploadContext, UploadPayload};

/// 按配置组合可插拔中间件责任链（由内到外：驱动 -> 源熔断 -> 分流限流 -> 路由策略 -> 透明加密 -> 事件钩子）
pub fn compose_middlewares(
    inner: Arc<dyn StorageProvider>,
    config: &MiddlewareConfig,
    mount_id: String,
    events: broadcast::Sender<VfsEvent>,
) -> Arc<dyn StorageProvider> {
    compose_middlewares_with_availability(inner, config, mount_id, events, None)
}

pub fn compose_middlewares_with_availability(
    inner: Arc<dyn StorageProvider>,
    config: &MiddlewareConfig,
    mount_id: String,
    events: broadcast::Sender<VfsEvent>,
    availability: Option<Arc<SourceAvailabilityTracker>>,
) -> Arc<dyn StorageProvider> {
    let mut current = inner;

    if let Some(tracker) = availability {
        current = Arc::new(SourceAvailabilityLayer::new(
            current,
            mount_id.clone(),
            tracker,
        ));
    }

    if config.rate_limit.enabled {
        current = Arc::new(RateLimitLayer::new(current, config.rate_limit.clone()));
    }

    current = Arc::new(RoutePolicyLayer::new(current, config.route_mode));

    if config.crypto.enabled {
        current = Arc::new(CryptoLayer::new(current, config.crypto.clone()));
    }

    current = Arc::new(EventHookLayer::new(
        current,
        mount_id,
        config.hooks.clone(),
        events,
    ));

    current
}

// ==================== 0. SourceAvailabilityLayer ====================

/// 云源不可用宽限期熔断中间件：隔离连续 401/429/宕机故障，防止访达风暴持续冲击上游
pub struct SourceAvailabilityLayer {
    inner: Arc<dyn StorageProvider>,
    mount_id: String,
    tracker: Arc<SourceAvailabilityTracker>,
}

impl SourceAvailabilityLayer {
    pub fn new(
        inner: Arc<dyn StorageProvider>,
        mount_id: String,
        tracker: Arc<SourceAvailabilityTracker>,
    ) -> Self {
        Self {
            inner,
            mount_id,
            tracker,
        }
    }

    fn observe<T>(&self, res: VfsResult<T>) -> VfsResult<T> {
        match &res {
            Ok(_) => self.tracker.record_success(&self.mount_id),
            Err(err) => self.tracker.record_failure(&self.mount_id, err),
        }
        res
    }
}

#[async_trait]
impl StorageProvider for SourceAvailabilityLayer {
    fn provider_type(&self) -> &'static str {
        self.inner.provider_type()
    }

    fn root_id(&self) -> &str {
        self.inner.root_id()
    }

    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        // 主动健康检测始终放行，成功后立即恢复熔断态
        self.observe(self.inner.health_check().await)
    }

    async fn list_dir(&self, dir_id: &str, options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(self.inner.list_dir(dir_id, options).await)
    }

    async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(self.inner.stat(node_id).await)
    }

    async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(self.inner.resolve_download(node_id).await)
    }

    async fn resolve_downloads_batch(
        &self,
        node_ids: &[String],
    ) -> VfsResult<HashMap<String, DownloadTarget>> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(self.inner.resolve_downloads_batch(node_ids).await)
    }

    async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(self.inner.read_range(node_id, start, end).await)
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(self.inner.create_dir(parent_id, name).await)
    }

    async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(self.inner.rename(node_id, new_name).await)
    }

    async fn delete(&self, node_id: &str) -> VfsResult<()> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(self.inner.delete(node_id).await)
    }

    async fn try_rapid_upload(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
    ) -> VfsResult<Option<VfsNode>> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(
            self.inner
                .try_rapid_upload(parent_id, file_name, local_path)
                .await,
        )
    }

    async fn try_rapid_upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: &mut UploadPayload,
        ctx: &UploadContext,
    ) -> VfsResult<Option<VfsNode>> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(
            self.inner
                .try_rapid_upload_payload(parent_id, file_name, payload, ctx)
                .await,
        )
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
        progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(
            self.inner
                .upload_file(parent_id, file_name, local_path, progress_tx)
                .await,
        )
    }

    async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        self.tracker.check_available(&self.mount_id)?;
        self.observe(
            self.inner
                .upload_payload(parent_id, file_name, payload, ctx)
                .await,
        )
    }
}

// ==================== 1. RateLimitLayer ====================

struct TokenBucket {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(max_qps: u32) -> Self {
        let cap = (max_qps.max(1)) as f64;
        Self {
            capacity: cap,
            tokens: cap,
            refill_per_sec: cap,
            last_refill: Instant::now(),
        }
    }

    fn take_or_wait_duration(&mut self) -> Duration {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        self.last_refill = now;

        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Duration::ZERO
        } else {
            let missing = 1.0 - self.tokens;
            self.tokens = 0.0;
            Duration::from_secs_f64(missing / self.refill_per_sec)
        }
    }
}

/// 将并发读信号量许可绑定至字节流生命周期，直至流完整消费或被取消丢弃才释放槽位
struct PermitBoundStream {
    inner: ByteStream,
    _permit: OwnedSemaphorePermit,
}

impl Stream for PermitBoundStream {
    type Item = VfsResult<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// 令牌桶 QPS 限速 + 最大并发读流控制中间件，防止目录刮削触发网盘风控
pub struct RateLimitLayer {
    inner: Arc<dyn StorageProvider>,
    bucket: Mutex<TokenBucket>,
    read_semaphore: Arc<Semaphore>,
}

impl RateLimitLayer {
    pub fn new(inner: Arc<dyn StorageProvider>, config: RateLimitConfig) -> Self {
        Self {
            inner,
            bucket: Mutex::new(TokenBucket::new(config.max_qps)),
            read_semaphore: Arc::new(Semaphore::new(config.max_concurrent_reads.max(1))),
        }
    }

    async fn acquire_token(&self) {
        let wait = {
            let mut bucket = self.bucket.lock().await;
            bucket.take_or_wait_duration()
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[async_trait]
impl StorageProvider for RateLimitLayer {
    fn provider_type(&self) -> &'static str {
        self.inner.provider_type()
    }

    fn root_id(&self) -> &str {
        self.inner.root_id()
    }

    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        self.acquire_token().await;
        self.inner.health_check().await
    }

    async fn list_dir(&self, dir_id: &str, options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
        self.acquire_token().await;
        self.inner.list_dir(dir_id, options).await
    }

    async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
        self.acquire_token().await;
        self.inner.stat(node_id).await
    }

    async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
        self.acquire_token().await;
        self.inner.resolve_download(node_id).await
    }

    async fn resolve_downloads_batch(
        &self,
        node_ids: &[String],
    ) -> VfsResult<HashMap<String, DownloadTarget>> {
        self.acquire_token().await;
        self.inner.resolve_downloads_batch(node_ids).await
    }

    async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
        // 数据面分片读取由并发读信号量（绑定流完整生命周期）与全局字节限速控制，不与控制面 API 抢占 QPS 令牌
        let permit = self
            .read_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| VfsError::RateLimited("并发读流信号量已关闭".to_string()))?;
        let inner = self.inner.read_range(node_id, start, end).await?;
        Ok(Box::pin(PermitBoundStream {
            inner,
            _permit: permit,
        }))
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
        self.acquire_token().await;
        self.inner.create_dir(parent_id, name).await
    }

    async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()> {
        self.acquire_token().await;
        self.inner.rename(node_id, new_name).await
    }

    async fn delete(&self, node_id: &str) -> VfsResult<()> {
        self.acquire_token().await;
        self.inner.delete(node_id).await
    }

    async fn try_rapid_upload(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
    ) -> VfsResult<Option<VfsNode>> {
        self.acquire_token().await;
        self.inner
            .try_rapid_upload(parent_id, file_name, local_path)
            .await
    }

    async fn try_rapid_upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: &mut UploadPayload,
        ctx: &UploadContext,
    ) -> VfsResult<Option<VfsNode>> {
        self.acquire_token().await;
        self.inner
            .try_rapid_upload_payload(parent_id, file_name, payload, ctx)
            .await
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
        progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode> {
        self.acquire_token().await;
        self.inner
            .upload_file(parent_id, file_name, local_path, progress_tx)
            .await
    }

    async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        self.acquire_token().await;
        self.inner
            .upload_payload(parent_id, file_name, payload, ctx)
            .await
    }
}

// ==================== 2. RoutePolicyLayer ====================

/// 302 重定向与本机分块代理分流策略中间件
pub struct RoutePolicyLayer {
    inner: Arc<dyn StorageProvider>,
    mode: RouteMode,
}

impl RoutePolicyLayer {
    pub fn new(inner: Arc<dyn StorageProvider>, mode: RouteMode) -> Self {
        Self { inner, mode }
    }
}

#[async_trait]
impl StorageProvider for RoutePolicyLayer {
    fn provider_type(&self) -> &'static str {
        self.inner.provider_type()
    }

    fn root_id(&self) -> &str {
        self.inner.root_id()
    }

    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        self.inner.health_check().await
    }

    async fn list_dir(&self, dir_id: &str, options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
        self.inner.list_dir(dir_id, options).await
    }

    async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
        self.inner.stat(node_id).await
    }

    async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
        let mut target = self.inner.resolve_download(node_id).await?;
        match self.mode {
            RouteMode::Auto => {}
            RouteMode::ProxyOnly => {
                target.allow_302 = false;
            }
            RouteMode::Prefer302 => {
                if target.url.starts_with("http://") || target.url.starts_with("https://") {
                    target.allow_302 = true;
                }
            }
        }
        Ok(target)
    }

    async fn resolve_downloads_batch(
        &self,
        node_ids: &[String],
    ) -> VfsResult<HashMap<String, DownloadTarget>> {
        let mut map = self.inner.resolve_downloads_batch(node_ids).await?;
        for target in map.values_mut() {
            match self.mode {
                RouteMode::Auto => {}
                RouteMode::ProxyOnly => target.allow_302 = false,
                RouteMode::Prefer302 => {
                    if target.url.starts_with("http://") || target.url.starts_with("https://") {
                        target.allow_302 = true;
                    }
                }
            }
        }
        Ok(map)
    }

    async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
        self.inner.read_range(node_id, start, end).await
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
        self.inner.create_dir(parent_id, name).await
    }

    async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()> {
        self.inner.rename(node_id, new_name).await
    }

    async fn delete(&self, node_id: &str) -> VfsResult<()> {
        self.inner.delete(node_id).await
    }

    async fn try_rapid_upload(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
    ) -> VfsResult<Option<VfsNode>> {
        self.inner
            .try_rapid_upload(parent_id, file_name, local_path)
            .await
    }

    async fn try_rapid_upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: &mut UploadPayload,
        ctx: &UploadContext,
    ) -> VfsResult<Option<VfsNode>> {
        self.inner
            .try_rapid_upload_payload(parent_id, file_name, payload, ctx)
            .await
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
        progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode> {
        self.inner
            .upload_file(parent_id, file_name, local_path, progress_tx)
            .await
    }

    async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        self.inner
            .upload_payload(parent_id, file_name, payload, ctx)
            .await
    }
}

// ==================== 3. CryptoLayer（Phase 3 流式加解密边界） ====================

/// 流式透明加密中间件
///
/// 关键约束（规避 Range/302 冲突）：
/// - 启用加密后强制覆写 `DownloadTarget.allow_302 = false`，杜绝向播放器直接下发密文 302 链接；
/// - 阶段 3 启用 ChaCha20/AES-CTR 时，通过固定长度文件头或路径派生 Nonce 确保 `stat().size` 与 `read_range()` 偏移严格对齐。
pub struct CryptoLayer {
    inner: Arc<dyn StorageProvider>,
    config: CryptoConfig,
}

impl CryptoLayer {
    pub fn new(inner: Arc<dyn StorageProvider>, config: CryptoConfig) -> Self {
        Self { inner, config }
    }
}

#[async_trait]
impl StorageProvider for CryptoLayer {
    fn provider_type(&self) -> &'static str {
        self.inner.provider_type()
    }

    fn root_id(&self) -> &str {
        self.inner.root_id()
    }

    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        self.inner.health_check().await
    }

    async fn list_dir(&self, dir_id: &str, options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
        self.inner.list_dir(dir_id, options).await
    }

    async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
        self.inner.stat(node_id).await
    }

    async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
        let mut target = self.inner.resolve_download(node_id).await?;
        if self.config.enabled {
            target.allow_302 = false;
        }
        Ok(target)
    }

    async fn resolve_downloads_batch(
        &self,
        node_ids: &[String],
    ) -> VfsResult<HashMap<String, DownloadTarget>> {
        let mut map = self.inner.resolve_downloads_batch(node_ids).await?;
        if self.config.enabled {
            for target in map.values_mut() {
                target.allow_302 = false;
            }
        }
        Ok(map)
    }

    async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
        if self.config.enabled {
            return Err(VfsError::Unsupported(format!(
                "CryptoLayer ({}) 流式透明解密计划在 Phase 3 启用",
                self.config.algorithm
            )));
        }
        self.inner.read_range(node_id, start, end).await
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
        self.inner.create_dir(parent_id, name).await
    }

    async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()> {
        self.inner.rename(node_id, new_name).await
    }

    async fn delete(&self, node_id: &str) -> VfsResult<()> {
        self.inner.delete(node_id).await
    }

    async fn try_rapid_upload(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
    ) -> VfsResult<Option<VfsNode>> {
        if self.config.enabled {
            return Ok(None);
        }
        self.inner
            .try_rapid_upload(parent_id, file_name, local_path)
            .await
    }

    async fn try_rapid_upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: &mut UploadPayload,
        ctx: &UploadContext,
    ) -> VfsResult<Option<VfsNode>> {
        if self.config.enabled {
            return Ok(None);
        }
        self.inner
            .try_rapid_upload_payload(parent_id, file_name, payload, ctx)
            .await
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
        progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode> {
        if self.config.enabled {
            return Err(VfsError::Unsupported(format!(
                "CryptoLayer ({}) 流式透明加密上传计划在 Phase 3 启用",
                self.config.algorithm
            )));
        }
        self.inner
            .upload_file(parent_id, file_name, local_path, progress_tx)
            .await
    }

    async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        if self.config.enabled {
            return Err(VfsError::Unsupported(format!(
                "CryptoLayer ({}) 流式透明加密上传计划在 Phase 3 启用",
                self.config.algorithm
            )));
        }
        self.inner
            .upload_payload(parent_id, file_name, payload, ctx)
            .await
    }
}

// ==================== 4. EventHookLayer ====================

/// 文件变更事件广播与外部 Webhook/Sidecar 钩子中间件
pub struct EventHookLayer {
    inner: Arc<dyn StorageProvider>,
    mount_id: String,
    _config: EventHookConfig,
    events: broadcast::Sender<VfsEvent>,
}

impl EventHookLayer {
    pub fn new(
        inner: Arc<dyn StorageProvider>,
        mount_id: String,
        config: EventHookConfig,
        events: broadcast::Sender<VfsEvent>,
    ) -> Self {
        Self {
            inner,
            mount_id,
            _config: config,
            events,
        }
    }

    fn emit_mutation(&self, node_id: &str, action: &str) {
        let _ = self.events.send(VfsEvent::FileMutated {
            mount_id: self.mount_id.clone(),
            node_id: node_id.to_string(),
            action: action.to_string(),
        });
    }
}

#[async_trait]
impl StorageProvider for EventHookLayer {
    fn provider_type(&self) -> &'static str {
        self.inner.provider_type()
    }

    fn root_id(&self) -> &str {
        self.inner.root_id()
    }

    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        self.inner.health_check().await
    }

    async fn list_dir(&self, dir_id: &str, options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
        self.inner.list_dir(dir_id, options).await
    }

    async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
        self.inner.stat(node_id).await
    }

    async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
        self.inner.resolve_download(node_id).await
    }

    async fn resolve_downloads_batch(
        &self,
        node_ids: &[String],
    ) -> VfsResult<HashMap<String, DownloadTarget>> {
        self.inner.resolve_downloads_batch(node_ids).await
    }

    async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
        self.inner.read_range(node_id, start, end).await
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
        let node = self.inner.create_dir(parent_id, name).await?;
        self.emit_mutation(&node.id, "create_dir");
        Ok(node)
    }

    async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()> {
        self.inner.rename(node_id, new_name).await?;
        self.emit_mutation(node_id, "rename");
        Ok(())
    }

    async fn delete(&self, node_id: &str) -> VfsResult<()> {
        self.inner.delete(node_id).await?;
        self.emit_mutation(node_id, "delete");
        Ok(())
    }

    async fn try_rapid_upload(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
    ) -> VfsResult<Option<VfsNode>> {
        let maybe_node = self
            .inner
            .try_rapid_upload(parent_id, file_name, local_path)
            .await?;
        if let Some(ref node) = maybe_node {
            self.emit_mutation(&node.id, "upload_file");
        }
        Ok(maybe_node)
    }

    async fn try_rapid_upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: &mut UploadPayload,
        ctx: &UploadContext,
    ) -> VfsResult<Option<VfsNode>> {
        let maybe_node = self
            .inner
            .try_rapid_upload_payload(parent_id, file_name, payload, ctx)
            .await?;
        if let Some(ref node) = maybe_node {
            self.emit_mutation(&node.id, "upload_file");
        }
        Ok(maybe_node)
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
        progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode> {
        let node = self
            .inner
            .upload_file(parent_id, file_name, local_path, progress_tx)
            .await?;
        self.emit_mutation(&node.id, "upload_file");
        Ok(node)
    }

    async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        let node = self
            .inner
            .upload_payload(parent_id, file_name, payload, ctx)
            .await?;
        self.emit_mutation(&node.id, "upload_file");
        Ok(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct DummyReadProvider;

    #[async_trait]
    impl StorageProvider for DummyReadProvider {
        fn provider_type(&self) -> &'static str {
            "dummy"
        }

        async fn list_dir(&self, _dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            Ok(Vec::new())
        }

        async fn stat(&self, _node_id: &str) -> VfsResult<VfsNode> {
            Err(VfsError::NotFound("dummy".to_string()))
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("dummy".to_string()))
        }

        async fn read_range(&self, _node_id: &str, _start: u64, _end: u64) -> VfsResult<ByteStream> {
            Ok(Box::pin(futures_util::stream::once(async {
                Ok(Bytes::from_static(b"ok"))
            })))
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
            Err(VfsError::Unsupported("dummy".to_string()))
        }
    }

    #[tokio::test]
    async fn rate_limit_layer_holds_read_permit_until_stream_drops() {
        let layer = Arc::new(RateLimitLayer::new(
            Arc::new(DummyReadProvider),
            RateLimitConfig {
                enabled: true,
                max_qps: 100,
                max_concurrent_reads: 1,
            },
        ));

        let stream1 = layer.read_range("f1", 0, 2).await.expect("first stream");
        let acquired_second = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&acquired_second);
        let layer2 = Arc::clone(&layer);

        let task2 = tokio::spawn(async move {
            let _stream2 = layer2.read_range("f2", 0, 2).await.expect("second stream");
            flag.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !acquired_second.load(Ordering::SeqCst),
            "首条读流尚未结束或释放时，第二条并发读必须受信号量阻塞"
        );

        drop(stream1);
        task2.await.expect("task2 join");
        assert!(
            acquired_second.load(Ordering::SeqCst),
            "首条读流释放后，第二条读应立即拿到并发槽位"
        );
    }
}
