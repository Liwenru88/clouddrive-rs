export type NodeKind = 'file' | 'directory';
export type RouteMode = 'auto' | 'proxy_only' | 'prefer302';
export type ExtensionFilterMode = 'disabled' | 'include' | 'exclude';
export type EvictionStrategy = 'lru' | 'largest_first' | 'smallest_first';
export type TransferStatus = 'pending' | 'running' | 'paused' | 'completed' | 'failed';
export type TransferOperatorType = 'mount_write' | 'copy' | 'manual_upload' | 'download' | 'backup';
export type TransferStage =
  | 'queued'
  | 'hashing'
  | 'rapid_check'
  | 'uploading'
  | 'completing'
  | 'downloading'
  | 'spooling'
  | 'completed'
  | 'failed'
  | 'cancelled';
export type TransferSourceMode = 'memory' | 'local_stream' | 'disk_spool';
export type FinderUploadMode = 'direct' | 'ask_window';
export type CacheTier = 'hot' | 'stream';
export type CachePurgeScope = 'stream_only' | 'hot_only' | 'all';
export type WarmupMode = 'metadata_only' | 'media_hot' | 'incremental';
export type WarmupSchedule = 'manual' | 'every_6h' | 'daily' | 'weekly';
export type WarmupJobStatus =
  | 'queued'
  | 'running'
  | 'yielded_for_playback'
  | 'paused'
  | 'completed'
  | 'cancelled'
  | 'failed';

export interface CachePurgeReport {
  scope: CachePurgeScope;
  reclaimed_bytes: number;
}

export interface WarmupSummary {
  scanned_dirs: number;
  total_files: number;
  warmed_videos: number;
  warmed_small_files: number;
  skipped_cached: number;
  failed_items: number;
  bytes_fetched: number;
}

export interface WarmupProfile {
  id: string;
  mount_id: string;
  folder_path: string;
  mode: WarmupMode;
  schedule: WarmupSchedule;
  pin_meta_ttl_zero: boolean;
  enabled: boolean;
  last_run_at?: string | null;
  last_summary?: WarmupSummary | null;
  created_at: string;
  updated_at: string;
}

export interface UpsertWarmupProfileRequest {
  mount_id: string;
  folder_path: string;
  mode: WarmupMode;
  schedule: WarmupSchedule;
  pin_meta_ttl_zero: boolean;
  enabled: boolean;
}

export interface StartWarmupRequest {
  profile_id?: string | null;
  mount_id?: string | null;
  folder_path?: string | null;
  mode?: WarmupMode | null;
  pin_meta_ttl_zero?: boolean | null;
}

export interface WarmupJobSnapshot {
  id: string;
  profile_id?: string | null;
  mount_id: string;
  folder_path: string;
  mode: WarmupMode;
  status: WarmupJobStatus;
  current_item?: string | null;
  scanned_dirs: number;
  total_candidates: number;
  processed_candidates: number;
  warmed_videos: number;
  warmed_small_files: number;
  skipped_cached: number;
  failed_items: number;
  bytes_fetched: number;
  speed_bps: number;
  error?: string | null;
  started_at: string;
  updated_at: string;
}

export interface LanNfsStatus {
  enabled: boolean;
  running: boolean;
  port: number;
  source_mount_id?: string | null;
  read_only: boolean;
  lan_ips: string[];
  export_urls: string[];
  mount_commands: string[];
  error?: string | null;
}

export type ThemeMode = 'dark' | 'light' | 'system';

export interface UiPreferences {
  theme: ThemeMode;
  defaultDownloadDir: string;
  askDownloadDirEachTime: boolean;
}

export interface BatchUploadSummary {
  accepted_files: number;
  created_dirs: number;
  skipped_items: number;
  task_ids: string[];
}

export interface FinderQuickActionStatus {
  supported: boolean;
  installed: boolean;
  service_name: string;
  workflow_path: string;
  upload_mode: FinderUploadMode;
  default_mount_id?: string | null;
  default_dir: string;
}

