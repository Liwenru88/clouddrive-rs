use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 虚拟文件节点类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    File,
    Directory,
}

impl NodeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
        }
    }

    pub fn from_db_str(raw: &str) -> Self {
        match raw {
            "directory" | "dir" => Self::Directory,
            _ => Self::File,
        }
    }
}

/// 统一虚拟文件系统节点模型
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VfsNode {
    /// 网盘原生 ID（如夸克 fid）；路径型驱动（local / webdav）约定使用规范化相对路径
    pub id: String,
    /// 父目录 ID
    pub parent_id: String,
    /// 节点名称
    pub name: String,
    /// 节点类型
    pub kind: NodeKind,
    /// 字节大小（目录为 0）
    pub size: u64,
    /// 最近修改时间
    pub modified_at: Option<DateTime<Utc>>,
    /// 文件摘要（MD5 / SHA1），用于校验与秒传
    pub hash: Option<String>,
    /// 驱动附加元数据
    #[serde(default)]
    pub extra: HashMap<String, String>,
}

/// 驱动解析出的下载目标，决定网关走 302 重定向还是本机分块代理
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadTarget {
    /// 直链地址或本地 file:// URI
    pub url: String,
    /// 访问直链必需的请求头（例如夸克原画所需的 Cookie / User-Agent / Referer）
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// 是否允许 HTTP 302 重定向；强校验请求头或开启加密时必须为 false
    pub allow_302: bool,
    /// 链接过期时间
    pub expires_at: DateTime<Utc>,
}

/// 列目录查询参数（为分页驱动如夸克网盘预留扩展点）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListOptions {
    /// 强制穿透元数据缓存刷新
    #[serde(default)]
    pub force_refresh: bool,
    /// 可选单页条数限制
    pub page_size: Option<u32>,
    /// 可选分页游标
    pub cursor: Option<String>,
}

/// 驱动健康检查与容量信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub ok: bool,
    pub message: String,
    pub total_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
}

/// 路由策略模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RouteMode {
    /// 按驱动返回的 allow_302 自动决定
    #[default]
    Auto,
    /// 强制通过本机分块缓存代理输出
    ProxyOnly,
    /// 允许时优先返回 302 重定向（加密开启时会被自动覆盖为本机代理）
    Prefer302,
}

/// 磁盘缓存扩展名过滤模式（吸收 CloudDrive 精细缓存规则设计）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionFilterMode {
    #[default]
    Disabled,
    Include,
    Exclude,
}

impl ExtensionFilterMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Include => "include",
            Self::Exclude => "exclude",
        }
    }

    pub fn from_db_str(raw: &str) -> Self {
        match raw {
            "include" => Self::Include,
            "exclude" => Self::Exclude,
            _ => Self::Disabled,
        }
    }
}

/// 磁盘缓存物理分层标识（L2-Hot 媒体热区与 L2-Stream 正片滑动池完全隔离）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CacheTier {
    /// 媒体热区持久池（海报/NFO/字幕小资源 + 视频首尾起播索引，永不被正片淘汰）
    Hot,
    /// 正片顺序流滑动池（电影正文大段，按配额与淘汰策略自由滑动回收）
    #[default]
    Stream,
}

impl CacheTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Hot => "hot",
            Self::Stream => "stream",
        }
    }

    pub fn from_db_str(raw: &str) -> Self {
        match raw {
            "hot" => Self::Hot,
            _ => Self::Stream,
        }
    }
}

/// 缓存清理范围（支持仅清正片滑动池、完整保留媒体热区）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CachePurgeScope {
    /// 仅清理 L2-Stream 正片滑动池与非热区内存，完整保留 L2-Hot 媒体热区
    StreamOnly,
    /// 仅重置 L2-Hot 媒体热区
    HotOnly,
    /// 清空全部 L1/L2 缓存并中止所有后台预读与预热任务
    #[default]
    All,
}

/// 缓存清理结果报告
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachePurgeReport {
    pub scope: CachePurgeScope,
    pub reclaimed_bytes: u64,
}

/// 影视库后台预热模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WarmupMode {
    /// 仅递归扫描目录树写入 SQLite 元数据缓存
    MetadataOnly,
    /// 推荐：目录树 + 海报/NFO/字幕小资源 + 视频首尾索引写入 L2-Hot（已缓存自动跳过）
    #[default]
    MediaHot,
    /// 增量补齐：仅扫描并预热新增或发生变更的媒体文件
    Incremental,
}

impl WarmupMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MetadataOnly => "metadata_only",
            Self::MediaHot => "media_hot",
            Self::Incremental => "incremental",
        }
    }

    pub fn from_db_str(raw: &str) -> Self {
        match raw {
            "metadata_only" => Self::MetadataOnly,
            "incremental" => Self::Incremental,
            _ => Self::MediaHot,
        }
    }
}

/// 影视库定时增量预热周期
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WarmupSchedule {
    #[default]
    Manual,
    Every6h,
    Daily,
    Weekly,
}

impl WarmupSchedule {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Every6h => "every_6h",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
        }
    }

    pub fn from_db_str(raw: &str) -> Self {
        match raw {
            "every_6h" => Self::Every6h,
            "daily" => Self::Daily,
            "weekly" => Self::Weekly,
            _ => Self::Manual,
        }
    }

    pub fn interval_secs(&self) -> Option<u64> {
        match self {
            Self::Manual => None,
            Self::Every6h => Some(6 * 3600),
            Self::Daily => Some(24 * 3600),
            Self::Weekly => Some(7 * 24 * 3600),
        }
    }
}

