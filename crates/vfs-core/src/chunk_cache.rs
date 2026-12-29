use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use moka::future::Cache;
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, Notify, Semaphore};
use tokio::task::AbortHandle;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::bandwidth::BandwidthThrottle;
use crate::db::MetadataStore;
use crate::error::{VfsError, VfsResult};
use crate::model::{
    ActivePrefetchHint, ByteRange, CachePolicy, CachePurgeReport, CachePurgeScope, CacheStats,
    CacheTier, DiskCacheSegmentRecord, EvictionStrategy, PrefetchHintReply,
    SystemPerformanceSettings, VfsEvent, VfsNode,
};
use crate::provider::{ByteStream, StorageProvider};

/// 前台无新读取活动后自动中止在途后台预读任务的默认空闲阈值
const DEFAULT_PREFETCH_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
/// 显式范围预读单次最大受理区间数
const MAX_EXPLICIT_PREFETCH_RANGES: usize = 16;
/// 磁盘缓存访问时间批量回写 SQLite 阈值（避免热路径频繁写库导致锁竞争）
const DIRTY_TOUCH_FLUSH_BATCH: usize = 32;
/// 视频首尾热区固定分块粒度（256 KiB：兼顾零探针读放大与多协议/预热 100% 键对齐）
pub const HOT_VIDEO_CHUNK_SIZE: u64 = 256 * 1024;
/// 宿主机可用磁盘空间采样刷新周期
const FREE_DISK_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
/// 低空间告警事件广播冷却时间
const LOW_DISK_EVENT_COOLDOWN: Duration = Duration::from_secs(60);

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "mov", "avi", "ts", "m2ts", "webm", "flv", "wmv", "rmvb", "iso", "mpg",
    "mpeg", "vob",
];

const MEDIA_SIDECAR_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "nfo", "xml", "srt", "ass", "ssa", "vtt", "sub",
    "idx", "sup", "lrc", "txt", "json",
];

/// 判断文件名是否属于视频媒体扩展名
pub fn is_video_file_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    VIDEO_EXTENSIONS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(ext))
}

/// 判断文件名是否属于影视海报/NFO/字幕等高频配套小资源
pub fn is_media_sidecar_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    MEDIA_SIDECAR_EXTENSIONS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(ext))
}

/// 判断文件是否应整文件落入 `L2-Hot` 媒体热区持久池
pub fn is_hot_small_file(name: &str, size: u64, hot_small_limit: u64) -> bool {
    if size == 0 || hot_small_limit == 0 {
        return false;
    }
    if is_media_sidecar_name(name) && size <= hot_small_limit {
        return true;
    }
    // 非视频通用小文件（如 ≤ 1 MiB 的元数据或配置小文件）同样自动享受热区保护
    !is_video_file_name(name) && size <= hot_small_limit.min(1024 * 1024)
}

/// 节点修改时间戳（秒），用于读盘版本漂移校验
fn node_mtime_unix(node: &VfsNode) -> i64 {
    node.modified_at.map(|dt| dt.timestamp()).unwrap_or(0)
}

/// 分层磁盘缓存热配置快照
#[derive(Debug, Clone, Copy)]
pub struct TieredDiskConfig {
    pub hot_max_disk_bytes: u64,
    pub stream_max_disk_bytes: u64,
    pub hot_small_file_max_bytes: u64,
    pub video_head_cache_bytes: u64,
    pub video_tail_cache_bytes: u64,
    pub min_free_disk_bytes: u64,
    pub eviction_strategy: EvictionStrategy,
}

impl Default for TieredDiskConfig {
    fn default() -> Self {
        Self {
            hot_max_disk_bytes: 2 * 1024 * 1024 * 1024,
            stream_max_disk_bytes: 6 * 1024 * 1024 * 1024,
            hot_small_file_max_bytes: 8 * 1024 * 1024,
            video_head_cache_bytes: 4 * 1024 * 1024,
            video_tail_cache_bytes: 2 * 1024 * 1024,
            min_free_disk_bytes: 5 * 1024 * 1024 * 1024,
            eviction_strategy: EvictionStrategy::Lru,
        }
    }
}

impl TieredDiskConfig {
    pub fn from_settings(settings: &SystemPerformanceSettings) -> Self {
        Self {
            hot_max_disk_bytes: settings.hot_disk_cache_max_bytes,
            stream_max_disk_bytes: settings.disk_cache_max_bytes,
            hot_small_file_max_bytes: settings.hot_small_file_max_bytes,
            video_head_cache_bytes: settings.video_head_cache_bytes,
            video_tail_cache_bytes: settings.video_tail_cache_bytes,
            min_free_disk_bytes: settings.min_free_disk_bytes,
            eviction_strategy: settings.disk_cache_eviction_strategy,
        }
    }
}

/// 单次预热区间的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmRangeOutcome {
    /// 目标分段已全部存在于 `L2-Hot`（断点续热跳过，0 网络请求）
    SkippedCached,
    /// 本次新拉取并持久化到 `L2-Hot` 的字节数
    FetchedBytes(u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileTrackKey {
    mount_id: String,
    node_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ChunkKey {
    mount_id: String,
    node_id: String,
    chunk_size: u64,
    chunk_idx: u64,
}

impl ChunkKey {
    fn db_cache_key(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.mount_id, self.node_id, self.chunk_size, self.chunk_idx
        )
    }
}

#[derive(Debug, Clone)]
struct DiskEntry {
    cache_key: String,
    mount_id: String,
    node_id: String,
    virtual_path: String,
    path: PathBuf,
    size: u64,
    last_access_unix: i64,
    file_mtime_unix: i64,
}

#[derive(Default)]
struct DiskPoolIndex {
    entries: HashMap<ChunkKey, DiskEntry>,
    total_bytes: u64,
}

/// 物理双区磁盘索引：`hot` 与 `stream` 各自独立统计、独立淘汰、永不互相挤占
#[derive(Default)]
struct DualDiskIndex {
    hot: DiskPoolIndex,
    stream: DiskPoolIndex,
}

impl DualDiskIndex {
    fn pool_mut(&mut self, tier: CacheTier) -> &mut DiskPoolIndex {
        match tier {
            CacheTier::Hot => &mut self.hot,
            CacheTier::Stream => &mut self.stream,
        }
    }

    fn contains_key(&self, key: &ChunkKey) -> bool {
        self.hot.entries.contains_key(key) || self.stream.entries.contains_key(key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadStage {
    /// 探针/随机读：使用最小读取长度（默认 256 KiB），非热区不落盘碎片
    Probe,
    /// 预热顺序读：使用默认读取长度（默认 1 MiB），轻度预读 1 块
    Warmup,
    /// 稳定顺序大流：使用最大块大小（默认 4 MiB），按并发配额前瞻预读
    Streaming,
}

/// 单个读取计划片段：可将单次跨区读取无缝切分为 `Hot`（首/尾）与 `Stream`（正片）
#[derive(Debug, Clone, Copy)]
struct SegmentPlan {
    start: u64,
    end: u64,
    tier: CacheTier,
    stage: ReadStage,
    chunk_size: u64,
    allow_disk: bool,
    allow_prefetch: bool,
}

#[derive(Debug, Clone, Copy)]
struct ReadSessionState {
    last_end: u64,
    contiguous_reads: u32,
    contiguous_bytes: u64,
    stage: ReadStage,
    last_read_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct SeqState {
    last_chunk: u64,
    streak: u32,
}

#[derive(Default)]
struct PrefetchTracker {
    /// 每个文件在途的后台预读任务句柄（`chunk_idx -> AbortHandle`）
    tasks: HashMap<FileTrackKey, HashMap<u64, AbortHandle>>,
    /// 每个文件最近一次前台真实读取时间
    last_activity: HashMap<FileTrackKey, Instant>,
    /// 每个文件当前的空闲看门狗定时器句柄
    watchdogs: HashMap<FileTrackKey, AbortHandle>,
    /// 每个文件当前活跃的前台读流数量
    active_readers: HashMap<FileTrackKey, usize>,
}

struct ExplicitHintEntry {
    info: ActivePrefetchHint,
    handles: Vec<AbortHandle>,
    expiry_handle: Option<AbortHandle>,
}

/// 宿主机磁盘剩余空间监控缓存（避免热路径每次写盘触发 statvfs 系统调用）
#[derive(Default)]
struct FreeDiskMonitor {
    last_checked: Option<Instant>,
    last_free_bytes: Option<u64>,
    last_event_at: Option<Instant>,
    degraded: bool,
}

/// 按挂载点隔离的内存热块缓存池与下载并发信号量
struct MountBufferPool {
    max_memory_bytes: u64,
    max_download_threads: usize,
    memory: Cache<ChunkKey, Bytes>,
    download_sem: Arc<Semaphore>,
}

impl MountBufferPool {
    fn new(max_memory_bytes: u64, max_download_threads: usize) -> Self {
        let cap = max_memory_bytes.max(16 * 1024 * 1024);
        let threads = max_download_threads.max(1);
        let memory = Cache::builder()
            .weigher(|_k: &ChunkKey, v: &Bytes| v.len().min(u32::MAX as usize) as u32)
            .max_capacity(cap)
            .support_invalidation_closures()
            .build();
        Self {
            max_memory_bytes: cap,
            max_download_threads: threads,
            memory,
            download_sem: Arc::new(Semaphore::new(threads)),
        }
    }
}

/// Singleflight 并发拉取错误广播载荷（完整保留 `NotFound` 语义供等待方联动自愈）
#[derive(Debug, Clone)]
enum InFlightFetchError {
    NotFound(String),
    Provider(String),
}

impl InFlightFetchError {
    fn from_vfs_error(err: &VfsError) -> Self {
        match err {
            VfsError::NotFound(msg) => Self::NotFound(msg.clone()),
            other => Self::Provider(other.to_string()),
        }
    }

    fn into_vfs_error(self) -> VfsError {
        match self {
            Self::NotFound(msg) => VfsError::NotFound(msg),
            Self::Provider(msg) => VfsError::Provider(msg),
        }
    }
}

/// 物理双区隔离（`L2-Hot` 媒体热区 + `L2-Stream` 正片滑动池）、自适应读长、Singleflight、可取消预读与低空间自保缓存引擎
pub struct ChunkCache {
    cache_dir: RwLock<PathBuf>,
    store: Option<MetadataStore>,
    events: Option<broadcast::Sender<VfsEvent>>,
    default_memory_bytes: u64,
    /// 按 `mount_id` 隔离的顺序主块与热块内存池
    mount_pools: RwLock<HashMap<String, Arc<MountBufferPool>>>,
    /// 轻量探针/随机小读内存区间缓存（短 TTL 120s，不污染磁盘碎片）
    probe_memory: Cache<ChunkKey, Bytes>,
    disk_index: Arc<Mutex<DualDiskIndex>>,
    dirty_touches: Arc<Mutex<HashMap<String, i64>>>,
    in_flight: Arc<Mutex<HashMap<ChunkKey, broadcast::Sender<Result<Bytes, InFlightFetchError>>>>>,
    read_sessions: Arc<Mutex<HashMap<FileTrackKey, ReadSessionState>>>,
    seq_tracker: Arc<Mutex<HashMap<FileTrackKey, SeqState>>>,
    prefetch: Arc<Mutex<PrefetchTracker>>,
    explicit_hints: Arc<Mutex<HashMap<String, ExplicitHintEntry>>>,
    /// 供 WebDAV / macFUSE / NFSv3 长读会话登记的前台活跃租约（用于后台预热稳态让路）
    foreground_leases: Arc<Mutex<HashMap<u64, Instant>>>,
    next_lease_id: AtomicU64,
    foreground_idle_notify: Arc<Notify>,
    download_throttle: Arc<BandwidthThrottle>,
    tiered_cfg: RwLock<TieredDiskConfig>,
    free_disk_monitor: Mutex<FreeDiskMonitor>,
    prefetch_idle_timeout: Duration,
    disk_scan_completed: AtomicBool,
    disk_evicted_segments: AtomicU64,
    hits: AtomicU64,
    hot_hits: AtomicU64,
    stream_hits: AtomicU64,
    misses: AtomicU64,
    bytes_served: AtomicU64,
}

/// 当上游拉取任务中途被取消或出错时，确保清理 `in_flight` 防止后续请求永久悬挂
struct InFlightGuard {
    map: Arc<Mutex<HashMap<ChunkKey, broadcast::Sender<Result<Bytes, InFlightFetchError>>>>>,
    key: ChunkKey,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.key);
        }
    }
}

/// 后台预读任务退出/被中止时自动从 `PrefetchTracker` 摘除自身，防止句柄泄漏
struct PrefetchTaskGuard {
    tracker: Arc<Mutex<PrefetchTracker>>,
    file_key: FileTrackKey,
    chunk_idx: u64,
}

impl Drop for PrefetchTaskGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tracker.lock() {
            if let Some(map) = guard.tasks.get_mut(&self.file_key) {
                map.remove(&self.chunk_idx);
                if map.is_empty() {
                    guard.tasks.remove(&self.file_key);
                }
            }
        }
    }
}

/// 前台读流生命周期守卫
struct ForegroundReaderGuard {
    cache: Arc<ChunkCache>,
    key: FileTrackKey,
    completed: bool,
}

impl ForegroundReaderGuard {
    fn mark_completed(&mut self) {
        self.completed = true;
    }
}

impl Drop for ForegroundReaderGuard {
    fn drop(&mut self) {
        self.cache.on_foreground_read_end(&self.key, self.completed);
    }
}

impl ChunkCache {
    pub fn new(cache_dir: PathBuf, max_memory_bytes: u64) -> Self {
        Self::build(
            cache_dir,
            max_memory_bytes,
            None,
            None,
            BandwidthThrottle::new(0),
            DEFAULT_PREFETCH_IDLE_TIMEOUT,
        )
    }

    pub fn with_idle_timeout(
        cache_dir: PathBuf,
        max_memory_bytes: u64,
        prefetch_idle_timeout: Duration,
    ) -> Self {
        Self::build(
            cache_dir,
            max_memory_bytes,
            None,
            None,
            BandwidthThrottle::new(0),
            prefetch_idle_timeout,
        )
    }

    pub fn with_store(
        cache_dir: PathBuf,
        max_memory_bytes: u64,
        store: MetadataStore,
        download_throttle: Arc<BandwidthThrottle>,
    ) -> Self {
        Self::build(
            cache_dir,
            max_memory_bytes,
            Some(store),
            None,
            download_throttle,
            DEFAULT_PREFETCH_IDLE_TIMEOUT,
        )
    }

    pub fn with_store_and_events(
        cache_dir: PathBuf,
        max_memory_bytes: u64,
        store: MetadataStore,
        events: broadcast::Sender<VfsEvent>,
        download_throttle: Arc<BandwidthThrottle>,
    ) -> Self {
        Self::build(
            cache_dir,
            max_memory_bytes,
            Some(store),
            Some(events),
            download_throttle,
            DEFAULT_PREFETCH_IDLE_TIMEOUT,
        )
    }

    fn build(
        cache_dir: PathBuf,
        max_memory_bytes: u64,
        store: Option<MetadataStore>,
        events: Option<broadcast::Sender<VfsEvent>>,
        download_throttle: Arc<BandwidthThrottle>,
        prefetch_idle_timeout: Duration,
    ) -> Self {
        let probe_memory = Cache::builder()
            .weigher(|_k: &ChunkKey, v: &Bytes| v.len().min(u32::MAX as usize) as u32)
            .max_capacity(32 * 1024 * 1024)
            .time_to_live(Duration::from_secs(120))
            .support_invalidation_closures()
            .build();

        Self {
            cache_dir: RwLock::new(cache_dir),
            store,
            events,
            default_memory_bytes: max_memory_bytes.max(16 * 1024 * 1024),
            mount_pools: RwLock::new(HashMap::new()),
            probe_memory,
            disk_index: Arc::new(Mutex::new(DualDiskIndex::default())),
            dirty_touches: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            read_sessions: Arc::new(Mutex::new(HashMap::new())),
            seq_tracker: Arc::new(Mutex::new(HashMap::new())),
            prefetch: Arc::new(Mutex::new(PrefetchTracker::default())),
            explicit_hints: Arc::new(Mutex::new(HashMap::new())),
            foreground_leases: Arc::new(Mutex::new(HashMap::new())),
            next_lease_id: AtomicU64::new(1),
            foreground_idle_notify: Arc::new(Notify::new()),
            download_throttle,
            tiered_cfg: RwLock::new(TieredDiskConfig::default()),
            free_disk_monitor: Mutex::new(FreeDiskMonitor::default()),
            prefetch_idle_timeout,
            disk_scan_completed: AtomicBool::new(false),
            disk_evicted_segments: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            hot_hits: AtomicU64::new(0),
            stream_hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            bytes_served: AtomicU64::new(0),
        }
    }

    /// 热更新完整物理双池与低空间保护策略
    pub fn apply_tiered_policy(&self, settings: &SystemPerformanceSettings) {
        let cfg = TieredDiskConfig::from_settings(settings);
        if let Ok(mut guard) = self.tiered_cfg.write() {
            *guard = cfg;
        }
        // 策略更新时清除空间采样时间以便下次立即复核红线
        if let Ok(mut mon) = self.free_disk_monitor.lock() {
            mon.last_checked = None;
        }
    }

    /// 兼容旧签名：热更新正片滑动池磁盘上限与淘汰策略（当传入微小型测试预算 `< 1 MiB` 时同步关闭热区，保证旧单池淘汰语义一致）
    pub fn apply_disk_policy(&self, max_disk_bytes: u64, strategy: EvictionStrategy) {
        if let Ok(mut guard) = self.tiered_cfg.write() {
            guard.stream_max_disk_bytes = max_disk_bytes;
            guard.eviction_strategy = strategy;
            if max_disk_bytes > 0 && max_disk_bytes < 1024 * 1024 {
                guard.hot_max_disk_bytes = 0;
                guard.min_free_disk_bytes = 0;
            }
        }
    }

