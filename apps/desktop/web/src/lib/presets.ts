import type {
  EvictionStrategy,
  SystemPerformanceSettings,
  WarmupMode,
  WarmupSchedule,
} from './types';

export interface PresetOption<T extends number | string> {
  label: string;
  value: T;
  recommended?: boolean;
  hint?: string;
}

const KiB = 1024;
const MiB = 1024 * 1024;
const GiB = 1024 * 1024 * 1024;

/** 全局下载限速挡位（KB/s，0 表示不限速） */
export const DOWNLOAD_SPEED_PRESETS: PresetOption<number>[] = [
  { label: '不限速', value: 0, recommended: true },
  { label: '5 MB/s', value: 5 * 1024 },
  { label: '10 MB/s', value: 10 * 1024 },
  { label: '20 MB/s', value: 20 * 1024 },
  { label: '50 MB/s', value: 50 * 1024 },
];

/** 全局上传限速挡位（KB/s，0 表示不限速） */
export const UPLOAD_SPEED_PRESETS: PresetOption<number>[] = [
  { label: '不限速', value: 0, recommended: true },
  { label: '2 MB/s', value: 2 * 1024 },
  { label: '5 MB/s', value: 5 * 1024 },
  { label: '10 MB/s', value: 10 * 1024 },
  { label: '20 MB/s', value: 20 * 1024 },
];

/** 传输中心顶部快捷限速胶囊（同时调整上传/下载全局限速） */
export const QUICK_TRANSFER_SPEED_PRESETS: PresetOption<number>[] = [
  { label: '不限速', value: 0 },
  { label: '10 MB/s', value: 10 * 1024 },
  { label: '20 MB/s', value: 20 * 1024 },
];

/** 挂载盘单文件纯内存上限挡位（字节） */
export const MOUNT_MAX_FILE_PRESETS: PresetOption<number>[] = [
  { label: '64 MiB', value: 64 * MiB },
  { label: '128 MiB', value: 128 * MiB },
  { label: '256 MiB', value: 256 * MiB, recommended: true },
  { label: '512 MiB', value: 512 * MiB },
  { label: '1 GiB', value: 1 * GiB },
];

/** 挂载盘总内存缓冲池挡位（字节） */
export const MOUNT_MEMORY_POOL_PRESETS: PresetOption<number>[] = [
  { label: '512 MiB', value: 512 * MiB },
  { label: '1 GiB', value: 1 * GiB, recommended: true },
  { label: '2 GiB', value: 2 * GiB },
  { label: '4 GiB', value: 4 * GiB },
];

/** L2-Stream 正片滑动池上限挡位（字节） */
export const DISK_CACHE_MAX_PRESETS: PresetOption<number>[] = [
  { label: '关闭 (0)', value: 0 },
  { label: '2 GiB', value: 2 * GiB },
  { label: '4 GiB', value: 4 * GiB },
  { label: '6 GiB', value: 6 * GiB, recommended: true },
  { label: '10 GiB', value: 10 * GiB },
  { label: '20 GiB', value: 20 * GiB },
  { label: '50 GiB', value: 50 * GiB },
];

/** L2-Stream 正片滑动池闲置自动过期天数（天，0 = 不按时间过期；绝不触碰 L2-Hot） */
export const STREAM_IDLE_EXPIRE_PRESETS: PresetOption<number>[] = [
  { label: '不按时间过期', value: 0 },
  { label: '3 天', value: 3 },
  { label: '7 天', value: 7, recommended: true },
  { label: '14 天', value: 14 },
  { label: '30 天', value: 30 },
];

/** L2-Hot 媒体热区独立配额挡位（字节，永不被正片流冲刷） */
export const HOT_DISK_CACHE_PRESETS: PresetOption<number>[] = [
  { label: '关闭 (0)', value: 0 },
  { label: '512 MiB', value: 512 * MiB },
  { label: '1 GiB', value: 1 * GiB },
  { label: '2 GiB', value: 2 * GiB, recommended: true },
  { label: '4 GiB', value: 4 * GiB },
  { label: '8 GiB', value: 8 * GiB },
];

/** 海报/NFO/字幕小资源自动入热区上限（字节） */
export const HOT_SMALL_FILE_PRESETS: PresetOption<number>[] = [
  { label: '关闭', value: 0 },
  { label: '2 MiB', value: 2 * MiB },
  { label: '4 MiB', value: 4 * MiB },
  { label: '8 MiB', value: 8 * MiB, recommended: true },
  { label: '16 MiB', value: 16 * MiB },
];