/// 影视库预热任务状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WarmupJobStatus {
    #[default]
    Queued,
    Running,
    /// 检测到前台观影/读取活跃，自动暂停让出全部带宽与并发槽位
    YieldedForPlayback,
    Paused,
    Completed,
    Cancelled,
    Failed,
}

/// 单次预热完成/运行统计摘要
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WarmupSummary {
    pub scanned_dirs: u64,
    pub total_files: u64,
    pub warmed_videos: u64,
    pub warmed_small_files: u64,
    pub skipped_cached: u64,
    pub failed_items: u64,
    pub bytes_fetched: u64,
}

/// 持久化到 SQLite 的影视库预热目录方案
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarmupProfile {
    pub id: String,
    pub mount_id: String,
    pub folder_path: String,
    #[serde(default)]
    pub mode: WarmupMode,
    #[serde(default)]
    pub schedule: WarmupSchedule,
    /// 是否自动将该目录元数据 TTL 设为 0（永不过期，加速 Infuse 扫库）
    #[serde(default = "default_true")]
    pub pin_meta_ttl_zero: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_summary: Option<WarmupSummary>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 创建或更新影视库预热方案请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertWarmupProfileRequest {
    pub mount_id: String,
    pub folder_path: String,
    #[serde(default)]
    pub mode: WarmupMode,
    #[serde(default)]
    pub schedule: WarmupSchedule,
    #[serde(default = "default_true")]
    pub pin_meta_ttl_zero: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// 立即启动影视库预热任务请求（按已有方案 ID 或临时目录参数）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartWarmupRequest {
    pub profile_id: Option<String>,
    pub mount_id: Option<String>,
    pub folder_path: Option<String>,
    pub mode: Option<WarmupMode>,
    pub pin_meta_ttl_zero: Option<bool>,
}

/// 运行中/近期影视库预热任务实时快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarmupJobSnapshot {
    pub id: String,
    pub profile_id: Option<String>,
    pub mount_id: String,
    pub folder_path: String,
    pub mode: WarmupMode,
    pub status: WarmupJobStatus,
    pub current_item: Option<String>,
    pub scanned_dirs: u64,
    pub total_candidates: u64,
    pub processed_candidates: u64,
    pub warmed_videos: u64,
    pub warmed_small_files: u64,
    pub skipped_cached: u64,
    pub failed_items: u64,
    pub bytes_fetched: u64,
    pub speed_bps: u64,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 磁盘缓存淘汰策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EvictionStrategy {
    /// 最近最少使用优先淘汰
    #[default]
    Lru,
    /// 优先淘汰累计缓存体积最大的文件（保护常看小文件/热文档）
    LargestFirst,
    /// 优先淘汰累计缓存体积最小的文件（保护大视频热段）
    SmallestFirst,
}

/// 磁盘与内存分块缓存策略（兼容旧配置，新增字段均带默认值）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachePolicy {
    pub enabled: bool,
    /// 顺序稳定态最大分块大小（默认 4 MiB）
    pub chunk_size_bytes: u64,
    /// 探针/随机读最小读取长度（默认 256 KiB，防止 QuickLook 读 64 KiB 放大成 4 MiB）
    #[serde(default = "default_min_read_length_bytes")]
    pub min_read_length_bytes: u64,
    /// 顺序读初期默认读取长度（默认 1 MiB）
    #[serde(default = "default_read_length_bytes")]
    pub default_read_length_bytes: u64,
    /// 判断是否属于连续顺序读会话的最大偏移间隙（默认 512 KiB）
    #[serde(default = "default_session_gap_bytes")]
    pub session_gap_bytes: u64,
    /// 单云盘并发下载分块的最大协程/线程数（默认 4）
    #[serde(default = "default_max_download_threads")]
    pub max_download_threads: usize,
    /// 顺序读命中后的异步预读块数（默认 3）
    pub read_ahead_chunks: usize,
    /// 单云盘独立内存热块缓存上限（字节，默认 128 MiB）
    pub max_memory_bytes: u64,
    /// 本地磁盘 LRU 缓存上限（字节，默认 4 GiB）
    pub max_disk_bytes: u64,
    /// 最小缓存文件大小（0 表示不限制）
    pub min_file_size_bytes: u64,
    /// 最大缓存文件大小（0 表示不限制）
    pub max_file_size_bytes: u64,
    /// 扩展名过滤模式
    pub extension_filter_mode: ExtensionFilterMode,
    /// 扩展名列表（小写、不含点号，如 ["mp4", "mkv"]）
    #[serde(default)]
    pub extensions: Vec<String>,
}

fn default_min_read_length_bytes() -> u64 {
    256 * 1024
}

fn default_read_length_bytes() -> u64 {
    1024 * 1024
}

fn default_session_gap_bytes() -> u64 {
    512 * 1024
}

fn default_max_download_threads() -> usize {
    4
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            chunk_size_bytes: 4 * 1024 * 1024,
            min_read_length_bytes: default_min_read_length_bytes(),
            default_read_length_bytes: default_read_length_bytes(),
            session_gap_bytes: default_session_gap_bytes(),
            max_download_threads: default_max_download_threads(),
            read_ahead_chunks: 3,
            max_memory_bytes: 128 * 1024 * 1024,
            max_disk_bytes: 4 * 1024 * 1024 * 1024,
            min_file_size_bytes: 0,
            max_file_size_bytes: 0,
            extension_filter_mode: ExtensionFilterMode::Disabled,
            extensions: Vec::new(),
        }
    }
}

