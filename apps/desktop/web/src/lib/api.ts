import { invoke } from '@tauri-apps/api/core';
import type {
  ActivePrefetchHint,
  BackendProbe,
  BatchUploadSummary,
  ByteRange,
  CachePurgeReport,
  CachePurgeScope,
  CreateMountRequest,
  CreateOsMountRequest,
  EffectiveFolderCacheRule,
  FinderQuickActionStatus,
  FolderCacheRule,
  FolderTtlRule,
  LanNfsStatus,
  MountConfig,
  OsMountSession,
  PendingUiSnapshot,
  PrefetchHintReply,
  ProviderHealth,
  QuarkQrPollReply,
  QuarkQrSessionReply,
  RuntimeStatus,
  StartWarmupRequest,
  SystemPerformanceSettings,
  TransferTask,
  UpdateMountRequest,
  UpsertWarmupProfileRequest,
  VfsNode,
  WarmupJobSnapshot,
  WarmupProfile,
} from './types';

/** 判断当前是否运行在 Tauri v2 桌面容器内 */
export function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

async function httpJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    headers: { 'Content-Type': 'application/json', ...(init?.headers ?? {}) },
    ...init,
  });
  if (!res.ok) {
    let detail = `${res.status} ${res.statusText}`;
    try {
      const errBody = (await res.json()) as { error?: string };
      if (errBody.error) detail = errBody.error;
    } catch {
      // 保留原始状态文案
    }
    throw new Error(detail);
  }
  return (await res.json()) as T;
}