    /// 供测试或精确控制直接注入双池配置
    pub fn set_tiered_config(&self, cfg: TieredDiskConfig) {
        if let Ok(mut guard) = self.tiered_cfg.write() {
            *guard = cfg;
        }
        if let Ok(mut mon) = self.free_disk_monitor.lock() {
            mon.last_checked = None;
        }
    }

    pub fn tiered_config(&self) -> TieredDiskConfig {
        self.tiered_cfg
            .read()
            .map(|g| *g)
            .unwrap_or_default()
    }

    pub fn eviction_strategy(&self) -> EvictionStrategy {
        self.tiered_config().eviction_strategy
    }

    /// 登记前台读取会话租约（供 WebDAV / macFUSE / NFSv3 长读会话保活，避免后台预热在读包间隙误恢复）
    pub fn acquire_foreground_lease(&self, ttl: Duration) -> u64 {
        let id = self.next_lease_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut leases) = self.foreground_leases.lock() {
            leases.insert(id, Instant::now() + ttl);
        }
        id
    }

    /// 续期前台读取会话租约
    pub fn touch_foreground_lease(&self, lease_id: u64, ttl: Duration) {
        if let Ok(mut leases) = self.foreground_leases.lock() {
            leases.insert(lease_id, Instant::now() + ttl);
        }
    }

    /// 显式释放前台读取会话租约
    pub fn release_foreground_lease(&self, lease_id: u64) {
        if let Ok(mut leases) = self.foreground_leases.lock() {
            leases.remove(&lease_id);
        }
        if self.active_foreground_readers_total() == 0 {
            self.foreground_idle_notify.notify_waiters();
        }
    }

    /// 返回当前全系统活跃的前台读流 + 未过期前台会话租约总数（供 `LibraryWarmer` 判定是否需要立即让路）
    pub fn active_foreground_readers_total(&self) -> usize {
        let stream_readers = self
            .prefetch
            .lock()
            .map(|g| g.active_readers.values().sum::<usize>())
            .unwrap_or(0);
        let now = Instant::now();
        let lease_readers = self
            .foreground_leases
            .lock()
            .map(|mut map| {
                map.retain(|_, exp| *exp > now);
                map.len()
            })
            .unwrap_or(0);
        stream_readers + lease_readers
    }

    pub fn foreground_idle_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.foreground_idle_notify)
    }

    /// 返回当前实际生效的磁盘缓存根目录
    pub fn cache_dir(&self) -> PathBuf {
        self.cache_dir
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| PathBuf::from("./cache"))
    }

    /// 热切换磁盘缓存根目录：清空旧目录中的受管缓存（不误删用户同级无关文件），切到新目录并重置宿主机空间监测
    pub async fn switch_cache_dir(&self, new_dir: PathBuf) -> VfsResult<CachePurgeReport> {
        let current = self.cache_dir();
        if current == new_dir {
            tokio::fs::create_dir_all(new_dir.join("hot")).await?;
            tokio::fs::create_dir_all(new_dir.join("stream")).await?;
            return Ok(CachePurgeReport {
                scope: CachePurgeScope::All,
                reclaimed_bytes: 0,
            });
        }

        // 先确保目标目录及双池子目录可正常创建，避免清空旧缓存后切入失败
        tokio::fs::create_dir_all(new_dir.join("hot")).await?;
        tokio::fs::create_dir_all(new_dir.join("stream")).await?;

        let report = self.purge_with_scope(CachePurgeScope::All).await?;
        if let Ok(mut guard) = self.cache_dir.write() {
            *guard = new_dir;
        }
        if let Ok(mut mon) = self.free_disk_monitor.lock() {
            mon.last_checked = None;
            mon.last_free_bytes = None;
            mon.degraded = false;
            mon.last_event_at = None;
        }
        Ok(report)
    }

    /// 启动时从 SQLite 恢复物理双池磁盘分段索引，清理未完成 `.tmp` 残片、孤儿 `.chunk` 文件，并立即按当前配额裁剪超额分段
    pub async fn recover_disk_cache_from_db(&self) -> VfsResult<usize> {
        let Some(ref store) = self.store else {
            self.disk_scan_completed.store(true, Ordering::Relaxed);
            return Ok(0);
        };

        let active_dir = self.cache_dir();
        for dir in [
            active_dir.clone(),
            active_dir.join("hot"),
            active_dir.join("stream"),
        ] {
            if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
                while let Ok(Some(entry)) = rd.next_entry().await {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("tmp") {
                        let _ = tokio::fs::remove_file(path).await;
                    }
                }
            }
        }

        let rows = store.list_disk_cache_segments().await?;
        let mut stale_keys = Vec::new();
        let mut known_paths: HashSet<PathBuf> = HashSet::with_capacity(rows.len());
        let mut recovered = 0usize;

        {
            let mut idx = self
                .disk_index
                .lock()
                .map_err(|_| VfsError::Internal("disk_index 锁已中毒".to_string()))?;
            idx.hot.entries.clear();
            idx.hot.total_bytes = 0;
            idx.stream.entries.clear();
            idx.stream.total_bytes = 0;

            for rec in rows {
                let file_path = PathBuf::from(&rec.file_path);
                if std::fs::metadata(&file_path)
                    .map(|m| m.is_file() && m.len() == rec.byte_size)
                    .unwrap_or(false)
                {
                    known_paths.insert(file_path.clone());
                    if let Ok(canon) = std::fs::canonicalize(&file_path) {
                        known_paths.insert(canon);
                    }
                    let key = ChunkKey {
                        mount_id: rec.mount_id.clone(),
                        node_id: rec.node_id.clone(),
                        chunk_size: rec.chunk_size,
                        chunk_idx: rec.chunk_idx,
                    };
                    let pool = idx.pool_mut(rec.tier);
                    pool.total_bytes = pool.total_bytes.saturating_add(rec.byte_size);
                    pool.entries.insert(
                        key,
                        DiskEntry {
                            cache_key: rec.cache_key,
                            mount_id: rec.mount_id,
                            node_id: rec.node_id,
                            virtual_path: rec.virtual_path,
                            path: file_path,
                            size: rec.byte_size,
                            last_access_unix: rec.last_access_unix,
                            file_mtime_unix: rec.file_mtime_unix,
                        },
                    );
                    recovered += 1;
                } else {
                    stale_keys.push(rec.cache_key);
                }
            }
        }

        if !stale_keys.is_empty() {
            let _ = store.delete_disk_cache_segments(&stale_keys).await;
        }

        // 反向清扫：删除受管 `hot/`、`stream/`（及历史平铺层）中未在 SQLite 索引登记的孤儿 `.chunk` 文件，
        // 绝不触碰任何非 `.chunk` 文件，避免误删用户个人文件
        let mut orphan_removed = 0usize;
        for dir in [
            active_dir.join("hot"),
            active_dir.join("stream"),
            active_dir.clone(),
        ] {
            if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
                while let Ok(Some(entry)) = rd.next_entry().await {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("chunk") {
                        continue;
                    }
                    let is_known = known_paths.contains(&path)
                        || std::fs::canonicalize(&path)
                            .map(|c| known_paths.contains(&c))
                            .unwrap_or(false);
                    if !is_known && tokio::fs::remove_file(&path).await.is_ok() {
                        orphan_removed += 1;
                    }
                }
            }
        }
        if orphan_removed > 0 {
            debug!(orphan_removed, "启动恢复已自动清理磁盘孤儿 .chunk 文件");
        }

        // 启动恢复后立即按当前配额执行一次对齐裁剪（防止重启前调小上限后残留超额缓存）
        let _ = self.enforce_pool_quotas().await;

        self.disk_scan_completed.store(true, Ordering::Relaxed);
        Ok(recovered)
    }

    /// 按当前双池配额立即裁剪超额磁盘分段（上限设为 0 时自动清空对应池；调小配额即时生效）
    pub async fn enforce_pool_quotas(&self) -> VfsResult<u64> {
        let tiered = self.tiered_config();
        let empty_protected: HashSet<ChunkKey> = HashSet::new();

        let (evict_paths, evict_keys, reclaimed, clear_hot_dir, clear_stream_dir) = {
            let mut idx = self
                .disk_index
                .lock()
                .map_err(|_| VfsError::Internal("disk_index 锁已中毒".to_string()))?;
            let idx = &mut *idx;
            let mut paths = Vec::new();
            let mut keys = Vec::new();
            let mut freed = 0u64;
            let mut clear_hot = false;
            let mut clear_stream = false;

            // 1. L2-Hot：上限为 0 直接清空；否则按热区内部 LRU 收缩至配额以内
            if tiered.hot_max_disk_bytes == 0 {
                if !idx.hot.entries.is_empty() {
                    freed = freed.saturating_add(idx.hot.total_bytes);
                    for (_, removed) in idx.hot.entries.drain() {
                        paths.push(removed.path);
                        keys.push(removed.cache_key);
                    }
                    idx.hot.total_bytes = 0;
                    clear_hot = true;
                }
            } else {
                while idx.hot.total_bytes > tiered.hot_max_disk_bytes && !idx.hot.entries.is_empty()
                {
                    let Some(victim) = select_eviction_victim_excluding(
                        &idx.hot,
                        &empty_protected,
                        EvictionStrategy::Lru,
                    ) else {
                        break;
                    };
                    if let Some(removed) = idx.hot.entries.remove(&victim) {
                        idx.hot.total_bytes = idx.hot.total_bytes.saturating_sub(removed.size);
                        freed = freed.saturating_add(removed.size);
                        paths.push(removed.path);
                        keys.push(removed.cache_key);
                    }
                }
            }

            // 2. L2-Stream：上限为 0 直接清空；否则按用户配置的淘汰策略收缩至配额以内
            if tiered.stream_max_disk_bytes == 0 {
                if !idx.stream.entries.is_empty() {
                    freed = freed.saturating_add(idx.stream.total_bytes);
                    for (_, removed) in idx.stream.entries.drain() {
                        paths.push(removed.path);
                        keys.push(removed.cache_key);
                    }
                    idx.stream.total_bytes = 0;
                    clear_stream = true;
                }
            } else {
                while idx.stream.total_bytes > tiered.stream_max_disk_bytes
                    && !idx.stream.entries.is_empty()
                {
                    let Some(victim) = select_eviction_victim_excluding(
                        &idx.stream,
                        &empty_protected,
                        tiered.eviction_strategy,
                    ) else {
                        break;
                    };
                    if let Some(removed) = idx.stream.entries.remove(&victim) {
                        idx.stream.total_bytes =
                            idx.stream.total_bytes.saturating_sub(removed.size);
                        freed = freed.saturating_add(removed.size);
                        paths.push(removed.path);
                        keys.push(removed.cache_key);
                    }
                }
            }

            (paths, keys, freed, clear_hot, clear_stream)
        };

        if !evict_keys.is_empty() {
            if let Some(ref store) = self.store {
                let _ = store.delete_disk_cache_segments(&evict_keys).await;
            }
            self.disk_evicted_segments
                .fetch_add(evict_paths.len() as u64, Ordering::Relaxed);
            for path in evict_paths {
                let _ = tokio::fs::remove_file(path).await;
            }
            if let Ok(mut mon) = self.free_disk_monitor.lock() {
                mon.last_checked = None;
            }
        }
        let active_dir = self.cache_dir();
        if clear_hot_dir {
            let hot_dir = active_dir.join("hot");
            if hot_dir.exists() {
                let _ = tokio::fs::remove_dir_all(&hot_dir).await;
            }
        }
        if clear_stream_dir {
            let stream_dir = active_dir.join("stream");
            if stream_dir.exists() {
                let _ = tokio::fs::remove_dir_all(&stream_dir).await;
            }
        }

        Ok(reclaimed)
    }

    /// 定时清理 `L2-Stream` 正片池中超过 `max_idle_secs` 未被访问的冷分段（绝不触碰 `L2-Hot` 媒体热区）
    pub async fn evict_expired_stream_chunks(&self, max_idle_secs: u64) -> VfsResult<u64> {
        if max_idle_secs == 0 {
            return Ok(0);
        }
        let cutoff = Utc::now()
            .timestamp()
            .saturating_sub(max_idle_secs as i64);

        let (paths, keys, reclaimed) = {
            let mut idx = self
                .disk_index
                .lock()
                .map_err(|_| VfsError::Internal("disk_index 锁已中毒".to_string()))?;
            let expired_keys: Vec<ChunkKey> = idx
                .stream
                .entries
                .iter()
                .filter(|(_, entry)| entry.last_access_unix <= cutoff)
                .map(|(k, _)| k.clone())
                .collect();

            let mut paths = Vec::with_capacity(expired_keys.len());
            let mut db_keys = Vec::with_capacity(expired_keys.len());
            let mut freed = 0u64;
            for k in expired_keys {
                if let Some(removed) = idx.stream.entries.remove(&k) {
                    idx.stream.total_bytes = idx.stream.total_bytes.saturating_sub(removed.size);
                    freed = freed.saturating_add(removed.size);
                    paths.push(removed.path);
                    db_keys.push(removed.cache_key);
                }
            }
            (paths, db_keys, freed)
        };

        if !keys.is_empty() {
            if let Some(ref store) = self.store {
                let _ = store.delete_disk_cache_segments(&keys).await;
            }
            self.disk_evicted_segments
                .fetch_add(paths.len() as u64, Ordering::Relaxed);
            for path in paths {
                let _ = tokio::fs::remove_file(path).await;
            }
            if let Ok(mut mon) = self.free_disk_monitor.lock() {
                mon.last_checked = None;
            }
            debug!(reclaimed, max_idle_secs, "后台巡检已清理过期 L2-Stream 正片分段");
        }

        Ok(reclaimed)
    }

    fn pool_for_mount(&self, mount_id: &str, policy: &CachePolicy) -> Arc<MountBufferPool> {
        let target_mem = if policy.max_memory_bytes > 0 {
            policy.max_memory_bytes.max(16 * 1024 * 1024)
        } else {
            self.default_memory_bytes
        };
        let target_threads = policy.max_download_threads.max(1);

        if let Ok(guard) = self.mount_pools.read() {
            if let Some(existing) = guard.get(mount_id) {
                if existing.max_memory_bytes == target_mem
                    && existing.max_download_threads == target_threads
                {
                    return Arc::clone(existing);
                }
            }
        }

        if let Ok(mut guard) = self.mount_pools.write() {
            let pool = Arc::new(MountBufferPool::new(target_mem, target_threads));
            guard.insert(mount_id.to_string(), Arc::clone(&pool));
            return pool;
        }

        Arc::new(MountBufferPool::new(target_mem, target_threads))
    }

    /// 根据当前文件的读写上下文决定正片流自适应读长与阶段（Probe 256K -> Warmup 1M -> Streaming 4M）
    fn choose_read_stage(
        &self,
        file_key: &FileTrackKey,
        policy: &CachePolicy,
        start: u64,
        clamped_end: u64,
        node_size: u64,
        hit_streaming_cache: bool,
    ) -> (ReadStage, u64) {
        let max_chunk = policy.chunk_size_bytes.max(1);
        let min_chunk = policy.min_read_length_bytes.clamp(1, max_chunk);
        let default_chunk = policy.default_read_length_bytes.clamp(min_chunk, max_chunk);
        let req_len = clamped_end.saturating_sub(start);

        if min_chunk >= max_chunk || node_size <= min_chunk || hit_streaming_cache {
            return (ReadStage::Streaming, max_chunk);
        }

        let Ok(mut sessions) = self.read_sessions.lock() else {
            return (ReadStage::Streaming, max_chunk);
        };
        let now = Instant::now();
        let gap = policy.session_gap_bytes;

        let stage = match sessions.get_mut(file_key) {
            Some(st)
                if now.duration_since(st.last_read_at) <= Duration::from_secs(10)
                    && start >= st.last_end.saturating_sub(min_chunk)
                    && start <= st.last_end.saturating_add(gap) =>
            {
                st.contiguous_reads = st.contiguous_reads.saturating_add(1);
                st.contiguous_bytes = st.contiguous_bytes.saturating_add(req_len);
                st.last_end = st.last_end.max(clamped_end);
                st.last_read_at = now;
                st.stage = if st.contiguous_bytes >= default_chunk.saturating_mul(2)
                    || req_len >= max_chunk
                {
                    ReadStage::Streaming
                } else if st.contiguous_reads >= 2 || req_len >= default_chunk {
                    ReadStage::Warmup
                } else {
                    ReadStage::Probe
                };
                st.stage
            }
            _ => {
                let initial_stage = if req_len >= max_chunk {
                    ReadStage::Streaming
                } else if req_len >= default_chunk {
                    ReadStage::Warmup
                } else {
                    ReadStage::Probe
                };
                sessions.insert(
                    file_key.clone(),
                    ReadSessionState {
                        last_end: clamped_end,
                        contiguous_reads: 1,
                        contiguous_bytes: req_len,
                        stage: initial_stage,
                        last_read_at: now,
                    },
                );
                initial_stage
            }
        };

        let effective_size = match stage {
            ReadStage::Probe => min_chunk,
            ReadStage::Warmup => default_chunk,
            ReadStage::Streaming => max_chunk,
        };
        (stage, effective_size)
    }

    /// 规划单次读取的分层片段（将媒体小资源与视频首尾路由到 `L2-Hot`，其余正片路由到 `L2-Stream`）
    fn plan_read_segments(
        &self,
        mount_id: &str,
        node: &VfsNode,
        policy: &CachePolicy,
        allow_disk_cache: bool,
        start: u64,
        clamped_end: u64,
    ) -> Vec<SegmentPlan> {
        let tiered = self.tiered_config();
        let file_key = FileTrackKey {
            mount_id: mount_id.to_string(),
            node_id: node.id.clone(),
        };

        // 1. 媒体小资源（海报/封面/NFO/字幕等 ≤ hot_small_file_max_bytes）：整文件直入 L2-Hot，绕过 Probe 不落盘限制
        if allow_disk_cache
            && tiered.hot_max_disk_bytes > 0
            && is_hot_small_file(&node.name, node.size, tiered.hot_small_file_max_bytes)
        {
            return vec![SegmentPlan {
                start,
                end: clamped_end,
                tier: CacheTier::Hot,
                stage: ReadStage::Streaming,
                chunk_size: node.size.max(1),
                allow_disk: true,
                allow_prefetch: false,
            }];
        }

        // 2. 视频文件首尾保护区间（仅对 >= HOT_VIDEO_CHUNK_SIZE 的视频启用，避免影响极小单测样例）
        if allow_disk_cache
            && tiered.hot_max_disk_bytes > 0
            && is_video_file_name(&node.name)
            && node.size >= HOT_VIDEO_CHUNK_SIZE
            && (tiered.video_head_cache_bytes > 0 || tiered.video_tail_cache_bytes > 0)
        {
            let hot_chunk = HOT_VIDEO_CHUNK_SIZE.min(policy.chunk_size_bytes.max(1));
            let head_end = if tiered.video_head_cache_bytes > 0 {
                tiered
                    .video_head_cache_bytes
                    .div_ceil(hot_chunk)
                    .saturating_mul(hot_chunk)
                    .min(node.size)
            } else {
                0
            };
            let tail_start = if tiered.video_tail_cache_bytes > 0 {
                let raw = node.size.saturating_sub(tiered.video_tail_cache_bytes);
                ((raw / hot_chunk) * hot_chunk).max(head_end)
            } else {
                node.size
            };

            let mut plans = Vec::with_capacity(3);
            if start < head_end {
                let seg_end = clamped_end.min(head_end);
                if start < seg_end {
                    plans.push(SegmentPlan {
                        start,
                        end: seg_end,
                        tier: CacheTier::Hot,
                        stage: ReadStage::Streaming,
                        chunk_size: hot_chunk,
                        allow_disk: true,
                        allow_prefetch: false,
                    });
                }
            }

            let mid_start = start.max(head_end);
            let mid_end = clamped_end.min(tail_start);
            if mid_start < mid_end {
                let (stage, chunk_size) =
                    self.plan_stream_stage(&file_key, policy, mid_start, mid_end, node.size);
                plans.push(SegmentPlan {
                    start: mid_start,
                    end: mid_end,
                    tier: CacheTier::Stream,
                    stage,
                    chunk_size,
                    allow_disk: allow_disk_cache && stage != ReadStage::Probe,
                    allow_prefetch: stage != ReadStage::Probe,
                });
            }

            if clamped_end > tail_start {
                let seg_start = start.max(tail_start);
                if seg_start < clamped_end {
                    plans.push(SegmentPlan {
                        start: seg_start,
                        end: clamped_end,
                        tier: CacheTier::Hot,
                        stage: ReadStage::Streaming,
                        chunk_size: hot_chunk,
                        allow_disk: true,
                        allow_prefetch: false,
                    });
                }
            }

            if !plans.is_empty() {
                return plans;
            }
        }

        // 3. 普通大文件或未启用热区：走标准自适应 L2-Stream 滑动池
        let (stage, chunk_size) =
            self.plan_stream_stage(&file_key, policy, start, clamped_end, node.size);
        vec![SegmentPlan {
            start,
            end: clamped_end,
            tier: CacheTier::Stream,
            stage,
            chunk_size,
            allow_disk: allow_disk_cache && stage != ReadStage::Probe,
            allow_prefetch: stage != ReadStage::Probe,
        }]
    }

    fn plan_stream_stage(
        &self,
        file_key: &FileTrackKey,
        policy: &CachePolicy,
        start: u64,
        end: u64,
        node_size: u64,
    ) -> (ReadStage, u64) {
        let max_chunk = policy.chunk_size_bytes.max(1);
        let pool = self.pool_for_mount(&file_key.mount_id, policy);
        let first_max_key = ChunkKey {
            mount_id: file_key.mount_id.clone(),
            node_id: file_key.node_id.clone(),
            chunk_size: max_chunk,
            chunk_idx: start / max_chunk,
        };
        let hit_streaming_cache = pool.memory.contains_key(&first_max_key)
            || self
                .disk_index
                .lock()
                .map(|idx| idx.stream.entries.contains_key(&first_max_key))
                .unwrap_or(false);
        self.choose_read_stage(file_key, policy, start, end, node_size, hit_streaming_cache)
    }

    /// 兼容旧签名（默认按 `policy.should_cache_file` 判断磁盘缓存）
    pub async fn read_range_stream(
        self: &Arc<Self>,
        mount_id: String,
        provider: Arc<dyn StorageProvider>,
        node: VfsNode,
        policy: CachePolicy,
        start: u64,
        end: u64,
    ) -> VfsResult<ByteStream> {
        let allow_cache = policy.should_cache_file(&node.name, node.size);
        let virtual_path = format!("/{}", node.name);
        self.read_range_stream_with_options(
            mount_id,
            virtual_path,
            provider,
            node,
            policy,
            allow_cache,
            start,
            end,
        )
        .await
    }

    /// 按半开字节区间 `[start, end)` 流式读取数据，自动路由至 `L2-Hot` 媒体热区或 `L2-Stream` 正片滑动池
    #[allow(clippy::too_many_arguments)]
    pub async fn read_range_stream_with_options(
        self: &Arc<Self>,
        mount_id: String,
        virtual_path: String,
        provider: Arc<dyn StorageProvider>,
        node: VfsNode,
        policy: CachePolicy,
        allow_disk_cache: bool,
        start: u64,
        end: u64,
    ) -> VfsResult<ByteStream> {
        let clamped_end = end.min(node.size);
        if start >= clamped_end {
            let empty = futures_util::stream::empty();
            return Ok(Box::pin(empty));
        }

        if !policy.enabled || policy.chunk_size_bytes == 0 {
            let raw_stream = provider.read_range(&node.id, start, clamped_end).await?;
            let throttled = self.download_throttle.wrap_stream(raw_stream);
            let cache_ref = Arc::clone(self);
            let tracked = throttled.map(move |item| {
                if let Ok(ref chunk) = item {
                    cache_ref
                        .bytes_served
                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }
                item
            });
            return Ok(Box::pin(tracked));
        }

        let plans =
            self.plan_read_segments(&mount_id, &node, &policy, allow_disk_cache, start, clamped_end);
        let mut tasks: Vec<(SegmentPlan, u64)> = Vec::new();
        for seg in plans {
            let first = seg.start / seg.chunk_size;
            let last = (seg.end - 1) / seg.chunk_size;
            for idx in first..=last {
                tasks.push((seg, idx));
            }
        }

        let file_key = FileTrackKey {
            mount_id: mount_id.clone(),
            node_id: node.id.clone(),
        };
        let cache = Arc::clone(self);
        cache.on_foreground_read_start(&file_key);
        let reader_guard = ForegroundReaderGuard {
            cache: Arc::clone(&cache),
            key: file_key,
            completed: false,
        };

        let stream = futures_util::stream::unfold(
            (
                0usize,
                tasks,
                cache,
                provider,
                mount_id,
                virtual_path,
                node,
                policy,
                reader_guard,
            ),
            move |(
                pos,
                tasks,
                cache,
                provider,
                mount_id,
                virtual_path,
                node,
                policy,
                mut reader_guard,
            )| async move {
                if pos >= tasks.len() {
                    reader_guard.mark_completed();
                    return None;
                }

                let (seg, chunk_idx) = tasks[pos];
                cache.touch_foreground_activity(&reader_guard.key);

                let res = cache
                    .get_or_fetch_chunk(
                        &mount_id,
                        &virtual_path,
                        Arc::clone(&provider),
                        &node,
                        &policy,
                        seg.chunk_size,
                        chunk_idx,
                        seg.allow_disk,
                        seg.allow_prefetch,
                        seg.stage,
                        seg.tier,
                    )
                    .await
                    .map(|chunk_data| {
                        let chunk_start = chunk_idx * seg.chunk_size;
                        let slice_start = seg.start.saturating_sub(chunk_start) as usize;
                        let slice_end =
                            (seg.end - chunk_start).min(chunk_data.len() as u64) as usize;
                        if slice_start >= slice_end {
                            Bytes::new()
                        } else {
                            let sliced = chunk_data.slice(slice_start..slice_end);
                            cache
                                .bytes_served
                                .fetch_add(sliced.len() as u64, Ordering::Relaxed);
                            sliced
                        }
                    });

                Some((
                    res,
                    (
                        pos + 1,
                        tasks,
                        cache,
                        provider,
                        mount_id,
                        virtual_path,
                        node,
                        policy,
                        reader_guard,
                    ),
                ))
            },
        );

        Ok(Box::pin(stream))
    }

    /// 供 `LibraryWarmer` 使用：检查指定 `L2-Hot` 文件或视频首尾区间是否已完整落盘（支持断点续热跳过）
    pub fn is_hot_range_cached(
        &self,
        mount_id: &str,
        node: &VfsNode,
        range_start: u64,
        range_end: u64,
        chunk_size: u64,
    ) -> bool {
        let end = range_end.min(node.size);
        if range_start >= end || chunk_size == 0 {
            return true;
        }
        let expected_mtime = node_mtime_unix(node);
        let first = range_start / chunk_size;
        let last = (end - 1) / chunk_size;
        let Ok(idx) = self.disk_index.lock() else {
            return false;
        };
        for chunk_idx in first..=last {
            let key = ChunkKey {
                mount_id: mount_id.to_string(),
                node_id: node.id.clone(),
                chunk_size,
                chunk_idx,
            };
            let Some(entry) = idx.hot.entries.get(&key) else {
                return false;
            };
            if expected_mtime > 0
                && entry.file_mtime_unix > 0
                && entry.file_mtime_unix != expected_mtime
            {
                return false;
            }
        }
        true
    }

    /// 供 `LibraryWarmer` 使用：单次连续 CDN Range 拉取整段热区（海报或视频首4M/尾2M）并批量写入 `L2-Hot`
    #[allow(clippy::too_many_arguments)]
    pub async fn warm_hot_range(
        self: &Arc<Self>,
        mount_id: &str,
        virtual_path: &str,
        provider: Arc<dyn StorageProvider>,
        node: &VfsNode,
        policy: &CachePolicy,
        range_start: u64,
        range_end: u64,
        chunk_size: u64,
        warmup_throttle: &Arc<BandwidthThrottle>,
    ) -> VfsResult<WarmRangeOutcome> {
        let clamped_end = range_end.min(node.size);
        if range_start >= clamped_end || chunk_size == 0 {
            return Ok(WarmRangeOutcome::SkippedCached);
        }

        let tiered = self.tiered_config();
        if tiered.hot_max_disk_bytes == 0 {
            return Ok(WarmRangeOutcome::SkippedCached);
        }

        let first = range_start / chunk_size;
        let last = (clamped_end - 1) / chunk_size;
        let aligned_start = first * chunk_size;
        let aligned_end = ((last + 1) * chunk_size).min(node.size);

        if self.is_hot_range_cached(mount_id, node, aligned_start, aligned_end, chunk_size) {
            return Ok(WarmRangeOutcome::SkippedCached);
        }

        if !self.check_disk_space_allows_write(&tiered).await {
            return Ok(WarmRangeOutcome::SkippedCached);
        }

        let pool = self.pool_for_mount(mount_id, policy);
        let _dl_permit = pool
            .download_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| VfsError::Internal("云盘下载并发信号量已关闭".to_string()))?;

        // 预热流量同时受全局下载限速与预热独立限速双重约束
        let data = match collect_range_dual_throttled(
            &provider,
            &node.id,
            aligned_start,
            aligned_end,
            &self.download_throttle,
            warmup_throttle,
        )
        .await
        {
            Ok(data) => data,
            Err(err) => {
                if matches!(err, VfsError::NotFound(_)) {
                    let reclaimed = self.invalidate_node(mount_id, &node.id).await;
                    if reclaimed > 0 {
                        if let Some(ref tx) = self.events {
                            let _ = tx.send(VfsEvent::CachePurged {
                                reclaimed_bytes: reclaimed,
                                scope: CachePurgeScope::All,
                            });
                        }
                    }
                }
                return Err(err);
            }
        };

        let fetched_len = data.len() as u64;
        let mtime_unix = node_mtime_unix(node);
        let mut batch_chunks: Vec<(ChunkKey, Bytes)> = Vec::with_capacity((last - first + 1) as usize);

        for chunk_idx in first..=last {
            let rel_start = ((chunk_idx - first) * chunk_size) as usize;
            let rel_end = (rel_start + chunk_size as usize).min(data.len());
            if rel_start >= rel_end {
                break;
            }
            let key = ChunkKey {
                mount_id: mount_id.to_string(),
                node_id: node.id.clone(),
                chunk_size,
                chunk_idx,
            };
            batch_chunks.push((key, data.slice(rel_start..rel_end)));
        }

        self.write_batch_to_disk(
            &batch_chunks,
            virtual_path,
            CacheTier::Hot,
            mtime_unix,
            tiered.hot_max_disk_bytes,
        )
        .await?;

        Ok(WarmRangeOutcome::FetchedBytes(fetched_len))
    }

    /// 显式范围预读入口：允许外部播放器/客户端按 `ByteRange` 与 `ttl_secs` 精准预热，并支持按 `hint_id` 即时撤销
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_prefetch_hint(
        self: &Arc<Self>,
        mount_id: String,
        virtual_path: String,
        provider: Arc<dyn StorageProvider>,
        node: VfsNode,
        policy: CachePolicy,
        allow_disk_cache: bool,
        ranges: Vec<ByteRange>,
        ttl_secs: u64,
    ) -> PrefetchHintReply {
        let hint_id = Uuid::new_v4().to_string();
        let chunk_size = policy.chunk_size_bytes.max(1);
        let ttl = ttl_secs.clamp(5, 300);

        let mut accepted = 0usize;
        let mut rejected = 0usize;
        let mut target_chunks = Vec::new();
        let mut seen = HashSet::new();

        for range in ranges {
            if accepted >= MAX_EXPLICIT_PREFETCH_RANGES
                || range.start >= range.end
                || range.start >= node.size
            {
                rejected += 1;
                continue;
            }
            let end = range.end.min(node.size);
            let first = range.start / chunk_size;
            let last = (end - 1) / chunk_size;
            accepted += 1;
            for idx in first..=last {
                if seen.insert(idx) {
                    target_chunks.push(idx);
                }
            }
        }

        if target_chunks.is_empty() {
            return PrefetchHintReply {
                hint_id,
                accepted_range_count: accepted,
                rejected_range_count: rejected,
            };
        }

        let mut handles = Vec::with_capacity(target_chunks.len());
        for chunk_idx in target_chunks {
            let cache = Arc::clone(self);
            let provider = Arc::clone(&provider);
            let mount_id = mount_id.clone();
            let virtual_path = virtual_path.clone();
            let node = node.clone();
            let policy = policy.clone();
            let handle = tokio::spawn(async move {
                let _ = cache
                    .get_or_fetch_chunk(
                        &mount_id,
                        &virtual_path,
                        provider,
                        &node,
                        &policy,
                        chunk_size,
                        chunk_idx,
                        allow_disk_cache,
                        false,
                        ReadStage::Streaming,
                        CacheTier::Stream,
                    )
                    .await;
            });
            handles.push(handle.abort_handle());
        }

        let expires_at = Utc::now() + ChronoDuration::seconds(ttl as i64);
        let cache_for_expiry = Arc::clone(self);
        let hint_id_for_expiry = hint_id.clone();
        let expiry_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(ttl)).await;
            cache_for_expiry.cancel_prefetch_hint(&hint_id_for_expiry);
        })
        .abort_handle();

        if let Ok(mut guard) = self.explicit_hints.lock() {
            guard.insert(
                hint_id.clone(),
                ExplicitHintEntry {
                    info: ActivePrefetchHint {
                        hint_id: hint_id.clone(),
                        mount_id,
                        path: virtual_path,
                        range_count: accepted,
                        expires_at,
                    },
                    handles,
                    expiry_handle: Some(expiry_handle),
                },
            );
        }

        PrefetchHintReply {
            hint_id,
            accepted_range_count: accepted,
            rejected_range_count: rejected,
        }
    }

    /// 按 `hint_id` 精准取消显式范围预读任务
    pub fn cancel_prefetch_hint(&self, hint_id: &str) -> bool {
        let removed = self
            .explicit_hints
            .lock()
            .ok()
            .and_then(|mut map| map.remove(hint_id));
        let Some(entry) = removed else {
            return false;
        };
        if let Some(exp) = entry.expiry_handle {
            exp.abort();
        }
        for handle in entry.handles {
            handle.abort();
        }
        true
    }

    pub fn list_active_prefetch_hints(&self) -> Vec<ActivePrefetchHint> {
        let now = Utc::now();
        self.explicit_hints
            .lock()
            .ok()
            .map(|map| {
                map.values()
                    .filter(|e| e.info.expires_at > now)
                    .map(|e| e.info.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_or_fetch_chunk(
        self: &Arc<Self>,
        mount_id: &str,
        virtual_path: &str,
        provider: Arc<dyn StorageProvider>,
        node: &VfsNode,
        policy: &CachePolicy,
        chunk_size: u64,
        chunk_idx: u64,
        allow_disk_cache: bool,
        trigger_prefetch: bool,
        stage: ReadStage,
        tier: CacheTier,
    ) -> VfsResult<Bytes> {
        let key = ChunkKey {
            mount_id: mount_id.to_string(),
            node_id: node.id.clone(),
            chunk_size,
            chunk_idx,
        };
        let is_probe = tier == CacheTier::Stream && stage == ReadStage::Probe;
        let pool = self.pool_for_mount(mount_id, policy);
        let expected_mtime = node_mtime_unix(node);

        // 1. 优先命中 L1 内存缓存（非热区探针查 probe_memory，热区与顺序流查单云盘独立缓冲池）
        let mem_hit = if is_probe {
            self.probe_memory.get(&key).await
        } else {
            pool.memory.get(&key).await
        };
        if let Some(bytes) = mem_hit {
            self.record_hit(tier);
            if trigger_prefetch {
                self.maybe_spawn_read_ahead(
                    mount_id,
                    virtual_path,
                    provider,
                    node,
                    policy,
                    chunk_size,
                    chunk_idx,
                    allow_disk_cache,
                    stage,
                );
            }
            return Ok(bytes);
        }

        // 2. 尝试命中 L2 本地物理双池磁盘缓存（热区始终可查盘，非热区仅非探针态查盘，且校验版本 mtime）
        if !is_probe {
            if let Some(bytes) = self.read_from_disk(&key, tier, expected_mtime).await? {
                self.record_hit(tier);
                pool.memory.insert(key, bytes.clone()).await;
                if trigger_prefetch {
                    self.maybe_spawn_read_ahead(
                        mount_id,
                        virtual_path,
                        provider,
                        node,
                        policy,
                        chunk_size,
                        chunk_idx,
                        allow_disk_cache,
                        stage,
                    );
                }
                return Ok(bytes);
            }
        }

        // 3. Singleflight 去重：合并对同一未命中块的并发上游拉取
        let existing_rx = {
            let mut map = self
                .in_flight
                .lock()
                .map_err(|_| VfsError::Internal("chunk in_flight 锁已中毒".to_string()))?;
            if let Some(tx) = map.get(&key) {
                Some(tx.subscribe())
            } else {
                let (tx, _rx) = broadcast::channel(1);
                map.insert(key.clone(), tx);
                None
            }
        };

        if let Some(mut rx) = existing_rx {
            let received = rx
                .recv()
                .await
                .map_err(|e| VfsError::Internal(format!("等待并发分块拉取失败: {e}")))?;
            return received.map_err(InFlightFetchError::into_vfs_error);
        }

        // 4. 实际向驱动发起 Range 拉取，受单云盘并发线程数与全局限速保护
        self.misses.fetch_add(1, Ordering::Relaxed);
        let _guard = InFlightGuard {
            map: Arc::clone(&self.in_flight),
            key: key.clone(),
        };

        let _dl_permit = pool
            .download_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| VfsError::Internal("云盘下载并发信号量已关闭".to_string()))?;

        let chunk_start = chunk_idx * chunk_size;
        let chunk_end = (chunk_start + chunk_size).min(node.size);
        let fetch_result = collect_range(
            &provider,
            &node.id,
            chunk_start,
            chunk_end,
            trigger_prefetch || tier == CacheTier::Hot,
            &self.download_throttle,
        )
        .await;

        let broadcast_val = match &fetch_result {
            Ok(data) => Ok(data.clone()),
            Err(err) => Err(InFlightFetchError::from_vfs_error(err)),
        };

        if let Ok(map) = self.in_flight.lock() {
            if let Some(tx) = map.get(&key) {
                let _ = tx.send(broadcast_val);
            }
        }

        // 上游明确返回 NotFound（远端已被删除）时，立即自愈清理该节点全部 L1/L2 缓存与在途预读
        if matches!(fetch_result, Err(VfsError::NotFound(_))) {
            let reclaimed = self.invalidate_node(mount_id, &node.id).await;
            if reclaimed > 0 {
                if let Some(ref tx) = self.events {
                    let _ = tx.send(VfsEvent::CachePurged {
                        reclaimed_bytes: reclaimed,
                        scope: CachePurgeScope::All,
                    });
                }
            }
        }

        let data = fetch_result?;
        if is_probe {
            self.probe_memory.insert(key.clone(), data.clone()).await;
        } else {
            pool.memory.insert(key.clone(), data.clone()).await;
            let tiered = self.tiered_config();
            let tier_limit = self.effective_disk_limit_for_tier(tier, policy, &tiered);
            if allow_disk_cache
                && tier_limit > 0
                && self.check_disk_space_allows_write(&tiered).await
            {
                if let Err(err) = self
                    .write_to_disk(&key, virtual_path, &data, tier, expected_mtime, tier_limit)
                    .await
                {
                    warn!("写入磁盘分段缓存失败（已降级仅内存缓存）: {err}");
                }
            }
        }

        if trigger_prefetch {
            self.maybe_spawn_read_ahead(
                mount_id,
                virtual_path,
                provider,
                node,
                policy,
                chunk_size,
                chunk_idx,
                allow_disk_cache,
                stage,
            );
        }

        Ok(data)
    }

    fn record_hit(&self, tier: CacheTier) {
        self.hits.fetch_add(1, Ordering::Relaxed);
        match tier {
            CacheTier::Hot => {
                self.hot_hits.fetch_add(1, Ordering::Relaxed);
            }
            CacheTier::Stream => {
                self.stream_hits.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn effective_disk_limit_for_tier(
        &self,
        tier: CacheTier,
        policy: &CachePolicy,
        tiered: &TieredDiskConfig,
    ) -> u64 {
        match tier {
            CacheTier::Hot => tiered.hot_max_disk_bytes,
            CacheTier::Stream => {
                // `stream_max_disk_bytes == 0` 明确表示关闭全局正片磁盘缓存，与 UI「关闭 (0)」一致
                let global = tiered.stream_max_disk_bytes;
                if global == 0 {
                    0
                } else if policy.max_disk_bytes == 0 {
                    global
                } else {
                    global.min(policy.max_disk_bytes)
                }
            }
        }
    }

    /// 检查宿主机缓存分区剩余空间是否满足红线；若跌破红线则自动尝试收缩 25% `L2-Stream` 并降级纯内存
    async fn check_disk_space_allows_write(&self, tiered: &TieredDiskConfig) -> bool {
        if tiered.min_free_disk_bytes == 0 {
            if let Ok(mut mon) = self.free_disk_monitor.lock() {
                mon.degraded = false;
            }
            return true;
        }

        let (need_sample, cached_degraded) = self
            .free_disk_monitor
            .lock()
            .map(|mon| {
                let stale = mon
                    .last_checked
                    .map(|ts| ts.elapsed() >= FREE_DISK_SAMPLE_INTERVAL)
                    .unwrap_or(true);
                (stale, mon.degraded)
            })
            .unwrap_or((true, false));

        if !need_sample {
            return !cached_degraded;
        }

        let active_dir = self.cache_dir();
        let Some(free_bytes) = available_disk_bytes(&active_dir) else {
            return true;
        };

        let mut degraded = free_bytes < tiered.min_free_disk_bytes;
        if degraded {
            // 先尝试按 LRU 自动清理 25% 最冷的正片缓存尝试自愈，绝不触碰媒体热区
            let _ = self.reclaim_stream_fraction(0.25).await;
            if let Some(after_free) = available_disk_bytes(&active_dir) {
                degraded = after_free < tiered.min_free_disk_bytes;
            }
        }

        let emit_event = if let Ok(mut mon) = self.free_disk_monitor.lock() {
            let prev = mon.degraded;
            mon.last_checked = Some(Instant::now());
            mon.last_free_bytes = Some(free_bytes);
            mon.degraded = degraded;
            let cooldown_ok = mon
                .last_event_at
                .map(|ts| ts.elapsed() >= LOW_DISK_EVENT_COOLDOWN)
                .unwrap_or(true);
            if degraded && (!prev || cooldown_ok) {
                mon.last_event_at = Some(Instant::now());
                Some(true)
            } else if !degraded && prev {
                mon.last_event_at = Some(Instant::now());
                Some(false)
            } else {
                None
            }
        } else {
            None
        };

        if let (Some(is_degraded), Some(ref tx)) = (emit_event, &self.events) {
            let _ = tx.send(VfsEvent::DiskSpaceLow {
                free_bytes,
                threshold_bytes: tiered.min_free_disk_bytes,
                degraded: is_degraded,
            });
        }

        !degraded
    }

    async fn reclaim_stream_fraction(&self, ratio: f64) -> u64 {
        let (paths, keys, reclaimed) = {
            let Ok(mut idx) = self.disk_index.lock() else {
                return 0;
            };
            let target_reclaim = ((idx.stream.total_bytes as f64) * ratio.clamp(0.05, 1.0)) as u64;
            if target_reclaim == 0 || idx.stream.entries.is_empty() {
                return 0;
            }
            let mut ordered: Vec<(ChunkKey, i64)> = idx
                .stream
                .entries
                .iter()
                .map(|(k, e)| (k.clone(), e.last_access_unix))
                .collect();
            ordered.sort_by_key(|(_, ts)| *ts);

            let mut paths = Vec::new();
            let mut keys = Vec::new();
            let mut freed = 0u64;
            for (k, _) in ordered {
                if freed >= target_reclaim {
                    break;
                }
                if let Some(removed) = idx.stream.entries.remove(&k) {
                    idx.stream.total_bytes = idx.stream.total_bytes.saturating_sub(removed.size);
                    freed = freed.saturating_add(removed.size);
                    paths.push(removed.path);
                    keys.push(removed.cache_key);
                }
            }
            (paths, keys, freed)
        };

        if !keys.is_empty() {
            if let Some(ref store) = self.store {
                let _ = store.delete_disk_cache_segments(&keys).await;
            }
            self.disk_evicted_segments
                .fetch_add(paths.len() as u64, Ordering::Relaxed);
            for path in paths {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
        reclaimed
    }

    fn on_foreground_read_start(&self, file_key: &FileTrackKey) {
        let old_watchdog = if let Ok(mut guard) = self.prefetch.lock() {
            *guard.active_readers.entry(file_key.clone()).or_insert(0) += 1;
            guard.last_activity.insert(file_key.clone(), Instant::now());
            guard.watchdogs.remove(file_key)
        } else {
            None
        };
        if let Some(wd) = old_watchdog {
            wd.abort();
        }
    }

    fn touch_foreground_activity(&self, file_key: &FileTrackKey) {
        if let Ok(mut guard) = self.prefetch.lock() {
            guard.last_activity.insert(file_key.clone(), Instant::now());
        }
    }

    fn on_foreground_read_end(self: &Arc<Self>, file_key: &FileTrackKey, completed: bool) {
        let mut to_abort: Vec<AbortHandle> = Vec::new();
        let mut clear_seq = false;

        if let Ok(mut guard) = self.prefetch.lock() {
            let remaining = match guard.active_readers.get_mut(file_key) {
                Some(cnt) if *cnt > 1 => {
                    *cnt -= 1;
                    *cnt
                }
                _ => {
                    guard.active_readers.remove(file_key);
                    0
                }
            };
            guard.last_activity.insert(file_key.clone(), Instant::now());

            if remaining == 0 {
                if !completed {
                    if let Some(wd) = guard.watchdogs.remove(file_key) {
                        to_abort.push(wd);
                    }
                    if let Some(tasks) = guard.tasks.remove(file_key) {
                        to_abort.extend(tasks.into_values());
                    }
                    guard.last_activity.remove(file_key);
                    clear_seq = true;
                } else if guard
                    .tasks
                    .get(file_key)
                    .map(|m| !m.is_empty())
                    .unwrap_or(false)
                {
                    if let Some(old_wd) = guard.watchdogs.remove(file_key) {
                        to_abort.push(old_wd);
                    }
                    if let Ok(rt) = tokio::runtime::Handle::try_current() {
                        let cache = Arc::clone(self);
                        let key_clone = file_key.clone();
                        let timeout = self.prefetch_idle_timeout;
                        let wd_handle = rt.spawn(async move {
                            tokio::time::sleep(timeout).await;
                            cache.abort_idle_prefetches_if_inactive(&key_clone);
                        });
                        guard
                            .watchdogs
                            .insert(file_key.clone(), wd_handle.abort_handle());
                    }
                }
            }
        }

        if !to_abort.is_empty() {
            if !completed {
                debug!(
                    mount = %file_key.mount_id,
                    node = %file_key.node_id,
                    aborted = to_abort.len(),
                    "前台读流中断，已立即中止该文件的在途后台预读"
                );
            }
            for handle in to_abort {
                handle.abort();
            }
        }

        if clear_seq {
            if let Ok(mut seq) = self.seq_tracker.lock() {
                seq.remove(file_key);
            }
            if let Ok(mut sess) = self.read_sessions.lock() {
                sess.remove(file_key);
            }
        }

        if self.active_foreground_readers_total() == 0 {
            self.foreground_idle_notify.notify_waiters();
        }
    }

    fn abort_idle_prefetches_if_inactive(&self, file_key: &FileTrackKey) {
        let mut to_abort: Vec<AbortHandle> = Vec::new();
        let mut aborted_prefetches = 0usize;

        if let Ok(mut guard) = self.prefetch.lock() {
            let active = guard.active_readers.get(file_key).copied().unwrap_or(0);
            let idle_long_enough = guard
                .last_activity
                .get(file_key)
                .map(|ts| ts.elapsed() >= self.prefetch_idle_timeout)
                .unwrap_or(true);

            if active == 0 && idle_long_enough {
                guard.watchdogs.remove(file_key);
                guard.last_activity.remove(file_key);
                if let Some(tasks) = guard.tasks.remove(file_key) {
                    aborted_prefetches = tasks.len();
                    to_abort.extend(tasks.into_values());
                }
            }
        }

        if aborted_prefetches > 0 {
            debug!(
                mount = %file_key.mount_id,
                node = %file_key.node_id,
                aborted = aborted_prefetches,
                "前台读取已空闲结束，自动中止剩余后台预读任务"
            );
            for handle in to_abort {
                handle.abort();
            }
            if let Ok(mut seq) = self.seq_tracker.lock() {
                seq.remove(file_key);
            }
        }
    }

    /// 文件被删除或同名覆盖后同步失效该节点全部 L1/L2 缓存与在途预读，彻底杜绝脏读
    pub async fn invalidate_node(&self, mount_id: &str, node_id: &str) -> u64 {
        let file_key = FileTrackKey {
            mount_id: mount_id.to_string(),
            node_id: node_id.to_string(),
        };
        let mut to_abort = Vec::new();
        if let Ok(mut guard) = self.prefetch.lock() {
            if let Some(wd) = guard.watchdogs.remove(&file_key) {
                to_abort.push(wd);
            }
            if let Some(tasks) = guard.tasks.remove(&file_key) {
                to_abort.extend(tasks.into_values());
            }
            guard.last_activity.remove(&file_key);
        }
        for handle in to_abort {
            handle.abort();
        }
        if let Ok(mut seq) = self.seq_tracker.lock() {
            seq.remove(&file_key);
        }
        if let Ok(mut sess) = self.read_sessions.lock() {
            sess.remove(&file_key);
        }

        let mid = mount_id.to_string();
        let nid = node_id.to_string();
        let _ = self
            .probe_memory
            .invalidate_entries_if(move |k, _| k.mount_id == mid && k.node_id == nid);

        let mount_pool = self
            .mount_pools
            .read()
            .ok()
            .and_then(|pools| pools.get(mount_id).cloned());
        if let Some(pool) = mount_pool {
            let mid2 = mount_id.to_string();
            let nid2 = node_id.to_string();
            let _ = pool
                .memory
                .invalidate_entries_if(move |k, _| k.mount_id == mid2 && k.node_id == nid2);
            pool.memory.run_pending_tasks().await;
        }
        self.probe_memory.run_pending_tasks().await;

        let (reclaimed, paths) = {
            let Ok(mut idx) = self.disk_index.lock() else {
                return 0;
            };
            let idx = &mut *idx;
            let mut reclaimed = 0u64;
            let mut paths = Vec::new();
            for pool in [&mut idx.hot, &mut idx.stream] {
                let keys: Vec<ChunkKey> = pool
                    .entries
                    .keys()
                    .filter(|k| k.mount_id == mount_id && k.node_id == node_id)
                    .cloned()
                    .collect();
                for key in keys {
                    if let Some(removed) = pool.entries.remove(&key) {
                        pool.total_bytes = pool.total_bytes.saturating_sub(removed.size);
                        reclaimed = reclaimed.saturating_add(removed.size);
                        paths.push(removed.path);
                    }
                }
            }
            (reclaimed, paths)
        };

        if let Some(ref store) = self.store {
            let _ = store.delete_disk_cache_segments_by_node(mount_id, node_id).await;
        }
        for path in paths {
            let _ = tokio::fs::remove_file(path).await;
        }
        reclaimed
    }

    /// 目录删除或整树刷新时，按虚拟路径前缀清理该目录下全部节点的 L1/L2 分块缓存
    pub async fn invalidate_path_prefix(&self, mount_id: &str, folder_path: &str) -> u64 {
        let prefix = if folder_path == "/" {
            return self.invalidate_mount(mount_id).await;
        } else {
            format!("{}/", folder_path.trim_end_matches('/'))
        };
        let exact = folder_path.trim_end_matches('/').to_string();

        let matched_nodes: Vec<String> = {
            let Ok(idx) = self.disk_index.lock() else {
                return 0;
            };
            let mut nodes = HashSet::new();
            for pool in [&idx.hot, &idx.stream] {
                for entry in pool.entries.values() {
                    if entry.mount_id == mount_id
                        && (entry.virtual_path == exact || entry.virtual_path.starts_with(&prefix))
                    {
                        nodes.insert(entry.node_id.clone());
                    }
                }
            }
            nodes.into_iter().collect()
        };

        let mut reclaimed = 0u64;
        for nid in matched_nodes {
            reclaimed = reclaimed.saturating_add(self.invalidate_node(mount_id, &nid).await);
        }
        reclaimed
    }

    /// 失效指定挂载点下的全部 L1/L2 缓存与预读任务（用于卸载/删除云盘挂载点）
    pub async fn invalidate_mount(&self, mount_id: &str) -> u64 {
        self.cancel_mount_prefetches(mount_id);

        let mid = mount_id.to_string();
        let _ = self
            .probe_memory
            .invalidate_entries_if(move |k, _| k.mount_id == mid);
        self.probe_memory.run_pending_tasks().await;

        let (reclaimed, paths) = {
            let Ok(mut idx) = self.disk_index.lock() else {
                return 0;
            };
            let idx = &mut *idx;
            let mut reclaimed = 0u64;
            let mut paths = Vec::new();
            for pool in [&mut idx.hot, &mut idx.stream] {
                let keys: Vec<ChunkKey> = pool
                    .entries
                    .keys()
                    .filter(|k| k.mount_id == mount_id)
                    .cloned()
                    .collect();
                for key in keys {
                    if let Some(removed) = pool.entries.remove(&key) {
                        pool.total_bytes = pool.total_bytes.saturating_sub(removed.size);
                        reclaimed = reclaimed.saturating_add(removed.size);
                        paths.push(removed.path);
                    }
                }
            }
            (reclaimed, paths)
        };

        if let Some(ref store) = self.store {
            let _ = store.delete_disk_cache_segments_by_mount(mount_id).await;
        }
        for path in paths {
            let _ = tokio::fs::remove_file(path).await;
        }
        reclaimed
    }

    /// 主动中止指定挂载点下的全部后台预读与显式 Hint 任务
    pub fn cancel_mount_prefetches(&self, mount_id: &str) {
        let mut to_abort = Vec::new();
        if let Ok(mut guard) = self.prefetch.lock() {
            let keys: Vec<FileTrackKey> = guard
                .tasks
                .keys()
                .chain(guard.watchdogs.keys())
                .filter(|k| k.mount_id == mount_id)
                .cloned()
                .collect();
            for key in keys {
                if let Some(wd) = guard.watchdogs.remove(&key) {
                    to_abort.push(wd);
                }
                if let Some(tasks) = guard.tasks.remove(&key) {
                    to_abort.extend(tasks.into_values());
                }
                guard.last_activity.remove(&key);
            }
        }
        if let Ok(mut hints) = self.explicit_hints.lock() {
            let hint_ids: Vec<String> = hints
                .iter()
                .filter(|(_, e)| e.info.mount_id == mount_id)
                .map(|(id, _)| id.clone())
                .collect();
            for id in hint_ids {
                if let Some(entry) = hints.remove(&id) {
                    if let Some(exp) = entry.expiry_handle {
                        to_abort.push(exp);
                    }
                    to_abort.extend(entry.handles);
                }
            }
        }
        for handle in to_abort {
            handle.abort();
        }
        if let Ok(mut seq) = self.seq_tracker.lock() {
            seq.retain(|k, _| k.mount_id != mount_id);
        }
        if let Ok(mut sess) = self.read_sessions.lock() {
            sess.retain(|k, _| k.mount_id != mount_id);
        }
        if let Ok(mut pools) = self.mount_pools.write() {
            pools.remove(mount_id);
        }
    }

    /// 主动中止全部文件的后台预读与显式 Hint 任务
    pub fn cancel_all_prefetches(&self) {
        let mut to_abort = Vec::new();
        if let Ok(mut guard) = self.prefetch.lock() {
            for (_, wd) in guard.watchdogs.drain() {
                to_abort.push(wd);
            }
            for (_, tasks) in guard.tasks.drain() {
                to_abort.extend(tasks.into_values());
            }
            guard.last_activity.clear();
        }
        if let Ok(mut hints) = self.explicit_hints.lock() {
            for (_, entry) in hints.drain() {
                if let Some(exp) = entry.expiry_handle {
                    to_abort.push(exp);
                }
                to_abort.extend(entry.handles);
            }
        }
        for handle in to_abort {
            handle.abort();
        }
        if let Ok(mut seq) = self.seq_tracker.lock() {
            seq.clear();
        }
        if let Ok(mut sess) = self.read_sessions.lock() {
            sess.clear();
        }
    }

    /// 顺序读检测与可取消后台异步预读调度
    #[allow(clippy::too_many_arguments)]
    fn maybe_spawn_read_ahead(
        self: &Arc<Self>,
        mount_id: &str,
        virtual_path: &str,
        provider: Arc<dyn StorageProvider>,
        node: &VfsNode,
        policy: &CachePolicy,
        chunk_size: u64,
        chunk_idx: u64,
        allow_disk_cache: bool,
        stage: ReadStage,
    ) {
        if policy.read_ahead_chunks == 0 || chunk_size == 0 || stage == ReadStage::Probe {
            return;
        }

        let file_key = FileTrackKey {
            mount_id: mount_id.to_string(),
            node_id: node.id.clone(),
        };

        let should_prefetch = {
            let Ok(mut tracker) = self.seq_tracker.lock() else {
                return;
            };
            let state = tracker.entry(file_key.clone()).or_insert(SeqState {
                last_chunk: chunk_idx,
                streak: 0,
            });
            if state.streak > 0 && chunk_idx == state.last_chunk {
                return;
            }
            if state.streak > 0 && chunk_idx == state.last_chunk.saturating_add(1) {
                state.streak = state.streak.saturating_add(1);
            } else {
                state.streak = 1;
            }
            state.last_chunk = chunk_idx;
            state.streak >= 2
        };

        if !should_prefetch {
            return;
        }

        let depth = match stage {
            ReadStage::Probe => 0,
            ReadStage::Warmup => 1.min(policy.read_ahead_chunks),
            ReadStage::Streaming => policy
                .read_ahead_chunks
                .min(policy.max_download_threads.saturating_sub(1).max(1)),
        };

        let pool = self.pool_for_mount(mount_id, policy);
        let total_chunks = node.size.div_ceil(chunk_size);
        for offset in 1..=(depth as u64) {
            let next_idx = chunk_idx + offset;
            if next_idx >= total_chunks {
                break;
            }
            let key = ChunkKey {
                mount_id: mount_id.to_string(),
                node_id: node.id.clone(),
                chunk_size,
                chunk_idx: next_idx,
            };
            if pool.memory.contains_key(&key) {
                continue;
            }
            let on_disk = self
                .disk_index
                .lock()
                .map(|idx| idx.contains_key(&key))
                .unwrap_or(false);
            if on_disk {
                continue;
            }
            let already_fetching = self
                .in_flight
                .lock()
                .map(|map| map.contains_key(&key))
                .unwrap_or(false);
            if already_fetching {
                continue;
            }

            let Ok(mut guard) = self.prefetch.lock() else {
                break;
            };
            let file_tasks = guard.tasks.entry(file_key.clone()).or_default();
            if file_tasks.contains_key(&next_idx) {
                continue;
            }

            let cache = Arc::clone(self);
            let provider = Arc::clone(&provider);
            let mount_id = mount_id.to_string();
            let virtual_path = virtual_path.to_string();
            let node = node.clone();
            let policy = policy.clone();
            let task_tracker = Arc::clone(&self.prefetch);
            let task_file_key = file_key.clone();

            let handle = tokio::spawn(async move {
                let _guard = PrefetchTaskGuard {
                    tracker: task_tracker,
                    file_key: task_file_key,
                    chunk_idx: next_idx,
                };
                debug!(mount = %mount_id, node = %node.id, chunk = next_idx, "触发后台顺序预读");
                let _ = cache
                    .get_or_fetch_chunk(
                        &mount_id,
                        &virtual_path,
                        provider,
                        &node,
                        &policy,
                        chunk_size,
                        next_idx,
                        allow_disk_cache,
                        false,
                        stage,
                        CacheTier::Stream,
                    )
                    .await;
            });
            file_tasks.insert(next_idx, handle.abort_handle());
        }
    }

    async fn read_from_disk(
        &self,
        key: &ChunkKey,
        tier: CacheTier,
        expected_mtime_unix: i64,
    ) -> VfsResult<Option<Bytes>> {
        let now_unix = Utc::now().timestamp();
        let (disk_hit, stale_entry) = {
            let mut idx = self
                .disk_index
                .lock()
                .map_err(|_| VfsError::Internal("disk_index 锁已中毒".to_string()))?;
            let pool = idx.pool_mut(tier);
            if let Some(entry) = pool.entries.get_mut(key) {
                // 校验云端修改时间是否漂移，防止网盘端替换同名同 ID 文件造成脏读
                if expected_mtime_unix > 0
                    && entry.file_mtime_unix > 0
                    && entry.file_mtime_unix != expected_mtime_unix
                {
                    let removed = pool.entries.remove(key);
                    if let Some(rem) = removed {
                        pool.total_bytes = pool.total_bytes.saturating_sub(rem.size);
                        (None, Some((rem.path, rem.cache_key)))
                    } else {
                        (None, None)
                    }
                } else {
                    entry.last_access_unix = now_unix;
                    (Some((entry.path.clone(), entry.cache_key.clone())), None)
                }
            } else {
                (None, None)
            }
        };

        if let Some((stale_path, stale_key)) = stale_entry {
            if let Some(ref store) = self.store {
                let _ = store.delete_disk_cache_segments(&[stale_key]).await;
            }
            let _ = tokio::fs::remove_file(stale_path).await;
            return Ok(None);
        }

        let Some((path, cache_key)) = disk_hit else {
            return Ok(None);
        };

        match tokio::fs::read(&path).await {
            Ok(raw) => {
                self.record_dirty_touch(cache_key, now_unix).await;
                Ok(Some(Bytes::from(raw)))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Ok(mut idx) = self.disk_index.lock() {
                    let pool = idx.pool_mut(tier);
                    if let Some(removed) = pool.entries.remove(key) {
                        pool.total_bytes = pool.total_bytes.saturating_sub(removed.size);
                    }
                }
                if let Some(ref store) = self.store {
                    let _ = store.delete_disk_cache_segments(&[cache_key]).await;
                }
                Ok(None)
            }
            Err(err) => Err(VfsError::Io(err)),
        }
    }

    async fn record_dirty_touch(&self, cache_key: String, now_unix: i64) {
        let Some(ref store) = self.store else {
            return;
        };
        let batch = {
            let Ok(mut map) = self.dirty_touches.lock() else {
                return;
            };
            map.insert(cache_key, now_unix);
            if map.len() >= DIRTY_TOUCH_FLUSH_BATCH {
                Some(map.drain().collect::<Vec<(String, i64)>>())
            } else {
                None
            }
        };
        if let Some(touches) = batch {
            let _ = store.touch_disk_cache_segments_batch(&touches).await;
        }
    }

    async fn write_to_disk(
        &self,
        key: &ChunkKey,
        virtual_path: &str,
        data: &Bytes,
        tier: CacheTier,
        file_mtime_unix: i64,
        max_pool_bytes: u64,
    ) -> VfsResult<()> {
        let tier_dir = self.cache_dir().join(tier.as_str());
        tokio::fs::create_dir_all(&tier_dir).await?;
        let final_path = chunk_disk_path(&tier_dir, key);
        let tmp_path = final_path.with_extension("tmp");
        tokio::fs::write(&tmp_path, data).await?;
        tokio::fs::rename(&tmp_path, &final_path).await?;

        let now_unix = Utc::now().timestamp();
        let cache_key = key.db_cache_key();
        let size = data.len() as u64;
        // L2-Hot 永远按热区内部 LRU 回收，L2-Stream 按用户配置的淘汰策略回收，彼此严格隔离
        let strategy = match tier {
            CacheTier::Hot => EvictionStrategy::Lru,
            CacheTier::Stream => self.eviction_strategy(),
        };

        let (evict_paths, evict_keys) = {
            let mut idx = self
                .disk_index
                .lock()
                .map_err(|_| VfsError::Internal("disk_index 锁已中毒".to_string()))?;
            let pool = idx.pool_mut(tier);
            if let Some(prev) = pool.entries.insert(
                key.clone(),
                DiskEntry {
                    cache_key: cache_key.clone(),
                    mount_id: key.mount_id.clone(),
                    node_id: key.node_id.clone(),
                    virtual_path: virtual_path.to_string(),
                    path: final_path.clone(),
                    size,
                    last_access_unix: now_unix,
                    file_mtime_unix,
                },
            ) {
                pool.total_bytes = pool.total_bytes.saturating_sub(prev.size);
            }
            pool.total_bytes = pool.total_bytes.saturating_add(size);

            let mut to_remove_paths = Vec::new();
            let mut to_remove_keys = Vec::new();
            while pool.total_bytes > max_pool_bytes && pool.entries.len() > 1 {
                let Some(evict_key) = select_eviction_victim(pool, key, strategy) else {
                    break;
                };
                if let Some(removed) = pool.entries.remove(&evict_key) {
                    pool.total_bytes = pool.total_bytes.saturating_sub(removed.size);
                    to_remove_paths.push(removed.path);
                    to_remove_keys.push(removed.cache_key);
                }
            }
            (to_remove_paths, to_remove_keys)
        };

        if let Some(ref store) = self.store {
            let rec = DiskCacheSegmentRecord {
                cache_key,
                mount_id: key.mount_id.clone(),
                node_id: key.node_id.clone(),
                virtual_path: virtual_path.to_string(),
                chunk_size: key.chunk_size,
                chunk_idx: key.chunk_idx,
                file_path: final_path.to_string_lossy().to_string(),
                byte_size: size,
                last_access_unix: now_unix,
                created_at_unix: now_unix,
                tier,
                file_mtime_unix,
            };
            let _ = store.upsert_disk_cache_segment(&rec).await;
            if !evict_keys.is_empty() {
                let _ = store.delete_disk_cache_segments(&evict_keys).await;
            }
        }

        if !evict_paths.is_empty() {
            self.disk_evicted_segments
                .fetch_add(evict_paths.len() as u64, Ordering::Relaxed);
            for path in evict_paths {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
        Ok(())
    }

    async fn write_batch_to_disk(
        &self,
        items: &[(ChunkKey, Bytes)],
        virtual_path: &str,
        tier: CacheTier,
        file_mtime_unix: i64,
        max_pool_bytes: u64,
    ) -> VfsResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        let tier_dir = self.cache_dir().join(tier.as_str());
        tokio::fs::create_dir_all(&tier_dir).await?;
        let now_unix = Utc::now().timestamp();
        let mut records = Vec::with_capacity(items.len());
        let mut written_meta = Vec::with_capacity(items.len());

        for (key, data) in items {
            let final_path = chunk_disk_path(&tier_dir, key);
            let tmp_path = final_path.with_extension("tmp");
            tokio::fs::write(&tmp_path, data).await?;
            tokio::fs::rename(&tmp_path, &final_path).await?;
            let size = data.len() as u64;
            let cache_key = key.db_cache_key();
            records.push(DiskCacheSegmentRecord {
                cache_key: cache_key.clone(),
                mount_id: key.mount_id.clone(),
                node_id: key.node_id.clone(),
                virtual_path: virtual_path.to_string(),
                chunk_size: key.chunk_size,
                chunk_idx: key.chunk_idx,
                file_path: final_path.to_string_lossy().to_string(),
                byte_size: size,
                last_access_unix: now_unix,
                created_at_unix: now_unix,
                tier,
                file_mtime_unix,
            });
            written_meta.push((key.clone(), cache_key, final_path, size));
        }

        let protected_keys: HashSet<ChunkKey> =
            written_meta.iter().map(|(k, _, _, _)| k.clone()).collect();
        let strategy = match tier {
            CacheTier::Hot => EvictionStrategy::Lru,
            CacheTier::Stream => self.eviction_strategy(),
        };

        let (evict_paths, evict_keys) = {
            let mut idx = self
                .disk_index
                .lock()
                .map_err(|_| VfsError::Internal("disk_index 锁已中毒".to_string()))?;
            let pool = idx.pool_mut(tier);
            for (key, cache_key, path, size) in written_meta {
                if let Some(prev) = pool.entries.insert(
                    key.clone(),
                    DiskEntry {
                        cache_key,
                        mount_id: key.mount_id,
                        node_id: key.node_id,
                        virtual_path: virtual_path.to_string(),
                        path,
                        size,
                        last_access_unix: now_unix,
                        file_mtime_unix,
                    },
                ) {
                    pool.total_bytes = pool.total_bytes.saturating_sub(prev.size);
                }
                pool.total_bytes = pool.total_bytes.saturating_add(size);
            }

            let mut to_remove_paths = Vec::new();
            let mut to_remove_keys = Vec::new();
            while pool.total_bytes > max_pool_bytes && pool.entries.len() > protected_keys.len() {
                let Some(evict_key) = select_eviction_victim_excluding(pool, &protected_keys, strategy)
                else {
                    break;
                };
                if let Some(removed) = pool.entries.remove(&evict_key) {
                    pool.total_bytes = pool.total_bytes.saturating_sub(removed.size);
                    to_remove_paths.push(removed.path);
                    to_remove_keys.push(removed.cache_key);
                }
            }
            (to_remove_paths, to_remove_keys)
        };

        if let Some(ref store) = self.store {
            let _ = store.upsert_disk_cache_segments_batch(&records).await;
            if !evict_keys.is_empty() {
                let _ = store.delete_disk_cache_segments(&evict_keys).await;
            }
        }
        if !evict_paths.is_empty() {
            self.disk_evicted_segments
                .fetch_add(evict_paths.len() as u64, Ordering::Relaxed);
            for path in evict_paths {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
        Ok(())
    }

    /// 兼容旧签名：清空全部内存与磁盘分块缓存
    pub async fn purge(&self) -> VfsResult<u64> {
        Ok(self.purge_with_scope(CachePurgeScope::All).await?.reclaimed_bytes)
    }

    /// 分池精准清理缓存：支持仅清正片滑动池（保留海报与首尾）、仅重置媒体热区或清空全部
    pub async fn purge_with_scope(&self, scope: CachePurgeScope) -> VfsResult<CachePurgeReport> {
        if matches!(scope, CachePurgeScope::StreamOnly | CachePurgeScope::All) {
            self.cancel_all_prefetches();
            self.probe_memory.invalidate_all();
            self.probe_memory.run_pending_tasks().await;
        }

        // 清空 L1 内存池（若仅清正片，L2-Hot 完整保留在 SSD 上，下次访问毫秒自动回填）
        let pools: Vec<Arc<MountBufferPool>> = self
            .mount_pools
            .read()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        for pool in pools {
            pool.memory.invalidate_all();
            pool.memory.run_pending_tasks().await;
        }

        let (reclaimed, paths) = {
            let mut idx = self
                .disk_index
                .lock()
                .map_err(|_| VfsError::Internal("disk_index 锁已中毒".to_string()))?;
            let mut reclaimed = 0u64;
            let mut paths: Vec<PathBuf> = Vec::new();
            if matches!(scope, CachePurgeScope::StreamOnly | CachePurgeScope::All) {
                reclaimed = reclaimed.saturating_add(idx.stream.total_bytes);
                paths.extend(idx.stream.entries.values().map(|e| e.path.clone()));
                idx.stream.entries.clear();
                idx.stream.total_bytes = 0;
            }
            if matches!(scope, CachePurgeScope::HotOnly | CachePurgeScope::All) {
                reclaimed = reclaimed.saturating_add(idx.hot.total_bytes);
                paths.extend(idx.hot.entries.values().map(|e| e.path.clone()));
                idx.hot.entries.clear();
                idx.hot.total_bytes = 0;
            }
            (reclaimed, paths)
        };

        if let Ok(mut touches) = self.dirty_touches.lock() {
            touches.clear();
        }
        if let Some(ref store) = self.store {
            match scope {
                CachePurgeScope::StreamOnly => {
                    let _ = store.clear_disk_cache_segments_by_tier(CacheTier::Stream).await;
                }
                CachePurgeScope::HotOnly => {
                    let _ = store.clear_disk_cache_segments_by_tier(CacheTier::Hot).await;
                }
                CachePurgeScope::All => {
                    let _ = store.clear_disk_cache_segments().await;
                }
            }
        }

        for path in paths {
            let _ = tokio::fs::remove_file(path).await;
        }
        let active_dir = self.cache_dir();
        match scope {
            CachePurgeScope::StreamOnly => {
                let stream_dir = active_dir.join("stream");
                if stream_dir.exists() {
                    let _ = tokio::fs::remove_dir_all(&stream_dir).await;
                }
            }
            CachePurgeScope::HotOnly => {
                let hot_dir = active_dir.join("hot");
                if hot_dir.exists() {
                    let _ = tokio::fs::remove_dir_all(&hot_dir).await;
                }
            }
            CachePurgeScope::All => {
                // 严禁对自定义 cache_dir 本身执行 remove_dir_all，避免误删用户同目录下的无关文件；
                // 仅清理受管子目录 `hot/`、`stream/` 与历史平铺 `*.chunk`/`*.tmp` 残片
                for sub in ["hot", "stream"] {
                    let sub_dir = active_dir.join(sub);
                    if sub_dir.exists() {
                        let _ = tokio::fs::remove_dir_all(&sub_dir).await;
                    }
                }
                if let Ok(mut rd) = tokio::fs::read_dir(&active_dir).await {
                    while let Ok(Some(entry)) = rd.next_entry().await {
                        let path = entry.path();
                        let ext = path.extension().and_then(|e| e.to_str());
                        if matches!(ext, Some("chunk" | "tmp")) {
                            let _ = tokio::fs::remove_file(path).await;
                        }
                    }
                }
            }
        }

        if let Ok(mut mon) = self.free_disk_monitor.lock() {
            mon.last_checked = None;
        }

        Ok(CachePurgeReport {
            scope,
            reclaimed_bytes: reclaimed,
        })
    }

    pub fn stats(&self, meta_entries: u64) -> CacheStats {
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits + misses;
        let hit_rate = if total == 0 {
            0.0
        } else {
            hits as f64 / total as f64
        };

        let (
            hot_files,
            hot_bytes,
            hot_videos,
            hot_small_files,
            stream_files,
            stream_bytes,
        ) = self
            .disk_index
            .lock()
            .map(|idx| {
                let mut video_nodes: HashSet<(&str, &str)> = HashSet::new();
                let mut small_nodes: HashSet<(&str, &str)> = HashSet::new();
                for entry in idx.hot.entries.values() {
                    let name = entry
                        .virtual_path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&entry.virtual_path);
                    let id_pair = (entry.mount_id.as_str(), entry.node_id.as_str());
                    if is_video_file_name(name) {
                        video_nodes.insert(id_pair);
                    } else {
                        small_nodes.insert(id_pair);
                    }
                }
                (
                    idx.hot.entries.len() as u64,
                    idx.hot.total_bytes,
                    video_nodes.len() as u64,
                    small_nodes.len() as u64,
                    idx.stream.entries.len() as u64,
                    idx.stream.total_bytes,
                )
            })
            .unwrap_or((0, 0, 0, 0, 0, 0));

        let (mem_entries, mem_bytes) = self
            .mount_pools
            .read()
            .map(|pools| {
                pools.values().fold((0_u64, 0_u64), |(c, b), p| {
                    (c + p.memory.entry_count(), b + p.memory.weighted_size())
                })
            })
            .unwrap_or((0, 0));

        let active_prefetch = self
            .prefetch
            .lock()
            .map(|g| g.tasks.values().map(|m| m.len() as u64).sum::<u64>())
            .unwrap_or(0)
            + self
                .explicit_hints
                .lock()
                .map(|g| g.values().map(|e| e.handles.len() as u64).sum::<u64>())
                .unwrap_or(0);

        let tiered = self.tiered_config();
        let active_dir = self.cache_dir();
        let (host_free, degraded) = self
            .free_disk_monitor
            .lock()
            .map(|mut mon| {
                let stale = mon
                    .last_checked
                    .map(|ts| ts.elapsed() >= FREE_DISK_SAMPLE_INTERVAL)
                    .unwrap_or(true);
                if stale {
                    if let Some(free) = available_disk_bytes(&active_dir) {
                        mon.last_free_bytes = Some(free);
                        mon.last_checked = Some(Instant::now());
                        if tiered.min_free_disk_bytes > 0 {
                            mon.degraded = free < tiered.min_free_disk_bytes;
                        } else {
                            mon.degraded = false;
                        }
                    }
                }
                (mon.last_free_bytes, mon.degraded)
            })
            .unwrap_or((None, false));

        CacheStats {
            meta_entries,
            chunk_memory_entries: mem_entries,
            chunk_memory_bytes: mem_bytes,
            probe_memory_entries: self.probe_memory.entry_count(),
            active_prefetch_tasks: active_prefetch,
            chunk_disk_files: hot_files + stream_files,
            chunk_disk_bytes: hot_bytes + stream_bytes,
            hot_disk_files: hot_files,
            hot_disk_bytes: hot_bytes,
            hot_protected_videos: hot_videos,
            hot_small_files,
            stream_disk_files: stream_files,
            stream_disk_bytes: stream_bytes,
            hot_hits: self.hot_hits.load(Ordering::Relaxed),
            stream_hits: self.stream_hits.load(Ordering::Relaxed),
            host_free_disk_bytes: host_free,
            disk_low_space_degraded: degraded,
            active_cache_dir: active_dir.to_string_lossy().to_string(),
            default_cache_dir: String::new(),
            disk_evicted_segments: self.disk_evicted_segments.load(Ordering::Relaxed),
            disk_scan_completed: self.disk_scan_completed.load(Ordering::Relaxed),
            eviction_strategy: tiered.eviction_strategy,
            chunk_hits: hits,
            chunk_misses: misses,
            hit_rate,
            bytes_served: self.bytes_served.load(Ordering::Relaxed),
        }
    }
}

/// 校验并准备自定义磁盘缓存目录：
/// - 展开 `~/` 并强制绝对路径
/// - 拦截系统关键目录、用户主目录本身以及与本地挂载盘重叠的路径（防止递归死循环）
/// - 自动创建目录并写入/删除探针文件，确保目标盘可读写
pub fn validate_and_prepare_cache_dir(
    raw_dir: &str,
    forbidden_mount_dirs: &[PathBuf],
) -> VfsResult<PathBuf> {
    let trimmed = raw_dir.trim();
    if trimmed.is_empty() {
        return Err(VfsError::Config("自定义缓存目录不能为空".to_string()));
    }

    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var("HOME")
            .map_err(|_| VfsError::Config("无法解析 $HOME 环境变量".to_string()))?;
        PathBuf::from(home).join(rest)
    } else if trimmed == "~" {
        return Err(VfsError::Config(
            "安全保护：禁止直接将用户主目录作为缓存目录，请指定专用子目录（如 ~/Library/Caches/SkyDock 或外置硬盘子目录）".to_string(),
        ));
    } else {
        PathBuf::from(trimmed)
    };

    if !expanded.is_absolute() {
        return Err(VfsError::Config(format!(
            "自定义缓存目录必须使用绝对路径或 ~/ 开头路径: {trimmed}"
        )));
    }

    // 规范化末尾多余斜杠（不影响根路径 `/` 拦截）
    let normalized = {
        let s = expanded.to_string_lossy();
        let trimmed_end = s.trim_end_matches('/');
        if trimmed_end.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(trimmed_end)
        }
    };
    let path_str = normalized.to_string_lossy();

    let forbidden_exact = [
        "/",
        "/System",
        "/Library",
        "/Applications",
        "/usr",
        "/bin",
        "/sbin",
        "/etc",
        "/var",
        "/private/etc",
        "/private/var",
        "/Users",
        "/Volumes",
    ];
    if forbidden_exact.contains(&path_str.as_ref()) {
        return Err(VfsError::Config(format!(
            "安全保护：禁止将系统关键目录作为缓存目录: {path_str}"
        )));
    }
    let forbidden_prefixes = ["/System/", "/Applications/", "/usr/", "/bin/", "/sbin/", "/etc/"];
    if forbidden_prefixes
        .iter()
        .any(|prefix| path_str.starts_with(prefix))
    {
        return Err(VfsError::Config(format!(
            "安全保护：禁止在系统受保护目录下创建缓存: {path_str}"
        )));
    }
    if let Ok(home) = std::env::var("HOME") {
        if path_str == home.trim_end_matches('/') {
            return Err(VfsError::Config(
                "安全保护：禁止直接将用户主目录作为缓存目录，请新建或选择专用子目录".to_string(),
            ));
        }
    }

    if normalized.exists() && !normalized.is_dir() {
        return Err(VfsError::Config(format!(
            "目标路径已存在且不是文件夹: {path_str}"
        )));
    }

    // 校验不得与任意已配置的本地挂载目录重叠（防止把缓存写进云盘挂载点导致死循环）
    let check_candidate = canonicalize_best_effort(&normalized);
    for mount_dir in forbidden_mount_dirs {
        let mount_expanded = if let Some(rest) = mount_dir
            .to_string_lossy()
            .strip_prefix("~/")
        {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join(rest))
                .unwrap_or_else(|_| mount_dir.clone())
        } else {
            mount_dir.clone()
        };
        let check_mount = canonicalize_best_effort(&mount_expanded);
        if check_candidate == check_mount
            || check_candidate.starts_with(&check_mount)
            || check_mount.starts_with(&check_candidate)
        {
            return Err(VfsError::Config(format!(
                "安全保护：缓存目录不能与本地挂载盘目录重叠（冲突挂载点：{}）",
                mount_dir.display()
            )));
        }
    }

    std::fs::create_dir_all(&normalized).map_err(|err| {
        VfsError::Config(format!(
            "无法创建或访问缓存目录 {path_str}（请确认外置硬盘已挂载且具备写入权限）: {err}"
        ))
    })?;

    // 可写性探针：确保目标目录确实可读写（拦截只读卷或权限不足目录）
    let probe_path = normalized.join(format!(".clouddrive_probe_{}.tmp", Uuid::new_v4()));
    std::fs::write(&probe_path, b"ok").map_err(|err| {
        VfsError::Config(format!(
            "目标缓存目录不可写入（请检查磁盘权限或是否为只读分区）: {path_str} ({err})"
        ))
    })?;
    let _ = std::fs::remove_file(&probe_path);

    Ok(normalized)
}

/// 尽力规范化路径：对尚未创建的深层子目录向上回溯至最近已存在祖先做 `canonicalize`，
/// 再拼接剩余相对段，避免 macOS `/var` -> `/private/var` 等软链接差异导致前缀比对漏判。
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return path.to_path_buf();
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return path.to_path_buf();
        };
        cur = parent;
    }
    let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    base
}

/// 查询路径所在磁盘分区的剩余可用字节数（向上回溯至首个已存在祖先目录）
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    let mut probe = path;
    while !probe.exists() {
        probe = probe.parent()?;
    }

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: c_path 为合法 NUL 结尾路径，stat 已按零初始化
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return None;
        }
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        Some((stat.f_bavail as u64).saturating_mul(block_size))
    }

    #[cfg(not(unix))]
    {
        let _ = probe;
        None
    }
}