/// 驱动层代理配置（支持 HTTP / HTTPS / SOCKS5 URL）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ProxyConfig {
    pub url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

/// 驱动级网络分流配置（支持 API 控制面代理与 CDN 数据面代理分离）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderNetworkConfig {
    #[serde(default)]
    pub api_proxy: Option<ProxyConfig>,
    #[serde(default)]
    pub data_proxy: Option<ProxyConfig>,
    #[serde(default)]
    pub force_ipv4: bool,
    #[serde(default = "default_read_timeout_secs")]
    pub read_timeout_secs: u64,
}

fn default_read_timeout_secs() -> u64 {
    30
}

impl Default for ProviderNetworkConfig {
    fn default() -> Self {
        Self {
            api_proxy: None,
            data_proxy: None,
            force_ipv4: false,
            read_timeout_secs: default_read_timeout_secs(),
        }
    }
}

/// 访达右键快捷菜单上传目标模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FinderUploadMode {
    /// 直接静默投递至默认云盘与目录并弹出系统通知
    #[default]
    Direct,
    /// 拉起主窗口弹窗确认/选择目标云盘与目录
    AskWindow,
}

/// 全局系统性能、限速、上传管线与缓存治理配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemPerformanceSettings {
    /// Stage 1 上传预处理并发数（计算哈希 / 秒传预检，默认 2）
    #[serde(default = "default_max_preprocess_tasks")]
    pub max_preprocess_tasks: usize,
    /// Stage 2 实际网络上传并发数（默认 3）
    #[serde(default = "default_max_process_tasks")]
    pub max_process_tasks: usize,
    /// 全局下载限速（KB/s，0 表示不限速）
    #[serde(default)]
    pub max_download_speed_kbps: u64,
    /// 全局上传限速（KB/s，0 表示不限速）
    #[serde(default)]
    pub max_upload_speed_kbps: u64,
    /// 本地挂载写入后延迟上传防抖时间（毫秒，默认 1200ms）
    #[serde(default = "default_upload_delay_ms")]
    pub upload_delay_ms: u64,
    /// 上传忽略扩展名列表（小写不含点号）
    #[serde(default = "default_upload_ignored_extensions")]
    pub upload_ignored_extensions: Vec<String>,
    /// 挂载盘纯内存直传单文件大小上限（字节，默认 256 MiB，超限拒收并引导改用软件/右键流式上传）
    #[serde(default = "default_mount_upload_max_file_bytes")]
    pub mount_upload_max_file_bytes: u64,
    /// 挂载盘纯内存直传全局内存缓冲池上限（字节，默认 1 GiB）
    #[serde(default = "default_mount_upload_memory_pool_bytes")]
    pub mount_upload_memory_pool_bytes: u64,
    /// 访达右键菜单上传模式（direct=默认目录直传 / ask_window=弹窗选目录）
    #[serde(default)]
    pub finder_upload_mode: FinderUploadMode,
    /// 访达右键直传默认目标云盘 ID（为空则自动选择首个已启用挂载点）
    #[serde(default)]
    pub finder_default_mount_id: Option<String>,
    /// 访达右键直传默认目标虚拟目录（默认 `/`）
    #[serde(default = "default_finder_default_dir")]
    pub finder_default_dir: String,
    /// 自定义本地磁盘缓存根目录（其下自动管理 `hot/` 媒体热区与 `stream/` 正片池；为空则使用默认 `<data_dir>/cache`）
    #[serde(default)]
    pub disk_cache_dir: Option<String>,
    /// L2-Stream 正片滑动池容量上限（字节，默认 6 GiB，0 表示关闭正片磁盘缓存）
    #[serde(default = "default_disk_cache_max_bytes")]
    pub disk_cache_max_bytes: u64,
    /// L2-Stream 正片滑动池闲置自动过期天数（天，默认 7 天，0 表示不按时间过期；绝不影响 L2-Hot 媒体热区）
    #[serde(default = "default_stream_cache_idle_expire_days")]
    pub stream_cache_idle_expire_days: u64,
    /// 已完成/失败的历史传输任务自动保留天数（天，默认 30 天，0 表示永久保留；活跃任务始终受保护）
    #[serde(default = "default_transfer_history_retention_days")]
    pub transfer_history_retention_days: u64,
    /// L2-Hot 媒体热区持久池独立配额（字节，默认 2 GiB，0 表示关闭热区磁盘缓存，永不被正片流淘汰）
    #[serde(default = "default_hot_disk_cache_max_bytes")]
    pub hot_disk_cache_max_bytes: u64,
    /// 自动进入 L2-Hot 媒体热区的海报/NFO/字幕小资源体积上限（字节，默认 8 MiB）
    #[serde(default = "default_hot_small_file_max_bytes")]
    pub hot_small_file_max_bytes: u64,
    /// 视频头部索引持久保护长度（字节，默认 4 MiB）
    #[serde(default = "default_video_head_cache_bytes")]
    pub video_head_cache_bytes: u64,
    /// 视频尾部索引持久保护长度（字节，默认 2 MiB，覆盖 MP4 moov / MKV Cues）
    #[serde(default = "default_video_tail_cache_bytes")]
    pub video_tail_cache_bytes: u64,
    /// 宿主机缓存所在分区的最低可用磁盘安全红线（字节，默认 5 GiB，低于此值自动降级纯内存）
    #[serde(default = "default_min_free_disk_bytes")]
    pub min_free_disk_bytes: u64,
    /// 影视库后台预热并发协程数（1~3，默认 2）
    #[serde(default = "default_warmup_concurrency")]
    pub warmup_concurrency: usize,
    /// 影视库后台预热独立带宽限速（KB/s，默认 20480 即 20 MB/s，0 表示不限速）
    #[serde(default = "default_warmup_speed_limit_kbps")]
    pub warmup_speed_limit_kbps: u64,
    /// 是否开启局域网只读 NFSv3 共享网关（默认关闭，开启后供局域网设备免装驱动直连）
    #[serde(default)]
    pub lan_nfs_enabled: bool,
    /// 局域网只读 NFSv3 监听端口（默认 2049 标准端口，可选 12049 / 20490）
    #[serde(default = "default_lan_nfs_port")]
    pub lan_nfs_port: u16,
    /// 局域网只读 NFSv3 共享目标云盘 ID（为空则共享全部已启用云盘）
    #[serde(default)]
    pub lan_nfs_mount_id: Option<String>,
    /// 磁盘缓存淘汰策略
    #[serde(default)]
    pub disk_cache_eviction_strategy: EvictionStrategy,
    /// 元数据表 `vfs_nodes` 最大条目上限（默认 200,000）
    #[serde(default = "default_max_meta_entries")]
    pub max_meta_entries: u64,
    /// 云源连续故障后的熔断宽限冷却时间（秒，默认 15s）
    #[serde(default = "default_source_grace_secs")]
    pub source_unavailable_grace_secs: u64,
    /// 跨云复制时是否在哈希阶段落盘复用临时文件（默认 true，省 50% 下载流量）
    #[serde(default = "default_true_perf")]
    pub use_temp_file_for_cross_cloud_copy: bool,
    /// 批量任务队列高水位暂停阈值（默认 2000）
    #[serde(default = "default_queue_high_water")]
    pub queue_high_water: usize,
    /// 批量任务队列低水位恢复阈值（默认 500）
    #[serde(default = "default_queue_low_water")]
    pub queue_low_water: usize,
    /// 微内核模式：关闭桌面程序窗口后彻底销毁 WebView 渲染进程，仅保留纯 Rust 后台服务（默认 true）
    #[serde(default = "default_true_perf")]
    pub microkernel_mode: bool,
    /// 启动时静默驻留后台不弹出主窗口（首次尚未配置任何云盘时仍自动弹窗引导，默认 true）
    #[serde(default = "default_true_perf")]
    pub start_in_background: bool,
    /// 是否在系统顶部菜单栏显示状态图标（关闭后进入彻底隐身纯后台单进程模式，默认 true）
    #[serde(default = "default_true_perf")]
    pub show_tray_icon: bool,
    /// 菜单栏图标显示时，是否在图标旁显示实时传输速率总开关（默认 true）
    #[serde(default = "default_true_perf")]
    pub show_tray_transfer_speed: bool,
    /// 菜单栏图标旁是否显示上行速率 `↑`（默认 true）
    #[serde(default = "default_true_perf")]
    pub show_tray_upload_speed: bool,
    /// 菜单栏图标旁是否显示下行速率 `↓`（默认 true）
    #[serde(default = "default_true_perf")]
    pub show_tray_download_speed: bool,
    /// 开机以 `--background` 静默微内核模式自动启动（macOS 由 LaunchAgent 托管，默认 false）
    #[serde(default)]
    pub launch_at_login: bool,
}