/** 视频首尾索引秒开保护三档预设 */
export const VIDEO_HEAD_TAIL_PRESETS = [
  {
    id: 'light',
    label: '轻量（首 2M + 尾 1M）',
    head: 2 * MiB,
    tail: 1 * MiB,
    desc: '节省 SSD 空间，满足常规 MP4/MKV 快速起播',
  },
  {
    id: 'balanced',
    label: '均衡（首 4M + 尾 2M）',
    head: 4 * MiB,
    tail: 2 * MiB,
    recommended: true,
    desc: '覆盖绝大多数 Infuse 详情探测、MP4 moov 与 MKV Cues',
  },
  {
    id: 'turbo',
    label: '极速（首 8M + 尾 4M）',
    head: 8 * MiB,
    tail: 4 * MiB,
    desc: '面向 4K Remux 与超大内封轨道原盘，首帧秒出',
  },
] as const;

/** 宿主机 SSD 剩余空间安全红线（字节） */
export const MIN_FREE_DISK_PRESETS: PresetOption<number>[] = [
  { label: '关闭', value: 0 },
  { label: '2 GiB', value: 2 * GiB },
  { label: '5 GiB', value: 5 * GiB, recommended: true },
  { label: '10 GiB', value: 10 * GiB },
  { label: '20 GiB', value: 20 * GiB },
];

/** 后台影视库预热并发协程挡位 */
export const WARMUP_CONCURRENCY_PRESETS: PresetOption<number>[] = [
  { label: '温和 (1 路)', value: 1 },
  { label: '均衡 (2 路)', value: 2, recommended: true },
  { label: '快速 (3 路)', value: 3 },
];

/** 后台影视库预热独立限速挡位（KB/s） */
export const WARMUP_SPEED_PRESETS: PresetOption<number>[] = [
  { label: '5 MB/s', value: 5 * 1024 },
  { label: '20 MB/s', value: 20 * 1024, recommended: true },
  { label: '50 MB/s', value: 50 * 1024 },
  { label: '不限速', value: 0 },
];

/** 影视库预热模式三选一卡片 */
export const WARMUP_MODE_OPTIONS: Array<{
  value: WarmupMode;
  title: string;
  desc: string;
  recommended?: boolean;
}> = [
  {
    value: 'media_hot',
    title: '媒体热区全预热',
    desc: '目录树 + 海报/NFO/字幕 + 视频首尾索引一次入热区，已缓存自动断点跳过。',
    recommended: true,
  },
  {
    value: 'metadata_only',
    title: '仅极速扫目录树',
    desc: '只将所有文件夹与文件清单写入 SQLite，不下载任何视频内容，最省流量。',
  },
  {
    value: 'incremental',
    title: '强制刷新增量补齐',
    desc: '穿透刷新目录发现新入库影片，仅补齐新增文件的海报与视频首尾。',
  },
];

/** 影视库定时增量预热频率 */
export const WARMUP_SCHEDULE_PRESETS: PresetOption<WarmupSchedule>[] = [
  { label: '仅手动', value: 'manual', recommended: true },
  { label: '每 6 小时', value: 'every_6h' },
  { label: '每天一次', value: 'daily' },
  { label: '每周一次', value: 'weekly' },
];

/** 局域网只读 NFSv3 共享监听端口预设 */
export const LAN_NFS_PORT_PRESETS: PresetOption<number>[] = [
  { label: '2049（标准端口）', value: 2049, recommended: true },
  { label: '12049', value: 12049 },
  { label: '20490', value: 20490 },
];

/** 挂载写入防抖延迟挡位（毫秒） */
export const UPLOAD_DELAY_PRESETS: PresetOption<number>[] = [
  { label: '0.5 秒', value: 500 },
  { label: '1.2 秒', value: 1200, recommended: true },
  { label: '2 秒', value: 2000 },
  { label: '5 秒', value: 5000 },
];

/** 云源熔断冷却时间挡位（秒） */
export const SOURCE_GRACE_PRESETS: PresetOption<number>[] = [
  { label: '关闭', value: 0 },
  { label: '10 秒', value: 10 },
  { label: '15 秒', value: 15, recommended: true },
  { label: '30 秒', value: 30 },
  { label: '60 秒', value: 60 },
];

/** 元数据缓存表最大条目上限挡位 */
export const MAX_META_ENTRIES_PRESETS: PresetOption<number>[] = [
  { label: '5 万条', value: 50_000 },
  { label: '20 万条', value: 200_000, recommended: true },
  { label: '50 万条', value: 500_000 },
  { label: '100 万条', value: 1_000_000 },
];