export type VfsEvent =
  | { type: 'mount_changed'; mount_id: string; action: string }
  | { type: 'file_mutated'; mount_id: string; node_id: string; action: string }
  | { type: 'transfer_updated'; task: TransferTask }
  | { type: 'cache_purged'; reclaimed_bytes: number; scope?: CachePurgeScope }
  | { type: 'warmup_updated'; job: WarmupJobSnapshot }
  | { type: 'disk_space_low'; free_bytes: number; threshold_bytes: number; degraded: boolean }
  | { type: 'cookie_expiring'; mount_id: string; reason: string }
  | { type: 'source_state_changed'; mount_id: string; state: string; reason: string }
  | {
      type: 'upload_rejected';
      mount_id: string;
      parent_path: string;
      file_name: string;
      observed_bytes: number;
      limit_bytes: number;
      reason: string;
    }
  | { type: 'external_upload_requested'; local_paths: string[] }
  | { type: 'open_console_requested'; route?: string | null }
  | { type: 'settings_updated' };

export interface PendingRejectedNotice {
  mount_id: string;
  parent_path: string;
  file_name: string;
  observed_bytes: number;
  limit_bytes: number;
  reason: string;
}

export interface PendingUiSnapshot {
  initial_route?: string | null;
  external_upload_paths: string[];
  rejected_notice?: PendingRejectedNotice | null;
  cookie_alerts: Record<string, string>;
  source_faults: Record<string, { state: string; reason: string }>;
}

export interface VfsNode {
  id: string;
  parent_id: string;
  name: string;
  kind: NodeKind;
  size: number;
  modified_at?: string | null;
  hash?: string | null;
  extra: Record<string, string>;
}

export interface CacheStats {
  meta_entries: number;
  chunk_memory_entries: number;
  chunk_memory_bytes: number;
  probe_memory_entries: number;
  active_prefetch_tasks: number;
  chunk_disk_files: number;
  chunk_disk_bytes: number;
  hot_disk_files: number;
  hot_disk_bytes: number;
  hot_protected_videos: number;
  hot_small_files: number;
  stream_disk_files: number;
  stream_disk_bytes: number;
  hot_hits: number;
  stream_hits: number;
  host_free_disk_bytes?: number | null;
  disk_low_space_degraded: boolean;
  active_cache_dir?: string;
  default_cache_dir?: string;
  disk_evicted_segments: number;
  disk_scan_completed: boolean;
  eviction_strategy: EvictionStrategy;
  chunk_hits: number;
  chunk_misses: number;
  hit_rate: number;
  bytes_served: number;
}

export interface RuntimeStatus {
  version: string;
  uptime_secs: number;
  active_mounts: number;
  total_mounts: number;
  http_endpoint: string;
  webdav_endpoint: string;
  grpc_endpoint: string;
  upload_speed_bps?: number;
  download_speed_bps?: number;
  upload_total_bytes?: number;
  download_total_bytes?: number;
  cache: CacheStats;
  mount_backends?: string[];
}

export interface CachePolicy {
  enabled: boolean;
  chunk_size_bytes: number;
  min_read_length_bytes: number;
  default_read_length_bytes: number;
  session_gap_bytes: number;
  max_download_threads: number;
  read_ahead_chunks: number;
  max_memory_bytes: number;
  max_disk_bytes: number;
  min_file_size_bytes: number;
  max_file_size_bytes: number;
  extension_filter_mode: ExtensionFilterMode;
  extensions: string[];
}

export interface ProxyConfig {
  url: string;
  username?: string | null;
  password?: string | null;
}

export interface SystemPerformanceSettings {
  max_preprocess_tasks: number;
  max_process_tasks: number;
  max_download_speed_kbps: number;
  max_upload_speed_kbps: number;
  upload_delay_ms: number;
  upload_ignored_extensions: string[];
  mount_upload_max_file_bytes: number;
  mount_upload_memory_pool_bytes: number;
  finder_upload_mode: FinderUploadMode;
  finder_default_mount_id?: string | null;
  finder_default_dir: string;
  disk_cache_dir?: string | null;
  disk_cache_max_bytes: number;
  stream_cache_idle_expire_days: number;
  transfer_history_retention_days: number;
  hot_disk_cache_max_bytes: number;
  hot_small_file_max_bytes: number;
  video_head_cache_bytes: number;
  video_tail_cache_bytes: number;
  min_free_disk_bytes: number;
  warmup_concurrency: number;
  warmup_speed_limit_kbps: number;
  lan_nfs_enabled: boolean;
  lan_nfs_port: number;
  lan_nfs_mount_id?: string | null;
  disk_cache_eviction_strategy: EvictionStrategy;
  max_meta_entries: number;
  source_unavailable_grace_secs: number;
  use_temp_file_for_cross_cloud_copy: boolean;
  queue_high_water: number;
  queue_low_water: number;
  microkernel_mode: boolean;
  start_in_background: boolean;
  show_tray_icon: boolean;
  show_tray_transfer_speed: boolean;
  show_tray_upload_speed: boolean;
  show_tray_download_speed: boolean;
  launch_at_login: boolean;
}