fn default_max_preprocess_tasks() -> usize {
    2
}
fn default_max_process_tasks() -> usize {
    3
}
fn default_upload_delay_ms() -> u64 {
    1200
}
fn default_upload_ignored_extensions() -> Vec<String> {
    vec![
        "tmp".to_string(),
        "part".to_string(),
        "crdownload".to_string(),
    ]
}
fn default_mount_upload_max_file_bytes() -> u64 {
    256 * 1024 * 1024
}
fn default_mount_upload_memory_pool_bytes() -> u64 {
    1024 * 1024 * 1024
}
fn default_finder_default_dir() -> String {
    "/".to_string()
}
fn default_disk_cache_max_bytes() -> u64 {
    6 * 1024 * 1024 * 1024
}
fn default_stream_cache_idle_expire_days() -> u64 {
    7
}
fn default_transfer_history_retention_days() -> u64 {
    30
}
fn default_hot_disk_cache_max_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}
fn default_hot_small_file_max_bytes() -> u64 {
    8 * 1024 * 1024
}
fn default_video_head_cache_bytes() -> u64 {
    4 * 1024 * 1024
}
fn default_video_tail_cache_bytes() -> u64 {
    2 * 1024 * 1024
}
fn default_min_free_disk_bytes() -> u64 {
    5 * 1024 * 1024 * 1024
}
fn default_warmup_concurrency() -> usize {
    2
}
fn default_warmup_speed_limit_kbps() -> u64 {
    20 * 1024
}
fn default_lan_nfs_port() -> u16 {
    2049
}
fn default_max_meta_entries() -> u64 {
    200_000
}
fn default_source_grace_secs() -> u64 {
    15
}
fn default_true_perf() -> bool {
    true
}
fn default_queue_high_water() -> usize {
    2000
}
fn default_queue_low_water() -> usize {
    500
}