/** 终态历史传输记录自动保留周期挡位（天，0 = 永久保留；活跃任务始终受保护） */
export const TRANSFER_RETENTION_PRESETS: PresetOption<number>[] = [
  { label: '7 天', value: 7 },
  { label: '30 天', value: 30, recommended: true },
  { label: '90 天', value: 90 },
  { label: '永久保留', value: 0 },
];

/** 批量任务队列背压水位三档预设 */
export const QUEUE_WATER_PRESETS = [
  { id: 'light', label: '轻量 (500 / 200)', high: 500, low: 200, desc: '小内存主机适用' },
  {
    id: 'standard',
    label: '标准 (2000 / 500)',
    high: 2000,
    low: 500,
    recommended: true,
    desc: '日常递归上传推荐',
  },
  { id: 'heavy', label: '大批量 (5000 / 1500)', high: 5000, low: 1500, desc: '海量小文件归档' },
] as const;

/** 元数据目录 TTL 挡位（秒，0 表示永不过期） */
export const META_TTL_PRESETS: PresetOption<number>[] = [
  { label: '30 秒', value: 30 },
  { label: '1 分钟', value: 60 },
  { label: '5 分钟', value: 300, recommended: true },
  { label: '30 分钟', value: 1800 },
  { label: '1 小时', value: 3600 },
  { label: '永不过期', value: 0 },
];

/** 单云盘顺序流分块大小挡位（字节） */
export const CHUNK_SIZE_PRESETS: PresetOption<number>[] = [
  { label: '1 MiB', value: 1 * MiB },
  { label: '2 MiB', value: 2 * MiB },
  { label: '4 MiB', value: 4 * MiB, recommended: true },
  { label: '8 MiB', value: 8 * MiB },
  { label: '16 MiB', value: 16 * MiB },
];

/** 单云盘独立内存热块池挡位（字节） */
export const MOUNT_READ_MEM_PRESETS: PresetOption<number>[] = [
  { label: '64 MiB', value: 64 * MiB },
  { label: '128 MiB', value: 128 * MiB, recommended: true },
  { label: '256 MiB', value: 256 * MiB },
  { label: '512 MiB', value: 512 * MiB },
];

/** 自适应探针最小读长挡位（字节） */
export const MIN_READ_LEN_PRESETS: PresetOption<number>[] = [
  { label: '128 KiB', value: 128 * KiB },
  { label: '256 KiB', value: 256 * KiB, recommended: true },
  { label: '512 KiB', value: 512 * KiB },
  { label: '1 MiB', value: 1 * MiB },
];

/** 自适应预热默认读长挡位（字节） */
export const DEFAULT_READ_LEN_PRESETS: PresetOption<number>[] = [
  { label: '512 KiB', value: 512 * KiB },
  { label: '1 MiB', value: 1 * MiB, recommended: true },
  { label: '2 MiB', value: 2 * MiB },
  { label: '4 MiB', value: 4 * MiB },
];

/** 连续读会话间隙阈值挡位（字节） */
export const SESSION_GAP_PRESETS: PresetOption<number>[] = [
  { label: '256 KiB', value: 256 * KiB },
  { label: '512 KiB', value: 512 * KiB, recommended: true },
  { label: '1 MiB', value: 1 * MiB },
  { label: '2 MiB', value: 2 * MiB },
];

/** 缓存文件体积过滤挡位（字节，0 = 不限） */
export const FILE_SIZE_FILTER_PRESETS: PresetOption<number>[] = [
  { label: '不限', value: 0, recommended: true },
  { label: '1 MiB', value: 1 * MiB },
  { label: '10 MiB', value: 10 * MiB },
  { label: '100 MiB', value: 100 * MiB },
  { label: '1 GiB', value: 1 * GiB },
  { label: '10 GiB', value: 10 * GiB },
];

/** 防风控限流预设档位 */
export const RATE_LIMIT_PRESETS = [
  { id: 'conservative', label: '保守 (10 QPS / 8 并发)', qps: 10, reads: 8 },
  { id: 'balanced', label: '均衡 (20 QPS / 16 并发)', qps: 20, reads: 16, recommended: true },
  { id: 'fast', label: '激进 (40 QPS / 32 并发)', qps: 40, reads: 32 },
] as const;

/** 上游请求读超时挡位（秒） */
export const READ_TIMEOUT_PRESETS: PresetOption<number>[] = [
  { label: '15 秒', value: 15 },
  { label: '30 秒', value: 30, recommended: true },
  { label: '60 秒', value: 60 },
  { label: '120 秒', value: 120 },
];