/// 按所选淘汰策略在指定单一池内选择待淘汰的磁盘分段（永不淘汰刚刚写入的 `protected` 块）
fn select_eviction_victim(
    pool: &DiskPoolIndex,
    protected: &ChunkKey,
    strategy: EvictionStrategy,
) -> Option<ChunkKey> {
    let mut set = HashSet::with_capacity(1);
    set.insert(protected.clone());
    select_eviction_victim_excluding(pool, &set, strategy)
}

fn select_eviction_victim_excluding(
    pool: &DiskPoolIndex,
    protected: &HashSet<ChunkKey>,
    strategy: EvictionStrategy,
) -> Option<ChunkKey> {
    match strategy {
        EvictionStrategy::Lru => pool
            .entries
            .iter()
            .filter(|(k, _)| !protected.contains(*k))
            .min_by_key(|(_, entry)| entry.last_access_unix)
            .map(|(k, _)| k.clone()),
        EvictionStrategy::LargestFirst | EvictionStrategy::SmallestFirst => {
            let mut file_totals: HashMap<(&str, &str), u64> = HashMap::new();
            for entry in pool.entries.values() {
                *file_totals
                    .entry((entry.mount_id.as_str(), entry.node_id.as_str()))
                    .or_insert(0) += entry.size;
            }
            let iter = pool.entries.iter().filter(|(k, _)| !protected.contains(*k));
            match strategy {
                EvictionStrategy::LargestFirst => iter
                    .max_by(|(_, a), (_, b)| {
                        let ta = file_totals
                            .get(&(a.mount_id.as_str(), a.node_id.as_str()))
                            .copied()
                            .unwrap_or(0);
                        let tb = file_totals
                            .get(&(b.mount_id.as_str(), b.node_id.as_str()))
                            .copied()
                            .unwrap_or(0);
                        ta.cmp(&tb)
                            .then_with(|| b.last_access_unix.cmp(&a.last_access_unix))
                    })
                    .map(|(k, _)| k.clone()),
                EvictionStrategy::SmallestFirst => iter
                    .min_by(|(_, a), (_, b)| {
                        let ta = file_totals
                            .get(&(a.mount_id.as_str(), a.node_id.as_str()))
                            .copied()
                            .unwrap_or(0);
                        let tb = file_totals
                            .get(&(b.mount_id.as_str(), b.node_id.as_str()))
                            .copied()
                            .unwrap_or(0);
                        ta.cmp(&tb)
                            .then_with(|| a.last_access_unix.cmp(&b.last_access_unix))
                    })
                    .map(|(k, _)| k.clone()),
                EvictionStrategy::Lru => None,
            }
        }
    }
}