/** 统一双端 API 适配层：桌面端走 Tauri IPC，无头 Web 模式自动降级为同源 REST API */
export const apiClient = {
  async getStatus(): Promise<RuntimeStatus> {
    if (isTauriRuntime()) {
      return invoke<RuntimeStatus>('get_status');
    }
    return httpJson<RuntimeStatus>('/api/v1/status');
  },

  async startQuarkQrLogin(): Promise<QuarkQrSessionReply> {
    if (isTauriRuntime()) {
      return invoke<QuarkQrSessionReply>('start_quark_qr_login');
    }
    return httpJson<QuarkQrSessionReply>('/api/v1/providers/quark/qr-login', {
      method: 'POST',
    });
  },

  async pollQuarkQrLogin(sessionId: string): Promise<QuarkQrPollReply> {
    if (isTauriRuntime()) {
      return invoke<QuarkQrPollReply>('poll_quark_qr_login', { sessionId });
    }
    return httpJson<QuarkQrPollReply>(
      `/api/v1/providers/quark/qr-login/${encodeURIComponent(sessionId)}`,
    );
  },

  async listMounts(): Promise<MountConfig[]> {
    if (isTauriRuntime()) {
      return invoke<MountConfig[]>('list_mounts');
    }
    return httpJson<MountConfig[]>('/api/v1/mounts');
  },

  async createMount(req: CreateMountRequest): Promise<MountConfig> {
    if (isTauriRuntime()) {
      return invoke<MountConfig>('create_mount', { req });
    }
    return httpJson<MountConfig>('/api/v1/mounts', {
      method: 'POST',
      body: JSON.stringify(req),
    });
  },

  async updateMount(id: string, req: UpdateMountRequest): Promise<MountConfig> {
    if (isTauriRuntime()) {
      return invoke<MountConfig>('update_mount', { id, req });
    }
    return httpJson<MountConfig>(`/api/v1/mounts/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(req),
    });
  },

  async deleteMount(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('delete_mount', { id });
      return;
    }
    await httpJson(`/api/v1/mounts/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },

  async checkMountHealth(id: string): Promise<ProviderHealth> {
    if (isTauriRuntime()) {
      return invoke<ProviderHealth>('check_mount_health', { id });
    }
    return httpJson<ProviderHealth>(`/api/v1/mounts/${encodeURIComponent(id)}/health`, {
      method: 'POST',
    });
  },

  async listDir(mountId: string, path: string, refresh = false): Promise<VfsNode[]> {
    if (isTauriRuntime()) {
      return invoke<VfsNode[]>('list_dir', { mountId, path, refresh });
    }
    const qs = new URLSearchParams({
      mount_id: mountId,
      path,
      refresh: String(refresh),
    });
    return httpJson<VfsNode[]>(`/api/v1/fs/list?${qs.toString()}`);
  },

  async createDir(mountId: string, path: string): Promise<VfsNode> {
    if (isTauriRuntime()) {
      return invoke<VfsNode>('create_dir', { mountId, path });
    }
    return httpJson<VfsNode>('/api/v1/fs/mkdir', {
      method: 'POST',
      body: JSON.stringify({ mount_id: mountId, path }),
    });
  },

  async renameNode(mountId: string, path: string, newName: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('rename_node', { mountId, path, newName });
      return;
    }
    await httpJson('/api/v1/fs/rename', {
      method: 'POST',
      body: JSON.stringify({ mount_id: mountId, path, new_name: newName }),
    });
  },

  async deleteNode(mountId: string, path: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('delete_node', { mountId, path });
      return;
    }
    const qs = new URLSearchParams({ mount_id: mountId, path });
    await httpJson(`/api/v1/fs?${qs.toString()}`, { method: 'DELETE' });
  },

  async copyBetweenMounts(
    srcMountId: string,
    srcPath: string,
    dstMountId: string,
    dstParentPath: string,
    dstFileName?: string | null,
  ): Promise<VfsNode> {
    if (isTauriRuntime()) {
      return invoke<VfsNode>('copy_between_mounts', {
        srcMountId,
        srcPath,
        dstMountId,
        dstParentPath,
        dstFileName: dstFileName ?? null,
      });
    }
    return httpJson<VfsNode>('/api/v1/transfers/copy-between', {
      method: 'POST',
      body: JSON.stringify({
        src_mount_id: srcMountId,
        src_path: srcPath,
        dst_mount_id: dstMountId,
        dst_parent_path: dstParentPath,
        dst_file_name: dstFileName ?? null,
      }),
    });
  },

  async listTransfers(): Promise<TransferTask[]> {
    if (isTauriRuntime()) {
      return invoke<TransferTask[]>('list_transfers');
    }
    return httpJson<TransferTask[]>('/api/v1/transfers');
  },

  async downloadLocalFile(
    mountId: string,
    virtualPath: string,
    localDestPath: string,
  ): Promise<TransferTask> {
    if (isTauriRuntime()) {
      return invoke<TransferTask>('download_local_file', {
        mountId,
        virtualPath,
        localDestPath,
      });
    }
    return httpJson<TransferTask>('/api/v1/transfers/download-local', {
      method: 'POST',
      body: JSON.stringify({
        mount_id: mountId,
        virtual_path: virtualPath,
        local_dest_path: localDestPath,
      }),
    });
  },

  async uploadLocalPaths(
    mountId: string,
    parentPath: string,
    localPaths: string[],
  ): Promise<BatchUploadSummary> {
    if (isTauriRuntime()) {
      return invoke<BatchUploadSummary>('upload_local_paths', {
        mountId,
        parentPath,
        localPaths,
      });
    }
    return httpJson<BatchUploadSummary>('/api/v1/transfers/upload-paths', {
      method: 'POST',
      body: JSON.stringify({
        mount_id: mountId,
        parent_path: parentPath,
        local_paths: localPaths,
      }),
    });
  },

  /** Web 无头模式单文件内存流式直传 */
  async uploadStreamFile(
    mountId: string,
    parentPath: string,
    file: File,
  ): Promise<TransferTask> {
    const qs = new URLSearchParams({
      mount_id: mountId,
      parent_path: parentPath,
      file_name: file.name,
    });
    const res = await fetch(`/api/v1/transfers/upload-stream?${qs.toString()}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/octet-stream' },
      body: file,
    });
    if (!res.ok) {
      let detail = `${res.status} ${res.statusText}`;
      try {
        const errBody = (await res.json()) as { error?: string };
        if (errBody.error) detail = errBody.error;
      } catch {
        // 保留原始状态文案
      }
      throw new Error(detail);
    }
    return (await res.json()) as TransferTask;
  },

  async readClipboardFilePaths(): Promise<string[]> {
    if (isTauriRuntime()) {
      return invoke<string[]>('read_clipboard_file_paths');
    }
    return [];
  },

  async pickLocalPaths(foldersOnly = false): Promise<string[]> {
    if (isTauriRuntime()) {
      return invoke<string[]>('pick_local_paths', { foldersOnly });
    }
    return [];
  },

  async getDefaultDownloadsDir(): Promise<string> {
    if (isTauriRuntime()) {
      return invoke<string>('get_default_downloads_dir');
    }
    return '~/Downloads';
  },

  async getFinderQuickActionStatus(): Promise<FinderQuickActionStatus> {
    if (isTauriRuntime()) {
      return invoke<FinderQuickActionStatus>('get_finder_quick_action_status');
    }
    return httpJson<FinderQuickActionStatus>('/api/v1/integrations/finder-quick-action');
  },

  async installFinderQuickAction(): Promise<FinderQuickActionStatus> {
    if (isTauriRuntime()) {
      return invoke<FinderQuickActionStatus>('install_finder_quick_action');
    }
    return httpJson<FinderQuickActionStatus>('/api/v1/integrations/finder-quick-action/install', {
      method: 'POST',
    });
  },

  async uninstallFinderQuickAction(): Promise<FinderQuickActionStatus> {
    if (isTauriRuntime()) {
      return invoke<FinderQuickActionStatus>('uninstall_finder_quick_action');
    }
    return httpJson<FinderQuickActionStatus>('/api/v1/integrations/finder-quick-action', {
      method: 'DELETE',
    });
  },

  async pauseTransfer(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('pause_transfer', { id });
      return;
    }
    await httpJson(`/api/v1/transfers/${encodeURIComponent(id)}/pause`, { method: 'POST' });
  },

  async resumeTransfer(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('resume_transfer', { id });
      return;
    }
    await httpJson(`/api/v1/transfers/${encodeURIComponent(id)}/resume`, { method: 'POST' });
  },

  async cancelTransfer(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('cancel_transfer', { id });
      return;
    }
    await httpJson(`/api/v1/transfers/${encodeURIComponent(id)}/cancel`, { method: 'POST' });
  },

  async purgeCache(scope: CachePurgeScope = 'all'): Promise<CachePurgeReport> {
    if (isTauriRuntime()) {
      return invoke<CachePurgeReport>('purge_cache', { scope });
    }
    return httpJson<CachePurgeReport>('/api/v1/cache/purge', {
      method: 'POST',
      body: JSON.stringify({ scope }),
    });
  },

  async listWarmupProfiles(): Promise<WarmupProfile[]> {
    if (isTauriRuntime()) {
      return invoke<WarmupProfile[]>('list_warmup_profiles');
    }
    return httpJson<WarmupProfile[]>('/api/v1/cache/warmup/profiles');
  },

  async upsertWarmupProfile(req: UpsertWarmupProfileRequest): Promise<WarmupProfile> {
    if (isTauriRuntime()) {
      return invoke<WarmupProfile>('upsert_warmup_profile', { req });
    }
    return httpJson<WarmupProfile>('/api/v1/cache/warmup/profiles', {
      method: 'PUT',
      body: JSON.stringify(req),
    });
  },

  async deleteWarmupProfile(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('delete_warmup_profile', { id });
      return;
    }
    await httpJson(`/api/v1/cache/warmup/profiles/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },

  async startWarmup(req: StartWarmupRequest): Promise<WarmupJobSnapshot> {
    if (isTauriRuntime()) {
      return invoke<WarmupJobSnapshot>('start_warmup', { req });
    }
    return httpJson<WarmupJobSnapshot>('/api/v1/cache/warmup/run', {
      method: 'POST',
      body: JSON.stringify(req),
    });
  },

  async listWarmupJobs(): Promise<WarmupJobSnapshot[]> {
    if (isTauriRuntime()) {
      return invoke<WarmupJobSnapshot[]>('list_warmup_jobs');
    }
    return httpJson<WarmupJobSnapshot[]>('/api/v1/cache/warmup/jobs');
  },

  async pauseWarmupJob(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('pause_warmup_job', { id });
      return;
    }
    await httpJson(`/api/v1/cache/warmup/jobs/${encodeURIComponent(id)}/pause`, {
      method: 'POST',
    });
  },

  async resumeWarmupJob(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('resume_warmup_job', { id });
      return;
    }
    await httpJson(`/api/v1/cache/warmup/jobs/${encodeURIComponent(id)}/resume`, {
      method: 'POST',
    });
  },

  async cancelWarmupJob(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('cancel_warmup_job', { id });
      return;
    }
    await httpJson(`/api/v1/cache/warmup/jobs/${encodeURIComponent(id)}/cancel`, {
      method: 'POST',
    });
  },

  async getLanNfsStatus(): Promise<LanNfsStatus> {
    if (isTauriRuntime()) {
      return invoke<LanNfsStatus>('get_lan_nfs_status');
    }
    return httpJson<LanNfsStatus>('/api/v1/os-mounts/lan-nfs');
  },

  async getPerformanceSettings(): Promise<SystemPerformanceSettings> {
    if (isTauriRuntime()) {
      return invoke<SystemPerformanceSettings>('get_performance_settings');
    }
    return httpJson<SystemPerformanceSettings>('/api/v1/settings/performance');
  },

  async updatePerformanceSettings(
    settings: SystemPerformanceSettings,
  ): Promise<SystemPerformanceSettings> {
    if (isTauriRuntime()) {
      return invoke<SystemPerformanceSettings>('update_performance_settings', { settings });
    }
    return httpJson<SystemPerformanceSettings>('/api/v1/settings/performance', {
      method: 'PUT',
      body: JSON.stringify(settings),
    });
  },

  async listFolderCacheRules(mountId?: string): Promise<FolderCacheRule[]> {
    if (isTauriRuntime()) {
      return invoke<FolderCacheRule[]>('list_folder_cache_rules', {
        mountId: mountId ?? null,
      });
    }
    const qs = mountId ? `?mount_id=${encodeURIComponent(mountId)}` : '';
    return httpJson<FolderCacheRule[]>(`/api/v1/cache/folder-rules${qs}`);
  },

  async getEffectiveFolderCacheRule(
    mountId: string,
    folderPath: string,
  ): Promise<EffectiveFolderCacheRule | null> {
    if (isTauriRuntime()) {
      return invoke<EffectiveFolderCacheRule | null>('get_effective_folder_cache_rule', {
        mountId,
        folderPath,
      });
    }
    const qs = new URLSearchParams({ mount_id: mountId, folder_path: folderPath });
    return httpJson<EffectiveFolderCacheRule | null>(
      `/api/v1/cache/folder-rules/effective?${qs.toString()}`,
    );
  },

  async upsertFolderCacheRule(rule: FolderCacheRule): Promise<FolderCacheRule> {
    if (isTauriRuntime()) {
      return invoke<FolderCacheRule>('upsert_folder_cache_rule', { rule });
    }
    return httpJson<FolderCacheRule>('/api/v1/cache/folder-rules', {
      method: 'PUT',
      body: JSON.stringify(rule),
    });
  },

  async deleteFolderCacheRule(mountId: string, folderPath: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('delete_folder_cache_rule', { mountId, folderPath });
      return;
    }
    const qs = new URLSearchParams({ mount_id: mountId, folder_path: folderPath });
    await httpJson(`/api/v1/cache/folder-rules?${qs.toString()}`, { method: 'DELETE' });
  },

  async listFolderTtlRules(mountId?: string): Promise<FolderTtlRule[]> {
    if (isTauriRuntime()) {
      return invoke<FolderTtlRule[]>('list_folder_ttl_rules', {
        mountId: mountId ?? null,
      });
    }
    const qs = mountId ? `?mount_id=${encodeURIComponent(mountId)}` : '';
    return httpJson<FolderTtlRule[]>(`/api/v1/meta/folder-ttl${qs}`);
  },

  async upsertFolderTtlRule(rule: FolderTtlRule): Promise<FolderTtlRule> {
    if (isTauriRuntime()) {
      return invoke<FolderTtlRule>('upsert_folder_ttl_rule', { rule });
    }
    return httpJson<FolderTtlRule>('/api/v1/meta/folder-ttl', {
      method: 'PUT',
      body: JSON.stringify(rule),
    });
  },

  async deleteFolderTtlRule(mountId: string, folderPath: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('delete_folder_ttl_rule', { mountId, folderPath });
      return;
    }
    const qs = new URLSearchParams({ mount_id: mountId, folder_path: folderPath });
    await httpJson(`/api/v1/meta/folder-ttl?${qs.toString()}`, { method: 'DELETE' });
  },

  async expireMetaCache(mountId: string, folderPath?: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('expire_meta_cache', { mountId, folderPath: folderPath ?? null });
      return;
    }
    await httpJson('/api/v1/meta/expire', {
      method: 'POST',
      body: JSON.stringify({ mount_id: mountId, folder_path: folderPath ?? null }),
    });
  },

  async vacuumMetaDb(): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('vacuum_meta_db');
      return;
    }
    await httpJson('/api/v1/meta/vacuum', { method: 'POST' });
  },

  async listPrefetchHints(): Promise<ActivePrefetchHint[]> {
    if (isTauriRuntime()) {
      return invoke<ActivePrefetchHint[]>('list_prefetch_hints');
    }
    return httpJson<ActivePrefetchHint[]>('/api/v1/prefetch');
  },

  async submitPrefetchHint(
    mountId: string,
    path: string,
    ranges: ByteRange[],
    ttlSecs: number,
  ): Promise<PrefetchHintReply> {
    if (isTauriRuntime()) {
      return invoke<PrefetchHintReply>('submit_prefetch_hint', {
        mountId,
        path,
        ranges,
        ttlSecs,
      });
    }
    return httpJson<PrefetchHintReply>('/api/v1/prefetch', {
      method: 'POST',
      body: JSON.stringify({
        mount_id: mountId,
        path,
        ranges,
        ttl_secs: ttlSecs,
      }),
    });
  },

  async cancelPrefetchHint(hintId: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('cancel_prefetch_hint', { hintId });
      return;
    }
    await httpJson(`/api/v1/prefetch/${encodeURIComponent(hintId)}`, { method: 'DELETE' });
  },

  async probeOsMountBackends(): Promise<BackendProbe[]> {
    if (isTauriRuntime()) {
      return invoke<BackendProbe[]>('probe_os_mount_backends');
    }
    return httpJson<BackendProbe[]>('/api/v1/os-mounts/backends');
  },

  async listOsMounts(): Promise<OsMountSession[]> {
    if (isTauriRuntime()) {
      return invoke<OsMountSession[]>('list_os_mounts');
    }
    return httpJson<OsMountSession[]>('/api/v1/os-mounts');
  },

  async mountToLocal(req: CreateOsMountRequest): Promise<OsMountSession> {
    if (isTauriRuntime()) {
      return invoke<OsMountSession>('mount_to_local', { req });
    }
    return httpJson<OsMountSession>('/api/v1/os-mounts', {
      method: 'POST',
      body: JSON.stringify(req),
    });
  },

  async unmountLocal(id: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('unmount_local', { id });
      return;
    }
    await httpJson(`/api/v1/os-mounts/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },

  async openInFinder(path: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('open_in_finder', { path });
    }
  },

  async consumePendingUiState(): Promise<PendingUiSnapshot | null> {
    if (isTauriRuntime()) {
      return invoke<PendingUiSnapshot>('consume_pending_ui_state');
    }
    return null;
  },

  async clearMountAlerts(mountId: string): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('clear_mount_alerts', { mountId });
    }
  },

  async quitApplication(): Promise<void> {
    if (isTauriRuntime()) {
      await invoke('quit_application');
    }
  },
};

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  const idx = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
  const val = bytes / 1024 ** idx;
  return `${val.toFixed(idx === 0 ? 0 : 2)} ${units[idx]}`;
}

export function formatSpeed(bps?: number): string {
  if (!bps || !Number.isFinite(bps) || bps <= 0) return '--';
  return `${formatBytes(bps)}/s`;
}

export function formatEta(secs?: number | null): string {
  if (secs == null || !Number.isFinite(secs) || secs < 0) return '--';
  const s = Math.ceil(secs);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const remS = s % 60;
  if (m < 60) return `${m}m ${String(remS).padStart(2, '0')}s`;
  const h = Math.floor(m / 60);
  const remM = m % 60;
  return `${h}h ${String(remM).padStart(2, '0')}m`;
}

/** 将运行时长（秒）格式化为易读的中文时长 */
export function formatDuration(totalSecs: number): string {
  if (!Number.isFinite(totalSecs) || totalSecs < 0) return '刚启动';
  const s = Math.floor(totalSecs);
  if (s < 60) return `${s} 秒`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} 分 ${s % 60} 秒`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h} 小时 ${m % 60} 分`;
  const d = Math.floor(h / 24);
  return `${d} 天 ${h % 24} 小时`;
}

export function buildStreamUrl(httpEndpoint: string, mountId: string, virtualPath: string): string {
  const base = httpEndpoint.replace(/\/$/, '');
  const cleanPath = virtualPath
    .replace(/^\/+/, '')
    .split('/')
    .map((seg) => encodeURIComponent(seg))
    .join('/');
  return `${base}/stream/${encodeURIComponent(mountId)}/${cleanPath}`;
}