/** 预热缓存有效期挡位（秒） */
export const PREFETCH_TTL_PRESETS: PresetOption<number>[] = [
  { label: '1 分钟', value: 60 },
  { label: '5 分钟', value: 300, recommended: true },
  { label: '15 分钟', value: 900 },
  { label: '30 分钟', value: 1800 },
];

/** 磁盘缓存淘汰策略卡片定义 */
export const EVICTION_STRATEGY_OPTIONS: Array<{
  value: EvictionStrategy;
  title: string;
  desc: string;
  recommended?: boolean;
}> = [
  {
    value: 'lru',
    title: 'LRU · 最近最少使用',
    desc: '均衡淘汰最久未访问的缓存段，适合影音与办公混合使用。',
    recommended: true,
  },
  {
    value: 'largest_first',
    title: '优先清理大文件',
    desc: '容量紧张时优先回收超大视频缓存，保护常看小文件与封面图。',
  },
  {
    value: 'smallest_first',
    title: '优先清理小文件',
    desc: '优先回收零散小文件，保留正在追剧的 4K 视频热段。',
  },
];

/** 自动忽略的上传临时扩展名建议胶囊 */
export const IGNORED_EXTENSION_SUGGESTIONS = [
  'tmp',
  'part',
  'crdownload',
  'download',
  'swp',
  'bak',
  'opdownload',
];

/** 磁盘缓存扩展名过滤建议胶囊（影音 / 镜像 / 归档） */
export const CACHE_EXTENSION_SUGGESTIONS = [
  'mp4',
  'mkv',
  'mov',
  'avi',
  'ts',
  'm2ts',
  'flac',
  'iso',
  'zip',
  'pdf',
];

/** 常用本地挂载路径快捷胶囊 */
export const LOCAL_MOUNT_DIR_SUGGESTIONS = [
  '~/QuarkDrive',
  '~/SkyDock',
  '~/QuarkArchive',
  '~/Movies/SkyDock',
];

/** 3 套全局性能一键场景预设 */
export interface PerformanceScenarioPreset {
  id: 'media' | 'office' | 'turbo';
  title: string;
  badge?: string;
  description: string;
  highlights: string[];
  patch: Partial<SystemPerformanceSettings>;
}

export const PERFORMANCE_SCENARIO_PRESETS: PerformanceScenarioPreset[] = [
  {
    id: 'media',
    title: '影音流畅播放',
    badge: '推荐',
    description: '兼顾 4K 拖动秒开与稳定上行，平衡本地磁盘与内存占用。',
    highlights: ['不限速', '媒体热区 2 GiB + 正片池 6 GiB', '上传并发 3 / 预处理 2', '跨云复制省流'],
    patch: {
      max_preprocess_tasks: 2,
      max_process_tasks: 3,
      max_download_speed_kbps: 0,
      max_upload_speed_kbps: 0,
      hot_disk_cache_max_bytes: 2 * GiB,
      disk_cache_max_bytes: 6 * GiB,
      disk_cache_eviction_strategy: 'lru',
      use_temp_file_for_cross_cloud_copy: true,
    },
  },
  {
    id: 'office',
    title: '省流量轻量办公',
    description: '控制后台带宽与缓存占用，优先保留常用文档与小图。',
    highlights: ['下载限 20 MB/s · 上传限 10 MB/s', '磁盘缓存 2 GiB · 保小文件', '并发 2 / 预处理 1'],
    patch: {
      max_preprocess_tasks: 1,
      max_process_tasks: 2,
      max_download_speed_kbps: 20 * 1024,
      max_upload_speed_kbps: 10 * 1024,
      disk_cache_max_bytes: 2 * GiB,
      disk_cache_eviction_strategy: 'largest_first',
      use_temp_file_for_cross_cloud_copy: true,
    },
  },
  {
    id: 'turbo',
    title: '满带宽极速传输',
    description: '面向大文件批量上传下载与高码率蓝光片源，释放高并发。',
    highlights: ['不限速', '磁盘缓存 10 GiB · 保视频热段', '上传并发 6 / 预处理 4'],
    patch: {
      max_preprocess_tasks: 4,
      max_process_tasks: 6,
      max_download_speed_kbps: 0,
      max_upload_speed_kbps: 0,
      disk_cache_max_bytes: 10 * GiB,
      disk_cache_eviction_strategy: 'smallest_first',
      use_temp_file_for_cross_cloud_copy: true,
    },
  },
];