impl Default for SystemPerformanceSettings {
    fn default() -> Self {
        Self {
            max_preprocess_tasks: default_max_preprocess_tasks(),
            max_process_tasks: default_max_process_tasks(),
            max_download_speed_kbps: 0,
            max_upload_speed_kbps: 0,
            upload_delay_ms: default_upload_delay_ms(),
            upload_ignored_extensions: default_upload_ignored_extensions(),
            mount_upload_max_file_bytes: default_mount_upload_max_file_bytes(),
            mount_upload_memory_pool_bytes: default_mount_upload_memory_pool_bytes(),
            finder_upload_mode: FinderUploadMode::Direct,
            finder_default_mount_id: None,
            finder_default_dir: default_finder_default_dir(),
            disk_cache_dir: None,
            disk_cache_max_bytes: default_disk_cache_max_bytes(),
            stream_cache_idle_expire_days: default_stream_cache_idle_expire_days(),
            transfer_history_retention_days: default_transfer_history_retention_days(),
            hot_disk_cache_max_bytes: default_hot_disk_cache_max_bytes(),
            hot_small_file_max_bytes: default_hot_small_file_max_bytes(),
            video_head_cache_bytes: default_video_head_cache_bytes(),
            video_tail_cache_bytes: default_video_tail_cache_bytes(),
            min_free_disk_bytes: default_min_free_disk_bytes(),
            warmup_concurrency: default_warmup_concurrency(),
            warmup_speed_limit_kbps: default_warmup_speed_limit_kbps(),
            lan_nfs_enabled: false,
            lan_nfs_port: default_lan_nfs_port(),
            lan_nfs_mount_id: None,
            disk_cache_eviction_strategy: EvictionStrategy::Lru,
            max_meta_entries: default_max_meta_entries(),
            source_unavailable_grace_secs: default_source_grace_secs(),
            use_temp_file_for_cross_cloud_copy: true,
            queue_high_water: default_queue_high_water(),
            queue_low_water: default_queue_low_water(),
            microkernel_mode: true,
            start_in_background: true,
            show_tray_icon: true,
            show_tray_transfer_speed: true,
            show_tray_upload_speed: true,
            show_tray_download_speed: true,
            launch_at_login: false,
        }
    }
}

/// 按目录树继承的磁盘缓存精细规则
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderCacheRule {
    pub mount_id: String,
    pub folder_path: String,
    pub enabled: bool,
    #[serde(default)]
    pub min_file_size_bytes: u64,
    #[serde(default)]
    pub max_file_size_bytes: u64,
    #[serde(default)]
    pub extension_filter_mode: ExtensionFilterMode,
    #[serde(default)]
    pub extensions: Vec<String>,
    pub updated_at: DateTime<Utc>,
}

impl FolderCacheRule {
    /// 判断某文件是否符合当前目录级缓存规则
    pub fn should_cache_file(&self, file_name: &str, file_size: u64) -> bool {
        if !self.enabled {
            return false;
        }
        if self.min_file_size_bytes > 0 && file_size < self.min_file_size_bytes {
            return false;
        }
        if self.max_file_size_bytes > 0 && file_size > self.max_file_size_bytes {
            return false;
        }
        match self.extension_filter_mode {
            ExtensionFilterMode::Disabled => true,
            ExtensionFilterMode::Include | ExtensionFilterMode::Exclude => {
                let ext = file_name
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_lowercase())
                    .unwrap_or_default();
                let matched = self
                    .extensions
                    .iter()
                    .any(|item| item.eq_ignore_ascii_case(&ext));
                match self.extension_filter_mode {
                    ExtensionFilterMode::Include => matched,
                    ExtensionFilterMode::Exclude => !matched,
                    ExtensionFilterMode::Disabled => true,
                }
            }
        }
    }
}

/// 目录级缓存规则查询结果（标明来自本目录配置还是从祖先目录继承）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectiveFolderCacheRule {
    pub rule: FolderCacheRule,
    pub inherited_from: Option<String>,
}

/// 按目录独立配置的元数据 TTL 规则（`dir_cache_ttl_secs == 0` 表示永不按时间过期）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderTtlRule {
    pub mount_id: String,
    pub folder_path: String,
    pub dir_cache_ttl_secs: u64,
    pub updated_at: DateTime<Utc>,
}

/// SQLite 持久化的磁盘缓存分段元数据记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskCacheSegmentRecord {
    pub cache_key: String,
    pub mount_id: String,
    pub node_id: String,
    pub virtual_path: String,
    pub chunk_size: u64,
    pub chunk_idx: u64,
    pub file_path: String,
    pub byte_size: u64,
    pub last_access_unix: i64,
    pub created_at_unix: i64,
    #[serde(default)]
    pub tier: CacheTier,
    #[serde(default)]
    pub file_mtime_unix: i64,
}

/// 显式范围预读字节区间 `[start, end)`
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

/// 显式范围预读请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrefetchHintRequest {
    pub mount_id: String,
    pub path: String,
    pub ranges: Vec<ByteRange>,
    #[serde(default = "default_prefetch_hint_ttl")]
    pub ttl_secs: u64,
}

fn default_prefetch_hint_ttl() -> u64 {
    30
}

/// 显式范围预读提交结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrefetchHintReply {
    pub hint_id: String,
    pub accepted_range_count: usize,
    pub rejected_range_count: usize,
}