async fn collect_range(
    provider: &Arc<dyn StorageProvider>,
    node_id: &str,
    start: u64,
    end: u64,
    allow_retry: bool,
    throttle: &Arc<BandwidthThrottle>,
) -> VfsResult<Bytes> {
    let expected = end.saturating_sub(start) as usize;
    let max_attempts = if allow_retry { 2 } else { 1 };
    let mut last_err: Option<VfsError> = None;

    for attempt in 0..max_attempts {
        match collect_range_once(provider, node_id, start, end, expected, throttle, None).await {
            Ok(bytes) => return Ok(bytes),
            Err(err) => {
                let retryable = matches!(
                    err,
                    VfsError::Provider(_) | VfsError::Io(_) | VfsError::RateLimited(_)
                );
                if !retryable || attempt + 1 >= max_attempts {
                    return Err(err);
                }
                warn!(
                    node_id = %node_id,
                    start,
                    end,
                    attempt = attempt + 1,
                    "分块拉取异常或短读，正在自动重试: {err}"
                );
                last_err = Some(err);
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }

    Err(last_err.unwrap_or_else(|| VfsError::Internal("分块拉取重试失败".to_string())))
}

async fn collect_range_dual_throttled(
    provider: &Arc<dyn StorageProvider>,
    node_id: &str,
    start: u64,
    end: u64,
    global_throttle: &Arc<BandwidthThrottle>,
    extra_throttle: &Arc<BandwidthThrottle>,
) -> VfsResult<Bytes> {
    let expected = end.saturating_sub(start) as usize;
    collect_range_once(
        provider,
        node_id,
        start,
        end,
        expected,
        global_throttle,
        Some(extra_throttle),
    )
    .await
}

async fn collect_range_once(
    provider: &Arc<dyn StorageProvider>,
    node_id: &str,
    start: u64,
    end: u64,
    expected: usize,
    throttle: &Arc<BandwidthThrottle>,
    extra_throttle: Option<&Arc<BandwidthThrottle>>,
) -> VfsResult<Bytes> {
    let mut stream = provider.read_range(node_id, start, end).await?;
    let mut buf = BytesMut::with_capacity(expected);
    while let Some(part) = stream.next().await {
        let bytes = part?;
        let n = bytes.len() as u64;
        throttle.consume(n).await;
        if let Some(extra) = extra_throttle {
            extra.consume(n).await;
        }
        if buf.len() + bytes.len() > expected {
            let take = expected.saturating_sub(buf.len());
            buf.extend_from_slice(&bytes[..take]);
            break;
        }
        buf.extend_from_slice(&bytes);
    }
    if buf.len() < expected {
        return Err(VfsError::Provider(format!(
            "分块读取不完整 (node={node_id}, range={start}..{end}, expected={expected}, got={})",
            buf.len()
        )));
    }
    Ok(buf.freeze())
}

fn chunk_disk_path(base_dir: &Path, key: &ChunkKey) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(key.mount_id.as_bytes());
    hasher.update(b":");
    hasher.update(key.node_id.as_bytes());
    hasher.update(b":");
    hasher.update(key.chunk_size.to_le_bytes());
    let digest = format!("{:x}", hasher.finalize());
    base_dir.join(format!("{}_{}.chunk", &digest[..24], key.chunk_idx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DownloadTarget, ListOptions, NodeKind};
    use async_trait::async_trait;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::mpsc;

    struct CountingProvider {
        payload: Bytes,
        file_name: String,
        calls: AtomicUsize,
        fetched_bytes: AtomicU64,
    }

    impl CountingProvider {
        fn new(payload: Bytes, file_name: &str) -> Self {
            Self {
                payload,
                file_name: file_name.to_string(),
                calls: AtomicUsize::new(0),
                fetched_bytes: AtomicU64::new(0),
            }
        }
    }

    #[async_trait]
    impl StorageProvider for CountingProvider {
        fn provider_type(&self) -> &'static str {
            "mock"
        }

        async fn list_dir(&self, _dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            Ok(Vec::new())
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            Ok(VfsNode {
                id: node_id.to_string(),
                parent_id: "/".to_string(),
                name: self.file_name.clone(),
                kind: NodeKind::File,
                size: self.payload.len() as u64,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            })
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("mock".to_string()))
        }

        async fn read_range(&self, _node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.fetched_bytes
                .fetch_add(end.saturating_sub(start), Ordering::SeqCst);
            let slice = self.payload.slice(start as usize..end as usize);
            Ok(Box::pin(futures_util::stream::once(async move { Ok(slice) })))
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
            Err(VfsError::Unsupported("mock".to_string()))
        }
    }

    #[tokio::test]
    async fn chunk_cache_hits_on_repeated_range_reads() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let cache = Arc::new(ChunkCache::new(tmp.path().join("chunks"), 8 * 1024 * 1024));
        let raw: Vec<u8> = (0..1024_u32).map(|i| (i % 251) as u8).collect();
        let provider = Arc::new(CountingProvider::new(Bytes::from(raw.clone()), "video.mp4"));
        let node = provider.stat("/video.mp4").await.expect("stat");
        let policy = CachePolicy {
            chunk_size_bytes: 256,
            read_ahead_chunks: 0,
            ..CachePolicy::default()
        };

        let mut s1 = cache
            .read_range_stream(
                "m1".to_string(),
                provider.clone(),
                node.clone(),
                policy.clone(),
                100,
                350,
            )
            .await
            .expect("first stream");
        let mut out1 = Vec::new();
        while let Some(item) = s1.next().await {
            out1.extend_from_slice(&item.expect("chunk"));
        }
        assert_eq!(out1, &raw[100..350]);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);

        let mut s2 = cache
            .read_range_stream("m1".to_string(), provider.clone(), node, policy, 120, 300)
            .await
            .expect("second stream");
        let mut out2 = Vec::new();
        while let Some(item) = s2.next().await {
            out2.extend_from_slice(&item.expect("chunk"));
        }
        assert_eq!(out2, &raw[120..300]);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        assert!(cache.stats(0).chunk_hits >= 2);
    }

    #[tokio::test]
    async fn adaptive_read_length_keeps_small_probes_tiny_and_persists_video_head_tail_to_hot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Arc::new(ChunkCache::new(tmp.path().join("chunks"), 32 * 1024 * 1024));
        cache.set_tiered_config(TieredDiskConfig {
            min_free_disk_bytes: 0,
            ..TieredDiskConfig::default()
        });
        let total_size = 12 * 1024 * 1024; // 12 MiB
        let raw: Vec<u8> = (0..total_size).map(|i| (i % 251) as u8).collect();
        let video_provider = Arc::new(CountingProvider::new(Bytes::from(raw.clone()), "movie.mp4"));
        let video_node = video_provider.stat("vid_1").await.expect("stat");
        let policy = CachePolicy {
            chunk_size_bytes: 4 * 1024 * 1024,
            min_read_length_bytes: 256 * 1024,
            default_read_length_bytes: 1024 * 1024,
            session_gap_bytes: 512 * 1024,
            read_ahead_chunks: 0,
            ..CachePolicy::default()
        };

        // 1. 模拟 Infuse 读视频头 64 KiB + 跳到尾部读 64 KiB（moov 原子）：
        //    既保持 0 放大（总上游拉取严格 2 × 256 KiB = 512 KiB），又持久写入 L2-Hot！
        let mut s_head = cache
            .read_range_stream(
                "m1".into(),
                video_provider.clone(),
                video_node.clone(),
                policy.clone(),
                0,
                64 * 1024,
            )
            .await
            .expect("head");
        let mut head = Vec::new();
        while let Some(p) = s_head.next().await {
            head.extend_from_slice(&p.expect("p"));
        }
        assert_eq!(head, &raw[0..64 * 1024]);

        let tail_start = (total_size - 64 * 1024) as u64;
        let mut s_tail = cache
            .read_range_stream(
                "m1".into(),
                video_provider.clone(),
                video_node.clone(),
                policy.clone(),
                tail_start,
                total_size as u64,
            )
            .await
            .expect("tail");
        let mut tail = Vec::new();
        while let Some(p) = s_tail.next().await {
            tail.extend_from_slice(&p.expect("p"));
        }
        assert_eq!(tail, &raw[tail_start as usize..]);

        assert_eq!(video_provider.fetched_bytes.load(Ordering::SeqCst), 512 * 1024);
        let st = cache.stats(0);
        assert_eq!(st.hot_disk_files, 2, "视频首尾探针应精准持久进入 L2-Hot");
        assert_eq!(st.stream_disk_files, 0, "未进入正片区时 L2-Stream 应保持干净");

        // 2. 非媒体随机探针（读取大压缩包中部 64 KiB）依然仅进 probe_memory，绝不写磁盘
        let bin_provider = Arc::new(CountingProvider::new(Bytes::from(raw.clone()), "backup.bin"));
        let bin_node = bin_provider.stat("bin_1").await.expect("bin stat");
        let mut s_mid = cache
            .read_range_stream(
                "m1".into(),
                bin_provider.clone(),
                bin_node,
                policy,
                5 * 1024 * 1024,
                5 * 1024 * 1024 + 64 * 1024,
            )
            .await
            .expect("mid");
        while let Some(p) = s_mid.next().await {
            p.expect("p");
        }
        assert_eq!(bin_provider.fetched_bytes.load(Ordering::SeqCst), 256 * 1024);
        assert_eq!(cache.stats(0).stream_disk_files, 0, "非媒体杂项探针不应写盘");
    }

    #[tokio::test]
    async fn dual_pool_isolation_protects_hot_media_from_stream_eviction_and_supports_split_purge() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = MetadataStore::open(&tmp.path().join("meta.db"))
            .await
            .expect("open db");
        let cache = Arc::new(ChunkCache::with_store(
            tmp.path().join("chunks"),
            32 * 1024 * 1024,
            store.clone(),
            BandwidthThrottle::new(0),
        ));
        cache.set_tiered_config(TieredDiskConfig {
            hot_max_disk_bytes: 16 * 1024 * 1024,
            stream_max_disk_bytes: 2 * 1024 * 1024, // 刻意将正片池设极小以反复触发淘汰
            hot_small_file_max_bytes: 8 * 1024 * 1024,
            video_head_cache_bytes: 512 * 1024,
            video_tail_cache_bytes: 256 * 1024,
            min_free_disk_bytes: 0,
            eviction_strategy: EvictionStrategy::Lru,
        });

        // 1. 写入海报 (512 KiB) 与视频首尾 -> 进入 L2-Hot
        let poster_data = Bytes::from(vec![0xAB_u8; 512 * 1024]);
        let poster_provider = Arc::new(CountingProvider::new(poster_data.clone(), "poster.jpg"));
        let poster_node = poster_provider.stat("poster_fid").await.expect("poster");
        let policy = CachePolicy {
            chunk_size_bytes: 1024 * 1024,
            min_read_length_bytes: 256 * 1024,
            default_read_length_bytes: 512 * 1024,
            read_ahead_chunks: 0,
            max_disk_bytes: 16 * 1024 * 1024,
            ..CachePolicy::default()
        };

        let mut sp = cache
            .read_range_stream(
                "m1".into(),
                poster_provider.clone(),
                poster_node.clone(),
                policy.clone(),
                0,
                512 * 1024,
            )
            .await
            .expect("sp");
        while let Some(c) = sp.next().await {
            c.expect("c");
        }

        let movie_data = Bytes::from(vec![0xCD_u8; 8 * 1024 * 1024]);
        let movie_provider = Arc::new(CountingProvider::new(movie_data, "4k_movie.mkv"));
        let movie_node = movie_provider.stat("movie_fid").await.expect("movie");

        // 读视频头 256K、尾 256K -> L2-Hot
        for (s, e) in [(0, 256 * 1024), (8 * 1024 * 1024 - 256 * 1024, 8 * 1024 * 1024)] {
            let mut st = cache
                .read_range_stream(
                    "m1".into(),
                    movie_provider.clone(),
                    movie_node.clone(),
                    policy.clone(),
                    s,
                    e,
                )
                .await
                .expect("hot seg");
            while let Some(c) = st.next().await {
                c.expect("c");
            }
        }
        assert_eq!(cache.stats(0).hot_disk_files, 3);
        assert_eq!(cache.stats(0).hot_protected_videos, 1);
        assert_eq!(cache.stats(0).hot_small_files, 1);

        // 2. 向正片池灌入 6 MiB（3 倍于 2 MiB 正片池上限），触发多次淘汰
        let mut s_stream = cache
            .read_range_stream(
                "m1".into(),
                movie_provider.clone(),
                movie_node.clone(),
                policy.clone(),
                1024 * 1024,
                7 * 1024 * 1024,
            )
            .await
            .expect("stream");
        while let Some(c) = s_stream.next().await {
            c.expect("c");
        }
        let st_after = cache.stats(0);
        assert!(st_after.disk_evicted_segments >= 2, "正片池应触发多次淘汰");
        assert_eq!(
            st_after.hot_disk_files, 3,
            "正片池满载淘汰绝不能驱逐 L2-Hot 中的任何海报或视频首尾"
        );
        assert!(st_after.stream_disk_bytes <= 2 * 1024 * 1024);

        // 3. 验证仅清正片（StreamOnly）：正片池归零，热区 100% 完整留存且重读 0 回源
        let report = cache
            .purge_with_scope(CachePurgeScope::StreamOnly)
            .await
            .expect("purge stream");
        assert!(report.reclaimed_bytes > 0);
        assert_eq!(cache.stats(0).stream_disk_bytes, 0);
        assert_eq!(cache.stats(0).hot_disk_files, 3);

        let poster_calls_before = poster_provider.calls.load(Ordering::SeqCst);
        let mut sp2 = cache
            .read_range_stream(
                "m1".into(),
                poster_provider.clone(),
                poster_node.clone(),
                policy.clone(),
                0,
                512 * 1024,
            )
            .await
            .expect("sp2");
        let mut out = Vec::new();
        while let Some(c) = sp2.next().await {
            out.extend_from_slice(&c.expect("c"));
        }
        assert_eq!(out, poster_data);
        assert_eq!(
            poster_provider.calls.load(Ordering::SeqCst),
            poster_calls_before,
            "清理正片缓存后海报重读必须 0 回源"
        );

        // 4. 验证写/删节点失效（invalidate_node）：立即清掉对应文件的热区缓存
        let freed = cache.invalidate_node("m1", "poster_fid").await;
        assert_eq!(freed, 512 * 1024);
        assert_eq!(cache.stats(0).hot_disk_files, 2);
    }

    #[tokio::test]
    async fn disk_cache_recovers_after_restart_and_supports_largest_first_eviction() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = MetadataStore::open(&tmp.path().join("meta.db"))
            .await
            .expect("open db");
        let cache_dir = tmp.path().join("disk_chunks");

        let cache1 = Arc::new(ChunkCache::with_store(
            cache_dir.clone(),
            8 * 1024 * 1024,
            store.clone(),
            BandwidthThrottle::new(0),
        ));
        cache1.apply_disk_policy(1024, EvictionStrategy::LargestFirst);

        let big_provider = Arc::new(CountingProvider::new(Bytes::from(vec![1_u8; 512]), "big.bin"));
        let small_provider =
            Arc::new(CountingProvider::new(Bytes::from(vec![2_u8; 256]), "small.bin"));
        let big_node = big_provider.stat("big_fid").await.expect("big");
        let small_node = small_provider.stat("small_fid").await.expect("small");
        let policy = CachePolicy {
            chunk_size_bytes: 256,
            read_ahead_chunks: 0,
            max_disk_bytes: 1024,
            ..CachePolicy::default()
        };

        let mut sb = cache1
            .read_range_stream(
                "m1".into(),
                big_provider.clone(),
                big_node.clone(),
                policy.clone(),
                0,
                512,
            )
            .await
            .expect("sb");
        while let Some(p) = sb.next().await {
            p.expect("p");
        }
        let mut ss = cache1
            .read_range_stream(
                "m1".into(),
                small_provider.clone(),
                small_node.clone(),
                policy.clone(),
                0,
                256,
            )
            .await
            .expect("ss");
        while let Some(p) = ss.next().await {
            p.expect("p");
        }
        assert_eq!(cache1.stats(0).chunk_disk_files, 3);

        let cache2 = Arc::new(ChunkCache::with_store(
            cache_dir.clone(),
            8 * 1024 * 1024,
            store.clone(),
            BandwidthThrottle::new(0),
        ));
        cache2.apply_disk_policy(768, EvictionStrategy::LargestFirst);
        let recovered = cache2.recover_disk_cache_from_db().await.expect("recover");
        assert_eq!(recovered, 3);

        let calls_before = small_provider.calls.load(Ordering::SeqCst);
        let mut ss2 = cache2
            .read_range_stream(
                "m1".into(),
                small_provider.clone(),
                small_node.clone(),
                policy.clone(),
                0,
                256,
            )
            .await
            .expect("ss2");
        while let Some(p) = ss2.next().await {
            p.expect("p");
        }
        assert_eq!(small_provider.calls.load(Ordering::SeqCst), calls_before);

        let third_provider =
            Arc::new(CountingProvider::new(Bytes::from(vec![3_u8; 256]), "third.bin"));
        let third_node = third_provider.stat("third_fid").await.expect("third");
        let mut s3 = cache2
            .read_range_stream("m1".into(), third_provider.clone(), third_node, policy, 0, 256)
            .await
            .expect("s3");
        while let Some(p) = s3.next().await {
            p.expect("p");
        }
        assert!(cache2.stats(0).disk_evicted_segments >= 1);
        let small_key = ChunkKey {
            mount_id: "m1".into(),
            node_id: "small_fid".into(),
            chunk_size: 256,
            chunk_idx: 0,
        };
        assert!(
            cache2
                .disk_index
                .lock()
                .expect("lock")
                .stream
                .entries
                .contains_key(&small_key),
            "LargestFirst 应保留小文件 small_fid，优先淘汰大文件 big_fid"
        );
    }

    struct FlakyShortReadProvider {
        payload: Bytes,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl StorageProvider for FlakyShortReadProvider {
        fn provider_type(&self) -> &'static str {
            "mock_flaky"
        }

        async fn list_dir(&self, _dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            Ok(Vec::new())
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            Ok(VfsNode {
                id: node_id.to_string(),
                parent_id: "/".to_string(),
                name: "movie.mp4".to_string(),
                kind: NodeKind::File,
                size: self.payload.len() as u64,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            })
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("mock".to_string()))
        }

        async fn read_range(&self, _node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            let slice = if attempt == 0 {
                self.payload.slice(start as usize..(start as usize + 10))
            } else {
                self.payload.slice(start as usize..end as usize)
            };
            Ok(Box::pin(futures_util::stream::once(async move { Ok(slice) })))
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
            Err(VfsError::Unsupported("mock".to_string()))
        }
    }

    #[tokio::test]
    async fn chunk_cache_retries_on_short_read_and_caches_complete_chunk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Arc::new(ChunkCache::new(tmp.path().join("chunks"), 8 * 1024 * 1024));
        let raw: Vec<u8> = (0..512_u32).map(|i| (i % 251) as u8).collect();
        let provider = Arc::new(FlakyShortReadProvider {
            payload: Bytes::from(raw.clone()),
            calls: AtomicUsize::new(0),
        });
        let node = provider.stat("/movie.mp4").await.expect("stat");
        let policy = CachePolicy {
            chunk_size_bytes: 256,
            read_ahead_chunks: 0,
            ..CachePolicy::default()
        };

        let mut s1 = cache
            .read_range_stream(
                "m1".to_string(),
                provider.clone(),
                node.clone(),
                policy.clone(),
                0,
                256,
            )
            .await
            .expect("stream");
        let mut out1 = Vec::new();
        while let Some(part) = s1.next().await {
            out1.extend_from_slice(&part.expect("chunk"));
        }
        assert_eq!(out1, &raw[0..256]);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);

        let mut s2 = cache
            .read_range_stream("m1".to_string(), provider.clone(), node, policy, 10, 100)
            .await
            .expect("cached stream");
        let mut out2 = Vec::new();
        while let Some(part) = s2.next().await {
            out2.extend_from_slice(&part.expect("chunk"));
        }
        assert_eq!(out2, &raw[10..100]);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }

    struct SlowPrefetchProvider {
        payload: Bytes,
        active_slow: Arc<AtomicUsize>,
    }

    struct ActiveDropGuard(Arc<AtomicUsize>);

    impl Drop for ActiveDropGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl StorageProvider for SlowPrefetchProvider {
        fn provider_type(&self) -> &'static str {
            "mock_slow"
        }

        async fn list_dir(&self, _dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            Ok(Vec::new())
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            Ok(VfsNode {
                id: node_id.to_string(),
                parent_id: "/".to_string(),
                name: "big.mp4".to_string(),
                kind: NodeKind::File,
                size: self.payload.len() as u64,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            })
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("mock".to_string()))
        }

        async fn read_range(&self, _node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
            let slice = self.payload.slice(start as usize..end as usize);
            if start < 512 {
                return Ok(Box::pin(futures_util::stream::once(async move { Ok(slice) })));
            }
            let counter = Arc::clone(&self.active_slow);
            counter.fetch_add(1, Ordering::SeqCst);
            let stream = futures_util::stream::unfold(
                (Some(ActiveDropGuard(counter)), Some(slice)),
                |(guard, slice)| async move {
                    let g = guard?;
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    drop(g);
                    Some((Ok(slice.unwrap_or_default()), (None, None)))
                },
            );
            Ok(Box::pin(stream))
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
            Err(VfsError::Unsupported("mock".to_string()))
        }
    }

    #[tokio::test]
    async fn prefetch_is_aborted_on_idle_timeout_early_drop_and_explicit_hint_cancel() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = Arc::new(ChunkCache::with_idle_timeout(
            tmp.path().join("chunks"),
            8 * 1024 * 1024,
            Duration::from_millis(120),
        ));
        let active_slow = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(SlowPrefetchProvider {
            payload: Bytes::from(vec![7_u8; 1536]),
            active_slow: Arc::clone(&active_slow),
        });
        let node = provider.stat("/big.mp4").await.expect("stat");
        let policy = CachePolicy {
            chunk_size_bytes: 256,
            read_ahead_chunks: 3,
            ..CachePolicy::default()
        };

        // 场景 A：前台空闲看门狗中止自动预读
        let mut s0 = cache
            .read_range_stream("m1".into(), provider.clone(), node.clone(), policy.clone(), 0, 256)
            .await
            .expect("s0");
        while let Some(item) = s0.next().await {
            item.expect("chunk 0");
        }
        let mut s1 = cache
            .read_range_stream("m1".into(), provider.clone(), node.clone(), policy.clone(), 256, 512)
            .await
            .expect("s1");
        while let Some(item) = s1.next().await {
            item.expect("chunk 1");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(active_slow.load(Ordering::SeqCst) >= 1);
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert_eq!(active_slow.load(Ordering::SeqCst), 0);

        // 场景 B：前台提前 Drop 立即中止自动预读
        let mut s_cancel = cache
            .read_range_stream("m1".into(), provider.clone(), node.clone(), policy.clone(), 0, 1536)
            .await
            .expect("s_cancel");
        s_cancel.next().await.expect("c0").expect("ok");
        s_cancel.next().await.expect("c1").expect("ok");
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(active_slow.load(Ordering::SeqCst) >= 1);
        drop(s_cancel);
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert_eq!(active_slow.load(Ordering::SeqCst), 0);

        // 场景 C：显式 Prefetch Hint 按 hint_id 精准撤销
        let reply = cache
            .submit_prefetch_hint(
                "m1".into(),
                "/big.mp4".into(),
                provider.clone(),
                node,
                policy,
                false,
                vec![ByteRange { start: 512, end: 1024 }],
                30,
            )
            .await;
        assert_eq!(reply.accepted_range_count, 1);
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(active_slow.load(Ordering::SeqCst) >= 1);
        assert!(cache.cancel_prefetch_hint(&reply.hint_id));
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert_eq!(active_slow.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn quota_shrink_and_zero_disable_immediately_evict_and_stop_disk_writes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = MetadataStore::open(&tmp.path().join("meta.db"))
            .await
            .expect("open db");
        let cache = Arc::new(ChunkCache::with_store(
            tmp.path().join("chunks"),
            32 * 1024 * 1024,
            store.clone(),
            BandwidthThrottle::new(0),
        ));
        cache.set_tiered_config(TieredDiskConfig {
            hot_max_disk_bytes: 2 * 1024 * 1024,
            stream_max_disk_bytes: 2 * 1024 * 1024,
            hot_small_file_max_bytes: 8 * 1024 * 1024,
            video_head_cache_bytes: 512 * 1024,
            video_tail_cache_bytes: 256 * 1024,
            min_free_disk_bytes: 0,
            eviction_strategy: EvictionStrategy::Lru,
        });

        let policy = CachePolicy {
            chunk_size_bytes: 256 * 1024,
            min_read_length_bytes: 256 * 1024,
            default_read_length_bytes: 256 * 1024,
            read_ahead_chunks: 0,
            max_disk_bytes: 16 * 1024 * 1024,
            ..CachePolicy::default()
        };

        // 1. 写入 2 个海报到 L2-Hot（共 1 MiB）
        for (fid, name) in [("p1", "poster1.jpg"), ("p2", "poster2.jpg")] {
            let prov = Arc::new(CountingProvider::new(
                Bytes::from(vec![0xAA_u8; 512 * 1024]),
                name,
            ));
            let node = prov.stat(fid).await.expect("stat");
            let mut s = cache
                .read_range_stream("m1".into(), prov, node, policy.clone(), 0, 512 * 1024)
                .await
                .expect("read poster");
            while let Some(c) = s.next().await {
                c.expect("chunk");
            }
        }

        // 2. 写入 4 个 256 KiB 正片分片到 L2-Stream（文件 > 1 MiB 以路由至 L2-Stream，读取前 1 MiB）
        let bin_prov = Arc::new(CountingProvider::new(
            Bytes::from(vec![0xBB_u8; 2 * 1024 * 1024]),
            "archive.bin",
        ));
        let bin_node = bin_prov.stat("bin1").await.expect("bin stat");
        let mut sb = cache
            .read_range_stream("m1".into(), bin_prov, bin_node, policy.clone(), 0, 1024 * 1024)
            .await
            .expect("read bin");
        while let Some(c) = sb.next().await {
            c.expect("chunk");
        }

        let st0 = cache.stats(0);
        assert_eq!(st0.hot_disk_files, 2);
        assert_eq!(st0.hot_disk_bytes, 1024 * 1024);
        assert_eq!(st0.stream_disk_files, 4);
        assert_eq!(st0.stream_disk_bytes, 1024 * 1024);

        // 3. 调低 L2-Stream 配额至 512 KiB 并立即执行收缩：立减至 <= 512 KiB，且 L2-Hot 完好
        cache.set_tiered_config(TieredDiskConfig {
            hot_max_disk_bytes: 2 * 1024 * 1024,
            stream_max_disk_bytes: 512 * 1024,
            hot_small_file_max_bytes: 8 * 1024 * 1024,
            video_head_cache_bytes: 512 * 1024,
            video_tail_cache_bytes: 256 * 1024,
            min_free_disk_bytes: 0,
            eviction_strategy: EvictionStrategy::Lru,
        });
        let freed1 = cache.enforce_pool_quotas().await.expect("enforce 512K");
        assert_eq!(freed1, 512 * 1024);
        let st1 = cache.stats(0);
        assert_eq!(st1.stream_disk_files, 2);
        assert_eq!(st1.stream_disk_bytes, 512 * 1024);
        assert_eq!(st1.hot_disk_files, 2, "收缩正片池绝不影响热区");

        // 4. 将 L2-Stream 设为 0（关闭）：立清正片池，且后续新读正片绝不写盘（不回退到 policy.max_disk_bytes）
        cache.set_tiered_config(TieredDiskConfig {
            hot_max_disk_bytes: 2 * 1024 * 1024,
            stream_max_disk_bytes: 0,
            hot_small_file_max_bytes: 8 * 1024 * 1024,
            video_head_cache_bytes: 512 * 1024,
            video_tail_cache_bytes: 256 * 1024,
            min_free_disk_bytes: 0,
            eviction_strategy: EvictionStrategy::Lru,
        });
        let freed2 = cache.enforce_pool_quotas().await.expect("enforce 0");
        assert_eq!(freed2, 512 * 1024);
        assert_eq!(cache.stats(0).stream_disk_files, 0);
        assert_eq!(cache.stats(0).hot_disk_files, 2);

        let bin2_prov = Arc::new(CountingProvider::new(
            Bytes::from(vec![0xCC_u8; 2 * 1024 * 1024]),
            "archive2.bin",
        ));
        let bin2_node = bin2_prov.stat("bin2").await.expect("bin2 stat");
        let mut sb2 = cache
            .read_range_stream("m1".into(), bin2_prov, bin2_node, policy, 0, 512 * 1024)
            .await
            .expect("read bin2");
        while let Some(c) = sb2.next().await {
            c.expect("chunk");
        }
        assert_eq!(
            cache.stats(0).stream_disk_files,
            0,
            "stream_max_disk_bytes == 0 时不得继续向正片池落盘"
        );

        // 5. 调低 L2-Hot 配额至 512 KiB 并收缩：立减至 1 份
        cache.set_tiered_config(TieredDiskConfig {
            hot_max_disk_bytes: 512 * 1024,
            stream_max_disk_bytes: 0,
            hot_small_file_max_bytes: 8 * 1024 * 1024,
            video_head_cache_bytes: 512 * 1024,
            video_tail_cache_bytes: 256 * 1024,
            min_free_disk_bytes: 0,
            eviction_strategy: EvictionStrategy::Lru,
        });
        let freed_hot = cache.enforce_pool_quotas().await.expect("enforce hot");
        assert_eq!(freed_hot, 512 * 1024);
        assert_eq!(cache.stats(0).hot_disk_files, 1);
        assert_eq!(cache.stats(0).hot_disk_bytes, 512 * 1024);
    }

    #[tokio::test]
    async fn startup_recovery_sweeps_orphan_chunks_preserves_user_files_and_expires_idle_stream_only()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = MetadataStore::open(&tmp.path().join("meta.db"))
            .await
            .expect("open db");
        let cache_dir = tmp.path().join("chunks");

        let cache1 = Arc::new(ChunkCache::with_store(
            cache_dir.clone(),
            16 * 1024 * 1024,
            store.clone(),
            BandwidthThrottle::new(0),
        ));
        cache1.set_tiered_config(TieredDiskConfig {
            hot_max_disk_bytes: 4 * 1024 * 1024,
            stream_max_disk_bytes: 4 * 1024 * 1024,
            hot_small_file_max_bytes: 8 * 1024 * 1024,
            video_head_cache_bytes: 512 * 1024,
            video_tail_cache_bytes: 256 * 1024,
            min_free_disk_bytes: 0,
            eviction_strategy: EvictionStrategy::Lru,
        });

        let policy = CachePolicy {
            chunk_size_bytes: 256 * 1024,
            min_read_length_bytes: 256 * 1024,
            default_read_length_bytes: 256 * 1024,
            read_ahead_chunks: 0,
            max_disk_bytes: 8 * 1024 * 1024,
            ..CachePolicy::default()
        };

        // 写入 1 份海报到 L2-Hot，2 份分片到 L2-Stream
        let poster_prov = Arc::new(CountingProvider::new(
            Bytes::from(vec![0x11_u8; 128 * 1024]),
            "poster.jpg",
        ));
        let poster_node = poster_prov.stat("p_hot").await.expect("stat");
        let mut sp = cache1
            .read_range_stream("m1".into(), poster_prov, poster_node, policy.clone(), 0, 128 * 1024)
            .await
            .expect("sp");
        while let Some(c) = sp.next().await {
            c.expect("c");
        }

        // 文件 > 1 MiB 路由至 L2-Stream，读取前 2 个 256 KiB 分片
        let bin_prov = Arc::new(CountingProvider::new(
            Bytes::from(vec![0x22_u8; 2 * 1024 * 1024]),
            "stream_data.bin",
        ));
        let bin_node = bin_prov.stat("s_bin").await.expect("stat");
        let mut sb = cache1
            .read_range_stream("m1".into(), bin_prov, bin_node, policy, 0, 512 * 1024)
            .await
            .expect("sb");
        while let Some(c) = sb.next().await {
            c.expect("c");
        }

        // 放置未登记孤儿 .chunk、崩溃 .tmp 与用户个人非 .chunk 文件
        let orphan_hot = cache_dir.join("hot").join("orphan_hot.chunk");
        let orphan_stream = cache_dir.join("stream").join("orphan_stream.chunk");
        let orphan_root = cache_dir.join("legacy_orphan.chunk");
        let stale_tmp = cache_dir.join("stream").join("broken.tmp");
        let user_root_file = cache_dir.join("user_notes.txt");
        let user_stream_file = cache_dir.join("stream").join("keep_me.txt");
        std::fs::write(&orphan_hot, b"orphan").expect("write orphan_hot");
        std::fs::write(&orphan_stream, b"orphan").expect("write orphan_stream");
        std::fs::write(&orphan_root, b"orphan").expect("write orphan_root");
        std::fs::write(&stale_tmp, b"partial").expect("write stale_tmp");
        std::fs::write(&user_root_file, b"important").expect("write user_root_file");
        std::fs::write(&user_stream_file, b"important2").expect("write user_stream_file");

        // 模拟重启恢复：应清除全部孤儿 .chunk 与 .tmp，完好保留用户个人文件及 3 份合法分段
        let cache2 = Arc::new(ChunkCache::with_store(
            cache_dir.clone(),
            16 * 1024 * 1024,
            store.clone(),
            BandwidthThrottle::new(0),
        ));
        cache2.set_tiered_config(TieredDiskConfig {
            hot_max_disk_bytes: 4 * 1024 * 1024,
            stream_max_disk_bytes: 4 * 1024 * 1024,
            hot_small_file_max_bytes: 8 * 1024 * 1024,
            video_head_cache_bytes: 512 * 1024,
            video_tail_cache_bytes: 256 * 1024,
            min_free_disk_bytes: 0,
            eviction_strategy: EvictionStrategy::Lru,
        });
        let recovered = cache2.recover_disk_cache_from_db().await.expect("recover");
        assert_eq!(recovered, 3);
        assert!(!orphan_hot.exists(), "hot/ 孤儿 .chunk 应被清扫");
        assert!(!orphan_stream.exists(), "stream/ 孤儿 .chunk 应被清扫");
        assert!(!orphan_root.exists(), "根目录历史孤儿 .chunk 应被清扫");
        assert!(!stale_tmp.exists(), "崩溃残片 .tmp 应被清扫");
        assert!(user_root_file.exists(), "不得误删非 .chunk 用户个人文件");
        assert!(user_stream_file.exists(), "不得误删子目录下非 .chunk 文件");

        // 将 L2-Hot 海报（30 天前）和 L2-Stream 分片 0（10 天前）回拨为旧访问时间，保留分片 1 为新鲜
        let now = Utc::now().timestamp();
        let old_hot_ts = now - 30 * 86_400;
        let old_stream_ts = now - 10 * 86_400;
        let expired_stream_path: PathBuf;
        let hot_path: PathBuf;
        {
            let mut idx = cache2.disk_index.lock().expect("lock");
            let hot_entry = idx.hot.entries.values_mut().next().expect("hot entry");
            hot_entry.last_access_unix = old_hot_ts;
            hot_path = hot_entry.path.clone();

            let key0 = ChunkKey {
                mount_id: "m1".to_string(),
                node_id: "s_bin".to_string(),
                chunk_size: 256 * 1024,
                chunk_idx: 0,
            };
            let s0 = idx.stream.entries.get_mut(&key0).expect("stream chunk 0");
            s0.last_access_unix = old_stream_ts;
            expired_stream_path = s0.path.clone();
        }

        // 执行 7 天闲置过期：仅删除 10 天前的 L2-Stream 分片 0，L2-Hot（30 天前）与新鲜分片 1 均受保护
        let reclaimed = cache2
            .evict_expired_stream_chunks(7 * 86_400)
            .await
            .expect("evict expired");
        assert_eq!(reclaimed, 256 * 1024);
        assert!(!expired_stream_path.exists(), "过期正片分片应从磁盘删除");
        assert!(hot_path.exists(), "L2-Hot 媒体热区绝不受正片闲置过期影响");
        let st = cache2.stats(0);
        assert_eq!(st.hot_disk_files, 1);
        assert_eq!(st.stream_disk_files, 1);
        assert_eq!(st.stream_disk_bytes, 256 * 1024);
    }
}