export interface FolderCacheRule {
  mount_id: string;
  folder_path: string;
  enabled: boolean;
  min_file_size_bytes: number;
  max_file_size_bytes: number;
  extension_filter_mode: ExtensionFilterMode;
  extensions: string[];
  updated_at: string;
}

export interface EffectiveFolderCacheRule {
  rule: FolderCacheRule;
  inherited_from?: string | null;
}

export interface FolderTtlRule {
  mount_id: string;
  folder_path: string;
  dir_cache_ttl_secs: number;
  updated_at: string;
}

export interface ByteRange {
  start: number;
  end: number;
}

export interface PrefetchHintReply {
  hint_id: string;
  accepted_range_count: number;
  rejected_range_count: number;
}

export interface ActivePrefetchHint {
  hint_id: string;
  mount_id: string;
  path: string;
  range_count: number;
  expires_at: string;
}

export interface MiddlewareConfig {
  rate_limit: {
    enabled: boolean;
    max_qps: number;
    max_concurrent_reads: number;
  };
  route_mode: RouteMode;
  crypto: {
    enabled: boolean;
    encrypt_filenames: boolean;
    algorithm: string;
  };
  hooks: {
    enabled: boolean;
    webhook_url?: string | null;
    events: string[];
  };
}

export interface MountConfig {
  id: string;
  name: string;
  mount_path: string;
  provider_type: string;
  config_json: Record<string, unknown>;
  middlewares: MiddlewareConfig;
  cache_policy: CachePolicy;
  meta_ttl_secs: number;
  enabled: boolean;
  created_at: string;
  updated_at: string;
}

export interface CreateMountRequest {
  name: string;
  mount_path: string;
  provider_type: string;
  config_json: Record<string, unknown>;
  meta_ttl_secs?: number;
}

export interface UpdateMountRequest {
  name?: string;
  config_json?: Record<string, unknown>;
  middlewares?: MiddlewareConfig;
  cache_policy?: CachePolicy;
  meta_ttl_secs?: number;
  enabled?: boolean;
}

export interface ProviderHealth {
  ok: boolean;
  message: string;
  total_bytes?: number | null;
  used_bytes?: number | null;
}

export type QuarkQrStatus = 'waiting' | 'confirmed' | 'expired' | 'failed';

export interface QuarkQrSessionReply {
  session_id: string;
  qr_url: string;
  qr_svg: string;
  expires_in_secs: number;
}

export interface QuarkQrPollReply {
  session_id: string;
  status: QuarkQrStatus;
  message: string;
  cookie?: string | null;
  nickname?: string | null;
  has_puus: boolean;
}

export interface TransferTask {
  id: string;
  task_type: string;
  mount_id: string;
  src_path: string;
  dst_path: string;
  total_bytes: number;
  done_bytes: number;
  status: TransferStatus;
  error?: string | null;
  operator_type?: TransferOperatorType;
  priority?: number;
  stage?: TransferStage;
  source_mode?: TransferSourceMode;
  speed_bps?: number;
  eta_secs?: number | null;
  part_index?: number | null;
  part_total?: number | null;
  rapid_uploaded?: boolean;
  created_at: string;
  updated_at: string;
}

export type OsMountBackendKind = 'nfs' | 'fuse' | 'webdav_mount';
export type OsMountStatus = 'mounted' | 'unmounted' | 'error';

export interface BackendProbe {
  backend: OsMountBackendKind;
  label: string;
  available: boolean;
  requires_driver: boolean;
  summary: string;
  install_hint?: string | null;
}

export interface CreateOsMountRequest {
  source_mount_id?: string | null;
  backend: OsMountBackendKind;
  local_dir: string;
  volume_name?: string | null;
  read_only: boolean;
  auto_mount: boolean;
  ignore_macos_junk: boolean;
  allow_other?: boolean;
}

export interface OsMountSession {
  id: string;
  source_mount_id?: string | null;
  backend: OsMountBackendKind;
  local_dir: string;
  volume_name: string;
  read_only: boolean;
  auto_mount: boolean;
  ignore_macos_junk: boolean;
  allow_other?: boolean;
  status: OsMountStatus;
  detail: string;
  endpoint?: string | null;
  created_at: string;
  updated_at: string;
}