/// 当前活跃的显式预读提示快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivePrefetchHint {
    pub hint_id: String,
    pub mount_id: String,
    pub path: String,
    pub range_count: usize,
    pub expires_at: DateTime<Utc>,
}

/// 传输任务来源类型（决定上传调度优先级）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransferOperatorType {
    /// 前台本地挂载写入（最高优先级）
    MountWrite,
    /// 跨云/主动复制任务
    Copy,
    /// 用户手动上传
    #[default]
    ManualUpload,
    /// 高速并行下载到本地
    Download,
    /// 后台定时备份（最低优先级）
    Backup,
}

impl TransferOperatorType {
    /// 数值越小优先级越高
    pub fn default_priority(&self) -> u8 {
        match self {
            Self::MountWrite => 0,
            Self::Copy => 1,
            Self::ManualUpload => 2,
            Self::Download => 2,
            Self::Backup => 3,
        }
    }
}

impl CachePolicy {
    /// 判断指定文件是否允许进入分块缓存
    pub fn should_cache_file(&self, file_name: &str, file_size: u64) -> bool {
        if !self.enabled {
            return false;
        }
        if self.min_file_size_bytes > 0 && file_size < self.min_file_size_bytes {
            return false;
        }
        if self.max_file_size_bytes > 0 && file_size > self.max_file_size_bytes {
            return false;
        }
        match self.extension_filter_mode {
            ExtensionFilterMode::Disabled => true,
            ExtensionFilterMode::Include | ExtensionFilterMode::Exclude => {
                let ext = file_name
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_lowercase())
                    .unwrap_or_default();
                let matched = self
                    .extensions
                    .iter()
                    .any(|item| item.eq_ignore_ascii_case(&ext));
                match self.extension_filter_mode {
                    ExtensionFilterMode::Include => matched,
                    ExtensionFilterMode::Exclude => !matched,
                    ExtensionFilterMode::Disabled => true,
                }
            }
        }
    }
}

/// 限流中间件配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitConfig {
    pub enabled: bool,
    /// 每秒最大请求数
    pub max_qps: u32,
    /// 最大并发读流数
    pub max_concurrent_reads: usize,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_qps: 20,
            max_concurrent_reads: 16,
        }
    }
}

/// 流式透明加密配置（Phase 3 启用完整加解密）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CryptoConfig {
    pub enabled: bool,
    pub encrypt_filenames: bool,
    pub algorithm: String,
}

impl Default for CryptoConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            encrypt_filenames: false,
            algorithm: "chacha20".to_string(),
        }
    }
}

/// 事件钩子配置
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EventHookConfig {
    pub enabled: bool,
    pub webhook_url: Option<String>,
    #[serde(default)]
    pub events: Vec<String>,
}

/// 挂载点可插拔中间件组合配置
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MiddlewareConfig {
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    #[serde(default)]
    pub route_mode: RouteMode,
    #[serde(default)]
    pub crypto: CryptoConfig,
    #[serde(default)]
    pub hooks: EventHookConfig,
}

/// 挂载点完整配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountConfig {
    pub id: String,
    pub name: String,
    /// 虚拟挂载根路径（如 `/local-demo` 或 `/quark`）
    pub mount_path: String,
    /// 驱动标识（`local` / `quark` / `webdav`）
    pub provider_type: String,
    /// 驱动专属配置 JSON
    pub config_json: serde_json::Value,
    #[serde(default)]
    pub middlewares: MiddlewareConfig,
    #[serde(default)]
    pub cache_policy: CachePolicy,
    /// 目录元数据缓存 TTL（秒）
    #[serde(default = "default_meta_ttl_secs")]
    pub meta_ttl_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn default_meta_ttl_secs() -> u64 {
    300
}

fn default_true() -> bool {
    true
}

/// 新建挂载点请求参数
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMountRequest {
    pub name: String,
    pub mount_path: String,
    pub provider_type: String,
    pub config_json: serde_json::Value,
    #[serde(default)]
    pub middlewares: MiddlewareConfig,
    #[serde(default)]
    pub cache_policy: CachePolicy,
    #[serde(default = "default_meta_ttl_secs")]
    pub meta_ttl_secs: u64,
}

/// 更新挂载点请求参数
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateMountRequest {
    pub name: Option<String>,
    pub config_json: Option<serde_json::Value>,
    pub middlewares: Option<MiddlewareConfig>,
    pub cache_policy: Option<CachePolicy>,
    pub meta_ttl_secs: Option<u64>,
    pub enabled: Option<bool>,
}

/// 持久化到本地 SQLite 的操作系统挂载点配置记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OsMountRecord {
    pub id: String,
    pub source_mount_id: Option<String>,
    pub backend: String,
    pub local_dir: String,
    pub volume_name: String,
    pub read_only: bool,
    pub auto_mount: bool,
    pub ignore_macos_junk: bool,
    /// 允许其他系统用户与局域网 SMB 共享访问（macFUSE SessionACL::All）
    #[serde(default)]
    pub allow_other: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl MountConfig {
    /// 返回脱敏后的挂载配置副本（隐藏 Cookie / 密码 / 代理密码明文，防止前端接口或日志泄露）
    pub fn sanitized(&self) -> Self {
        let mut cloned = self.clone();
        if let Some(obj) = cloned.config_json.as_object_mut() {
            for secret_key in ["cookie", "password", "secret_key", "access_token"] {
                if let Some(val) = obj.get(secret_key).and_then(|v| v.as_str()) {
                    if !val.is_empty() {
                        let masked = mask_secret(val);
                        obj.insert(secret_key.to_string(), serde_json::Value::String(masked));
                    }
                }
            }
            for proxy_key in ["api_proxy", "data_proxy"] {
                if let Some(proxy_obj) = obj.get_mut(proxy_key).and_then(|v| v.as_object_mut()) {
                    if let Some(pw) = proxy_obj.get("password").and_then(|v| v.as_str()) {
                        if !pw.is_empty() {
                            proxy_obj.insert(
                                "password".to_string(),
                                serde_json::Value::String(mask_secret(pw)),
                            );
                        }
                    }
                }
            }
        }
        cloned
    }
}

/// 判断传入的密钥字符串是否为脱敏占位值（更新配置时若未修改密钥则保留原值）
pub fn is_masked_secret(val: &str) -> bool {
    val.contains("***")
}

fn mask_secret(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 12 {
        "***".to_string()
    } else {
        let prefix: String = chars[..8].iter().collect();
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        format!("{prefix}***{suffix}")
    }
}

/// 脱敏后的凭据摘要（接口永远不返回明文 Cookie/密钥）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialSummary {
    pub id: String,
    pub provider_type: String,
    pub account_label: String,
    pub status: String,
    pub updated_at: DateTime<Utc>,
}

/// 传输任务状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Pending,
    Running,
    Paused,
    Completed,
    Failed,
}

impl TransferStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn from_db_str(raw: &str) -> Self {
        match raw {
            "running" => Self::Running,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => Self::Pending,
        }
    }
}

/// 传输任务精细阶段（供实时进度 UI 展示）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransferStage {
    #[default]
    Queued,
    Hashing,
    RapidCheck,
    Uploading,
    Completing,
    Downloading,
    Spooling,
    Completed,
    Failed,
    Cancelled,
}

/// 传输数据来源介质（标注是否零落盘）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransferSourceMode {
    /// 挂载盘 / Web 纯内存零拷贝直传（0 落盘）
    Memory,
    /// 本地原文件流式直传（0 临时文件落盘）
    #[default]
    LocalStream,
    /// 跨云复制中转 Spool
    DiskSpool,
}

/// 批量/递归本地路径上传入队结果摘要
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BatchUploadSummary {
    pub accepted_files: usize,
    pub created_dirs: usize,
    pub skipped_items: usize,
    pub task_ids: Vec<String>,
}

/// 访达右键菜单（macOS Quick Action）安装状态
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinderQuickActionStatus {
    pub supported: bool,
    pub installed: bool,
    pub service_name: String,
    pub workflow_path: String,
    pub upload_mode: FinderUploadMode,
    pub default_mount_id: Option<String>,
    pub default_dir: String,
}

/// 异步上传/复制/并行下载传输任务记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferTask {
    pub id: String,
    pub task_type: String,
    pub mount_id: String,
    pub src_path: String,
    pub dst_path: String,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub status: TransferStatus,
    pub error: Option<String>,
    #[serde(default)]
    pub operator_type: TransferOperatorType,
    #[serde(default)]
    pub priority: u8,
    #[serde(default)]
    pub stage: TransferStage,
    #[serde(default)]
    pub source_mode: TransferSourceMode,
    #[serde(default)]
    pub speed_bps: u64,
    #[serde(default)]
    pub eta_secs: Option<u64>,
    #[serde(default)]
    pub part_index: Option<u32>,
    #[serde(default)]
    pub part_total: Option<u32>,
    #[serde(default)]
    pub rapid_uploaded: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 缓存运行统计快照
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CacheStats {
    pub meta_entries: u64,
    pub chunk_memory_entries: u64,
    pub chunk_memory_bytes: u64,
    #[serde(default)]
    pub probe_memory_entries: u64,
    #[serde(default)]
    pub active_prefetch_tasks: u64,
    pub chunk_disk_files: u64,
    pub chunk_disk_bytes: u64,
    /// L2-Hot 媒体热区文件块数
    #[serde(default)]
    pub hot_disk_files: u64,
    /// L2-Hot 媒体热区已用字节数
    #[serde(default)]
    pub hot_disk_bytes: u64,
    /// L2-Hot 当前已保护首尾的视频数量
    #[serde(default)]
    pub hot_protected_videos: u64,
    /// L2-Hot 当前已缓存的海报/字幕/NFO 小文件数量
    #[serde(default)]
    pub hot_small_files: u64,
    /// L2-Stream 正片滑动池文件块数
    #[serde(default)]
    pub stream_disk_files: u64,
    /// L2-Stream 正片滑动池已用字节数
    #[serde(default)]
    pub stream_disk_bytes: u64,
    /// 命中 L2-Hot（或其内存回填）的次数
    #[serde(default)]
    pub hot_hits: u64,
    /// 命中 L2-Stream 的次数
    #[serde(default)]
    pub stream_hits: u64,
    /// 宿主机缓存分区当前可用磁盘空间（字节）
    #[serde(default)]
    pub host_free_disk_bytes: Option<u64>,
    /// 是否因宿主机可用空间跌破安全红线而降级为纯内存模式
    #[serde(default)]
    pub disk_low_space_degraded: bool,
    /// 当前实际生效的本地磁盘缓存根目录绝对路径
    #[serde(default)]
    pub active_cache_dir: String,
    /// 默认本地磁盘缓存根目录绝对路径（`<data_dir>/cache`）
    #[serde(default)]
    pub default_cache_dir: String,
    #[serde(default)]
    pub disk_evicted_segments: u64,
    #[serde(default)]
    pub disk_scan_completed: bool,
    #[serde(default)]
    pub eviction_strategy: EvictionStrategy,
    pub chunk_hits: u64,
    pub chunk_misses: u64,
    pub hit_rate: f64,
    pub bytes_served: u64,
}

/// 系统整体运行状态快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStatus {
    pub version: String,
    pub uptime_secs: u64,
    pub active_mounts: usize,
    pub total_mounts: usize,
    pub http_endpoint: String,
    pub webdav_endpoint: String,
    pub grpc_endpoint: String,
    /// 全局实时上行速率（B/s，覆盖挂载盘写入、软件直传、跨云复制与访达右键上传）
    #[serde(default)]
    pub upload_speed_bps: u64,
    /// 全局实时下行速率（B/s，覆盖 WebDAV/HTTP/macFUSE/NFSv3 流式播放、影视预热与并行下载）
    #[serde(default)]
    pub download_speed_bps: u64,
    /// 进程启动以来累计上行字节总数
    #[serde(default)]
    pub upload_total_bytes: u64,
    /// 进程启动以来累计下行字节总数
    #[serde(default)]
    pub download_total_bytes: u64,
    pub cache: CacheStats,
}

/// 内部事件总线消息（推送至 Tauri 前端或 WebSocket）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VfsEvent {
    MountChanged {
        mount_id: String,
        action: String,
    },
    FileMutated {
        mount_id: String,
        node_id: String,
        action: String,
    },
    TransferUpdated {
        task: TransferTask,
    },
    CachePurged {
        reclaimed_bytes: u64,
        #[serde(default)]
        scope: CachePurgeScope,
    },
    /// 影视库后台预热任务实时进度更新
    WarmupUpdated {
        job: WarmupJobSnapshot,
    },
    /// 宿主机可用磁盘空间跌破/恢复安全红线提醒
    DiskSpaceLow {
        free_bytes: u64,
        threshold_bytes: u64,
        degraded: bool,
    },
    CookieExpiring {
        mount_id: String,
        reason: String,
    },
    SourceStateChanged {
        mount_id: String,
        state: String,
        reason: String,
    },
    /// 挂载盘纯内存上传触发单文件/总池超限时广播，用于弹出系统通知与前端引导条
    UploadRejected {
        mount_id: String,
        parent_path: String,
        file_name: String,
        observed_bytes: u64,
        limit_bytes: u64,
        reason: String,
    },
    /// 外部入口（如访达右键 AskWindow 模式）请求唤起软件选择目标目录并流式上传
    ExternalUploadRequested {
        local_paths: Vec<String>,
    },
    /// 请求主微内核实例懒创建或聚焦桌面程序窗口（由单实例副进程或菜单栏动作触发）
    OpenConsoleRequested {
        route: Option<String>,
    },
    /// 全局性能或微内核运行配置已更新（用于通知菜单栏、LaunchAgent 等组件实时同步）
    SettingsUpdated,
}

/// 规范化虚拟路径，始终返回以 `/` 开头、无尾部斜杠（根目录为 `/`）且不含 `..` 的安全路径
///
/// 严格保留路径段内原有的前后空格（如夸克网盘中真实存在的 `"资料 "` 目录名），不做整串 `trim()`。
pub fn normalize_virtual_path(input: &str) -> crate::error::VfsResult<String> {
    if input.is_empty() || input == "/" {
        return Ok("/".to_string());
    }

    let mut segments = Vec::new();
    for part in input.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(crate::error::VfsError::InvalidPath(format!(
                "不允许路径穿越片段: {input}"
            )));
        }
        segments.push(part);
    }

    if segments.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

/// 拆分父路径与节点名，例如 `/a/b/c.mp4` -> `("/a/b", "c.mp4")`
pub fn split_parent_and_name(normalized_path: &str) -> Option<(String, String)> {
    if normalized_path == "/" {
        return None;
    }
    let trimmed = normalized_path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some(("", name)) => Some(("/".to_string(), name.to_string())),
        Some((parent, name)) => Some((parent.to_string(), name.to_string())),
        None => Some(("/".to_string(), trimmed.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_virtual_path, split_parent_and_name};

    #[test]
    fn normalize_virtual_path_preserves_segment_spaces() {
        assert_eq!(normalize_virtual_path("").expect("empty"), "/");
        assert_eq!(normalize_virtual_path("/").expect("root"), "/");
        assert_eq!(
            normalize_virtual_path("/资料 / 笔记 /").expect("spaces"),
            "/资料 / 笔记 "
        );
        assert_eq!(
            normalize_virtual_path("//a/./b/").expect("dots"),
            "/a/b"
        );
        assert!(normalize_virtual_path("/a/../b").is_err());
    }

    #[test]
    fn split_parent_and_name_preserves_spaces() {
        assert_eq!(
            split_parent_and_name("/资料 /readme .md"),
            Some(("/资料 ".to_string(), "readme .md".to_string()))
        );
        assert_eq!(
            split_parent_and_name("/资料 "),
            Some(("/".to_string(), "资料 ".to_string()))
        );
        assert_eq!(split_parent_and_name("/"), None);
    }
}
