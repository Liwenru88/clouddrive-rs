import { useEffect, useState } from 'react';
import {
  AlertTriangle,
  CheckCircle2,
  Clock,
  Database,
  ExternalLink,
  Flame,
  FolderOpen,
  Gauge,
  HardDrive,
  Monitor,
  Moon,
  Pause,
  Play,
  Plus,
  Power,
  RefreshCw,
  RotateCcw,
  Save,
  ShieldCheck,
  SlidersHorizontal,
  Sparkles,
  Square,
  Sun,
  Trash2,
  Wrench,
  Zap,
} from 'lucide-react';
import { apiClient, formatBytes, formatSpeed, isTauriRuntime } from '../lib/api';
import { subscribeVfsEvents } from '../lib/events';
import {
  CACHE_EXTENSION_SUGGESTIONS,
  DISK_CACHE_MAX_PRESETS,
  DOWNLOAD_SPEED_PRESETS,
  EVICTION_STRATEGY_OPTIONS,
  FILE_SIZE_FILTER_PRESETS,
  HOT_DISK_CACHE_PRESETS,
  HOT_SMALL_FILE_PRESETS,
  IGNORED_EXTENSION_SUGGESTIONS,
  MAX_META_ENTRIES_PRESETS,
  META_TTL_PRESETS,
  MIN_FREE_DISK_PRESETS,
  MOUNT_MAX_FILE_PRESETS,
  MOUNT_MEMORY_POOL_PRESETS,
  PERFORMANCE_SCENARIO_PRESETS,
  QUEUE_WATER_PRESETS,
  SOURCE_GRACE_PRESETS,
  STREAM_IDLE_EXPIRE_PRESETS,
  TRANSFER_RETENTION_PRESETS,
  UPLOAD_DELAY_PRESETS,
  UPLOAD_SPEED_PRESETS,
  VIDEO_HEAD_TAIL_PRESETS,
  WARMUP_CONCURRENCY_PRESETS,
  WARMUP_MODE_OPTIONS,
  WARMUP_SCHEDULE_PRESETS,
  WARMUP_SPEED_PRESETS,
} from '../lib/presets';
import type {
  ActivePrefetchHint,
  CachePurgeScope,
  ExtensionFilterMode,
  FinderQuickActionStatus,
  FinderUploadMode,
  FolderCacheRule,
  FolderTtlRule,
  MountConfig,
  RuntimeStatus,
  SystemPerformanceSettings,
  ThemeMode,
  UiPreferences,
  WarmupJobSnapshot,
  WarmupJobStatus,
  WarmupMode,
  WarmupProfile,
  WarmupSchedule,
} from '../lib/types';
import { CloudFolderPickerModal } from '../components/business/CloudFolderPickerModal';
import { MountConfigEditor } from '../components/business/MountConfigDrawer';
import { ConfirmDialog, Modal } from '../components/ui/Modal';
import { PresetPillGroup } from '../components/ui/PresetPillGroup';
import { SegmentedControl } from '../components/ui/SegmentedControl';
import { TagChipsSelector } from '../components/ui/TagChipsSelector';
import { ToggleSwitch } from '../components/ui/ToggleSwitch';
import { useToast } from '../components/ui/Toast';

export type SettingsSection = 'presets' | 'zero_disk' | 'cache' | 'per_drive' | 'system';

interface SettingsPageProps {
  mounts: MountConfig[];
  preferences: UiPreferences;
  initialSection?: SettingsSection | null;
  onConsumeInitialSection?: () => void;
  onUpdatePreferences: (next: UiPreferences) => void;
  onMountsChanged: () => Promise<void> | void;
}

const SECTION_NAV: Array<{
  key: SettingsSection;
  label: string;
  desc: string;
  icon: React.ComponentType<{ className?: string }>;
}> = [
  { key: 'presets', label: '快捷预设与限速', desc: '场景预设与上下行带宽', icon: Gauge },
  { key: 'zero_disk', label: '零落盘与访达集成', desc: '内存红线与右键直传', icon: Sparkles },
  { key: 'cache', label: '缓存池与目录规则', desc: 'L1/L2 缓存与目录策略', icon: Database },
  { key: 'per_drive', label: '单云盘高级调优', desc: '自适应读长与双代理', icon: SlidersHorizontal },
  { key: 'system', label: '系统维护与外观', desc: '主题、下载目录与保护', icon: Wrench },
];

export function SettingsPage({
  mounts,
  preferences,
  initialSection,
  onConsumeInitialSection,
  onUpdatePreferences,
  onMountsChanged,
}: SettingsPageProps) {
  const { pushToast } = useToast();
  const [section, setSection] = useState<SettingsSection>(initialSection ?? 'zero_disk');
  const [perf, setPerf] = useState<SystemPerformanceSettings | null>(null);
  const [savedCacheDir, setSavedCacheDir] = useState<string>('');
  const [dirty, setDirty] = useState(false);
  const [savingPerf, setSavingPerf] = useState(false);

  const [status, setStatus] = useState<RuntimeStatus | null>(null);
  const [finderStatus, setFinderStatus] = useState<FinderQuickActionStatus | null>(null);
  const [finderBusy, setFinderBusy] = useState(false);

  const [cacheRules, setCacheRules] = useState<FolderCacheRule[]>([]);
  const [ttlRules, setTtlRules] = useState<FolderTtlRule[]>([]);
  const [hints, setHints] = useState<ActivePrefetchHint[]>([]);
  const [warmupProfiles, setWarmupProfiles] = useState<WarmupProfile[]>([]);
  const [warmupJobs, setWarmupJobs] = useState<WarmupJobSnapshot[]>([]);
  const [selectedMountId, setSelectedMountId] = useState('');

  // 弹窗状态
  const [finderDirPickerOpen, setFinderDirPickerOpen] = useState(false);
  const [purgeScope, setPurgeScope] = useState<CachePurgeScope | null>(null);
  const [purging, setPurging] = useState(false);
  const [cacheDirSwitchTarget, setCacheDirSwitchTarget] =
    useState<SystemPerformanceSettings | null>(null);
  const [quitConfirm, setQuitConfirm] = useState(false);

  // 新增影视库预热目录弹窗
  const [warmupModalOpen, setWarmupModalOpen] = useState(false);
  const [warmupFolderPicker, setWarmupFolderPicker] = useState(false);
  const [wpMountId, setWpMountId] = useState('');
  const [wpPath, setWpPath] = useState('/');
  const [wpMode, setWpMode] = useState<WarmupMode>('media_hot');
  const [wpSchedule, setWpSchedule] = useState<WarmupSchedule>('daily');
  const [wpPinTtl, setWpPinTtl] = useState(true);
  const [wpRunNow, setWpRunNow] = useState(true);
  const [wpSaving, setWpSaving] = useState(false);

  // 新增目录缓存规则弹窗
  const [cacheRuleModalOpen, setCacheRuleModalOpen] = useState(false);
  const [cacheRuleFolderPicker, setCacheRuleFolderPicker] = useState(false);
  const [crMountId, setCrMountId] = useState('');
  const [crPath, setCrPath] = useState('/');
  const [crEnabled, setCrEnabled] = useState(true);
  const [crExtMode, setCrExtMode] = useState<ExtensionFilterMode>('include');
  const [crExts, setCrExts] = useState<string[]>(['mp4', 'mkv']);
  const [crMinSize, setCrMinSize] = useState(0);
  const [crMaxSize, setCrMaxSize] = useState(0);

  // 新增目录 TTL 规则弹窗
  const [ttlRuleModalOpen, setTtlRuleModalOpen] = useState(false);
  const [ttlRuleFolderPicker, setTtlRuleFolderPicker] = useState(false);
  const [trMountId, setTrMountId] = useState('');
  const [trPath, setTrPath] = useState('/');
  const [trSecs, setTrSecs] = useState(0);

  useEffect(() => {
    if (initialSection) {
      setSection(initialSection);
      onConsumeInitialSection?.();
    }
  }, [initialSection, onConsumeInitialSection]);

  const loadAll = async () => {
    try {
      const [perfSettings, quickAction, st, cRules, tRules, pHints, wProfiles, wJobs] =
        await Promise.all([
          apiClient.getPerformanceSettings(),
          apiClient.getFinderQuickActionStatus(),
          apiClient.getStatus(),
          apiClient.listFolderCacheRules(),
          apiClient.listFolderTtlRules(),
          apiClient.listPrefetchHints(),
          apiClient.listWarmupProfiles(),
          apiClient.listWarmupJobs(),
        ]);
      setPerf(perfSettings);
      setSavedCacheDir((perfSettings.disk_cache_dir ?? '').trim());
      setDirty(false);
      setFinderStatus(quickAction);
      setStatus(st);
      setCacheRules(cRules);
      setTtlRules(tRules);
      setHints(pHints);
      setWarmupProfiles(wProfiles);
      setWarmupJobs(wJobs);
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '加载系统设置失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  useEffect(() => {
    void loadAll();
    // 监听菜单栏勾选变更、预热实时进度与缓存事件，保持双向实时同步
    return subscribeVfsEvents((ev) => {
      if (ev.type === 'settings_updated') {
        void Promise.all([apiClient.getPerformanceSettings(), apiClient.getStatus()]).then(
          ([latest, st]) => {
            setPerf(latest);
            setSavedCacheDir((latest.disk_cache_dir ?? '').trim());
            setStatus(st);
            setDirty(false);
          },
        );
      } else if (ev.type === 'warmup_updated') {
        setWarmupJobs((prev) => {
          const idx = prev.findIndex((j) => j.id === ev.job.id);
          if (idx === -1) return [ev.job, ...prev].slice(0, 30);
          const next = [...prev];
          next[idx] = ev.job;
          return next;
        });
        if (
          ev.job.status === 'completed' ||
          ev.job.status === 'failed' ||
          ev.job.status === 'cancelled'
        ) {
          void Promise.all([apiClient.getStatus(), apiClient.listWarmupProfiles()]).then(
            ([st, profiles]) => {
              setStatus(st);
              setWarmupProfiles(profiles);
            },
          );
        }
      } else if (ev.type === 'cache_purged' || ev.type === 'disk_space_low') {
        void apiClient.getStatus().then(setStatus);
      }
    });
  }, []);

  useEffect(() => {
    if (mounts.length > 0) {
      if (!selectedMountId) setSelectedMountId(mounts[0].id);
      if (!crMountId) setCrMountId(mounts[0].id);
      if (!trMountId) setTrMountId(mounts[0].id);
      if (!wpMountId) setWpMountId(mounts[0].id);
    }
  }, [mounts, selectedMountId, crMountId, trMountId, wpMountId]);

  const updatePerfDraft = (patch: Partial<SystemPerformanceSettings>) => {
    setPerf((prev) => {
      if (!prev) return prev;
      const next = { ...prev, ...patch };
      // 保障总缓冲池始终不小于单文件红线
      if (next.mount_upload_memory_pool_bytes < next.mount_upload_max_file_bytes) {
        next.mount_upload_memory_pool_bytes = next.mount_upload_max_file_bytes;
      }
      return next;
    });
    setDirty(true);
  };

  const executeSavePerf = async (
    target: SystemPerformanceSettings,
    isCacheDirSwitch: boolean,
  ) => {
    setSavingPerf(true);
    try {
      const normalized: SystemPerformanceSettings = {
        ...target,
        disk_cache_dir: target.disk_cache_dir?.trim() ? target.disk_cache_dir.trim() : null,
        mount_upload_memory_pool_bytes: Math.max(
          target.mount_upload_max_file_bytes,
          target.mount_upload_memory_pool_bytes,
        ),
      };
      const updated = await apiClient.updatePerformanceSettings(normalized);
      setPerf(updated);
      setSavedCacheDir((updated.disk_cache_dir ?? '').trim());
      setDirty(false);
      setCacheDirSwitchTarget(null);
      const [quickSt, runtimeSt] = await Promise.all([
        apiClient.getFinderQuickActionStatus(),
        apiClient.getStatus(),
      ]);
      setFinderStatus(quickSt);
      setStatus(runtimeSt);
      pushToast({
        kind: 'success',
        title: isCacheDirSwitch
          ? '已切换磁盘缓存目录并清空旧缓存'
          : '全局策略已保存并即时热生效',
        description: isCacheDirSwitch
          ? `当前生效目录：${runtimeSt.cache.active_cache_dir || updated.disk_cache_dir || '默认目录'}`
          : undefined,
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: isCacheDirSwitch ? '切换磁盘缓存目录失败' : '保存全局设置失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setSavingPerf(false);
    }
  };

  const handleSavePerf = async (override?: SystemPerformanceSettings) => {
    const target = override ?? perf;
    if (!target) return;
    const nextCacheDir = (target.disk_cache_dir ?? '').trim();
    const cacheDirChanged = nextCacheDir !== savedCacheDir;
    if (cacheDirChanged && !override) {
      setCacheDirSwitchTarget(target);
      return;
    }
    await executeSavePerf(target, cacheDirChanged);
  };

  const handlePickCacheDir = async () => {
    try {
      const picked = await apiClient.pickLocalPaths(true);
      if (picked.length > 0) {
        updatePerfDraft({ disk_cache_dir: picked[0] });
      }
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '打开文件夹选择器失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handleApplyScenario = (patch: Partial<SystemPerformanceSettings>, title: string) => {
    if (!perf) return;
    const next = { ...perf, ...patch };
    setPerf(next);
    void handleSavePerf(next).then(() => {
      pushToast({
        kind: 'success',
        title: `已切换至「${title}」场景预设`,
        description: '所有相关限速、并发与磁盘缓存策略已热更新生效',
      });
    });
  };

  const handleInstallFinder = async () => {
    setFinderBusy(true);
    try {
      const st = await apiClient.installFinderQuickAction();
      setFinderStatus(st);
      pushToast({
        kind: 'success',
        title: `已安装访达右键菜单「${st.service_name}」`,
        description: '在访达选中任意文件或文件夹 → 右键「快速操作」即可零落盘流式上传',
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '安装访达右键菜单失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setFinderBusy(false);
    }
  };

  const handleUninstallFinder = async () => {
    setFinderBusy(true);
    try {
      const st = await apiClient.uninstallFinderQuickAction();
      setFinderStatus(st);
      pushToast({ kind: 'info', title: '已卸载访达右键菜单并刷新服务缓存' });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '卸载失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setFinderBusy(false);
    }
  };

  const handlePurgeCache = async () => {
    if (!purgeScope) return;
    setPurging(true);
    try {
      const res = await apiClient.purgeCache(purgeScope);
      const label =
        purgeScope === 'stream_only'
          ? '已清理正片滑动缓存（媒体热区完好保留）'
          : purgeScope === 'hot_only'
            ? '已重置 L2-Hot 媒体热区'
            : '已清空全部缓存并中止预读';
      setPurgeScope(null);
      pushToast({
        kind: 'success',
        title: label,
        description: `共释放 ${formatBytes(res.reclaimed_bytes)}`,
      });
      await loadAll();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '清理缓存失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setPurging(false);
    }
  };

  const handleSaveWarmupProfile = async () => {
    if (!wpMountId) return;
    setWpSaving(true);
    try {
      const profile = await apiClient.upsertWarmupProfile({
        mount_id: wpMountId,
        folder_path: wpPath || '/',
        mode: wpMode,
        schedule: wpSchedule,
        pin_meta_ttl_zero: wpPinTtl,
        enabled: true,
      });
      setWarmupModalOpen(false);
      if (wpRunNow) {
        await apiClient.startWarmup({ profile_id: profile.id });
        pushToast({
          kind: 'success',
          title: `已添加预热目录并立即启动：${profile.folder_path}`,
          description: '前台播放影片时会自动让路，静音 5 秒后自动断点恢复',
        });
      } else {
        pushToast({ kind: 'success', title: `已保存影视库预热配置：${profile.folder_path}` });
      }
      await loadAll();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '保存预热配置失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setWpSaving(false);
    }
  };

  const handleRunWarmupProfile = async (profile: WarmupProfile) => {
    try {
      await apiClient.startWarmup({ profile_id: profile.id });
      pushToast({
        kind: 'success',
        title: `已启动预热：${profile.folder_path}`,
        description: '已缓存的目录、海报与视频首尾将自动跳过，不重复消耗流量',
      });
      await loadAll();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '启动预热失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handleDeleteWarmupProfile = async (id: string) => {
    try {
      await apiClient.deleteWarmupProfile(id);
      pushToast({ kind: 'info', title: '已移除影视库预热目录配置' });
      await loadAll();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '移除失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const renderWarmupStatusBadge = (st: WarmupJobStatus) => {
    switch (st) {
      case 'running':
        return (
          <span className="inline-flex items-center gap-1 rounded-full bg-sky-500/15 px-2 py-0.5 text-[10px] font-semibold text-sky-400">
            <span className="h-1.5 w-1.5 animate-pulse rounded-full bg-sky-400" />
            预热中
          </span>
        );
      case 'yielded_for_playback':
        return (
          <span className="inline-flex items-center gap-1 rounded-full bg-amber-500/15 px-2 py-0.5 text-[10px] font-semibold text-amber-400">
            <span className="h-1.5 w-1.5 animate-pulse rounded-full bg-amber-400" />
            观影让路中（前台播放优先）
          </span>
        );
      case 'paused':
        return (
          <span className="rounded-full bg-elevated px-2 py-0.5 text-[10px] font-medium text-ink-secondary">
            已暂停
          </span>
        );
      case 'completed':
        return (
          <span className="rounded-full bg-emerald-500/15 px-2 py-0.5 text-[10px] font-semibold text-emerald-400">
            已完成
          </span>
        );
      case 'cancelled':
        return (
          <span className="rounded-full bg-elevated px-2 py-0.5 text-[10px] text-ink-muted">
            已取消
          </span>
        );
      case 'failed':
        return (
          <span className="rounded-full bg-rose-500/15 px-2 py-0.5 text-[10px] font-semibold text-rose-400">
            执行失败
          </span>
        );
      default:
        return (
          <span className="rounded-full bg-elevated px-2 py-0.5 text-[10px] text-ink-muted">
            排队中
          </span>
        );
    }
  };

  const handleVacuum = async () => {
    try {
      await apiClient.vacuumMetaDb();
      pushToast({ kind: 'success', title: 'SQLite 元数据与索引库碎片整理 (VACUUM) 完成' });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: 'VACUUM 整理失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handleSaveCacheRule = async () => {
    if (!crMountId) return;
    try {
      await apiClient.upsertFolderCacheRule({
        mount_id: crMountId,
        folder_path: crPath || '/',
        enabled: crEnabled,
        min_file_size_bytes: crMinSize,
        max_file_size_bytes: crMaxSize,
        extension_filter_mode: crExtMode,
        extensions: crExts,
        updated_at: new Date().toISOString(),
      });
      setCacheRuleModalOpen(false);
      pushToast({ kind: 'success', title: `已保存目录磁盘缓存规则：${crPath}` });
      await loadAll();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '保存目录缓存规则失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handleSaveTtlRule = async () => {
    if (!trMountId) return;
    try {
      await apiClient.upsertFolderTtlRule({
        mount_id: trMountId,
        folder_path: trPath || '/',
        dir_cache_ttl_secs: trSecs,
        updated_at: new Date().toISOString(),
      });
      setTtlRuleModalOpen(false);
      pushToast({ kind: 'success', title: `已保存目录刷新周期规则：${trPath}` });
      await loadAll();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '保存目录 TTL 规则失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handlePickDownloadDir = async () => {
    const picked = await apiClient.pickLocalPaths(true);
    if (picked.length > 0) {
      onUpdatePreferences({ ...preferences, defaultDownloadDir: picked[0] });
      pushToast({ kind: 'success', title: '已更新默认并行下载目录', description: picked[0] });
    }
  };

  const mountName = (id: string) => mounts.find((m) => m.id === id)?.name ?? id.slice(0, 8);
  const selectedMount = mounts.find((m) => m.id === selectedMountId) ?? mounts[0] ?? null;

  const hotCapBytes = perf?.hot_disk_cache_max_bytes ?? 2 * 1024 * 1024 * 1024;
  const hotUsedBytes = status?.cache.hot_disk_bytes ?? 0;
  const hotUsedPct =
    hotCapBytes > 0 ? Math.min(100, Math.round((hotUsedBytes / hotCapBytes) * 100)) : 0;

  const streamCapBytes = perf?.disk_cache_max_bytes ?? 6 * 1024 * 1024 * 1024;
  const streamUsedBytes = status?.cache.stream_disk_bytes ?? 0;
  const streamUsedPct =
    streamCapBytes > 0 ? Math.min(100, Math.round((streamUsedBytes / streamCapBytes) * 100)) : 0;

  const modeLabel = (m: WarmupMode) =>
    WARMUP_MODE_OPTIONS.find((o) => o.value === m)?.title ?? m;
  const scheduleLabel = (s: WarmupSchedule) =>
    WARMUP_SCHEDULE_PRESETS.find((o) => o.value === s)?.label ?? s;

  return (
    <div className="flex flex-col gap-5 lg:flex-row">
      {/* 左侧二级分组导航 */}
      <aside className="w-full shrink-0 space-y-1 lg:w-56">
        <div className="mb-3 px-2">
          <h1 className="text-xl font-semibold tracking-tight text-ink-primary">缓存与设置</h1>
          <p className="mt-0.5 text-[11px] text-ink-muted">所有参数枚举挡位化 · 即时热生效</p>
        </div>

        <div className="flex flex-row gap-1 overflow-x-auto pb-1 lg:flex-col lg:overflow-visible">
          {SECTION_NAV.map(({ key, label, desc, icon: Icon }) => {
            const active = section === key;
            return (
              <button
                key={key}
                type="button"
                onClick={() => setSection(key)}
                className={`flex shrink-0 items-start gap-2.5 rounded-xl px-3 py-2.5 text-left transition-colors lg:w-full ${
                  active
                    ? 'bg-sky-500/15 text-sky-400 ring-1 ring-sky-400/30'
                    : 'text-ink-secondary hover:bg-surface hover:text-ink-primary'
                }`}
              >
                <Icon className="mt-0.5 h-4 w-4 shrink-0" />
                <div className="min-w-0">
                  <div className="text-xs font-semibold">{label}</div>
                  <div className="hidden text-[10px] text-ink-muted lg:block">{desc}</div>
                </div>
              </button>
            );
          })}
        </div>
      </aside>

      {/* 右侧主配置面板 */}
      <div className="min-w-0 flex-1 space-y-5">
        {/* ==================== 1. 快捷预设与限速 ==================== */}
        {section === 'presets' && perf && (
          <div className="space-y-5">
            <div>
              <h2 className="text-lg font-semibold text-ink-primary">快捷预设与限速</h2>
              <p className="mt-0.5 text-xs text-ink-muted">
                一键套用常用性能组合，或按需点选上下行带宽与上传并发挡位
              </p>
            </div>

            {/* 3 套场景预设卡 */}
            <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
              {PERFORMANCE_SCENARIO_PRESETS.map((preset) => {
                const isMatched =
                  perf.max_process_tasks === preset.patch.max_process_tasks &&
                  perf.max_download_speed_kbps === preset.patch.max_download_speed_kbps &&
                  perf.disk_cache_max_bytes === preset.patch.disk_cache_max_bytes;
                return (
                  <button
                    key={preset.id}
                    type="button"
                    onClick={() => handleApplyScenario(preset.patch, preset.title)}
                    className={`flex flex-col justify-between rounded-2xl border p-4 text-left transition-all ${
                      isMatched
                        ? 'border-sky-400/70 bg-sky-500/12 ring-1 ring-sky-400/30'
                        : 'border-border-main bg-surface hover:border-border-strong'
                    }`}
                  >
                    <div>
                      <div className="flex items-center justify-between gap-2">
                        <span className="inline-flex items-center gap-1.5 text-sm font-semibold text-ink-primary">
                          <Zap className="h-3.5 w-3.5 text-sky-400" />
                          {preset.title}
                        </span>
                        {preset.badge && (
                          <span className="rounded bg-sky-500/20 px-1.5 py-0.5 text-[10px] font-medium text-sky-400">
                            {preset.badge}
                          </span>
                        )}
                      </div>
                      <p className="mt-1.5 text-[11px] leading-relaxed text-ink-muted">
                        {preset.description}
                      </p>
                    </div>
                    <div className="mt-3 flex flex-wrap gap-1">
                      {preset.highlights.map((h) => (
                        <span
                          key={h}
                          className="rounded-md bg-subtle px-1.5 py-0.5 text-[10px] text-ink-secondary"
                        >
                          {h}
                        </span>
                      ))}
                    </div>
                  </button>
                );
              })}
            </div>

            {/* 带宽限速 */}
            <section className="space-y-5 rounded-2xl border border-border-main bg-surface p-5">
              <div className="text-sm font-semibold text-ink-primary">全局上下行带宽限速</div>

              <PresetPillGroup
                label="全局下载限速"
                description="限制所有云盘分块读取与多线程下载的总下行速率，避免看视频时挤占其他设备带宽。"
                value={perf.max_download_speed_kbps}
                options={DOWNLOAD_SPEED_PRESETS}
                onChange={(v) => updatePerfDraft({ max_download_speed_kbps: v })}
                customUnit="MB/s（0 = 不限速）"
                unitFactor={1024}
                min={0}
              />

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="全局上传限速"
                  description="限制所有上传任务的峰值上行带宽，防止打满家庭宽带上行导致网页卡顿。"
                  value={perf.max_upload_speed_kbps}
                  options={UPLOAD_SPEED_PRESETS}
                  onChange={(v) => updatePerfDraft({ max_upload_speed_kbps: v })}
                  customUnit="MB/s（0 = 不限速）"
                  unitFactor={1024}
                  min={0}
                />
              </div>
            </section>

            {/* 两阶段并发与跨云省流 */}
            <section className="space-y-4 rounded-2xl border border-border-main bg-surface p-5">
              <div className="text-sm font-semibold text-ink-primary">上传管线并发与跨云复制</div>

              <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
                <div className="space-y-2 rounded-xl border border-border-main bg-subtle/50 p-3.5">
                  <div className="flex items-center justify-between text-xs">
                    <span className="font-medium text-ink-primary">Stage 1 · 哈希与秒传预处理并发</span>
                    <span className="font-mono font-semibold text-sky-400">
                      {perf.max_preprocess_tasks} 任务
                    </span>
                  </div>
                  <input
                    type="range"
                    min={1}
                    max={8}
                    value={perf.max_preprocess_tasks}
                    onChange={(e) =>
                      updatePerfDraft({ max_preprocess_tasks: Number(e.target.value) })
                    }
                    className="w-full accent-sky-400"
                  />
                  <div className="text-[11px] text-ink-muted">
                    同时计算文件指纹并检测网盘秒传的通道数（推荐 2）
                  </div>
                </div>

                <div className="space-y-2 rounded-xl border border-border-main bg-subtle/50 p-3.5">
                  <div className="flex items-center justify-between text-xs">
                    <span className="font-medium text-ink-primary">Stage 2 · 网络分片上传并发</span>
                    <span className="font-mono font-semibold text-sky-400">
                      {perf.max_process_tasks} 任务
                    </span>
                  </div>
                  <input
                    type="range"
                    min={1}
                    max={8}
                    value={perf.max_process_tasks}
                    onChange={(e) =>
                      updatePerfDraft({ max_process_tasks: Number(e.target.value) })
                    }
                    className="w-full accent-sky-400"
                  />
                  <div className="text-[11px] text-ink-muted">
                    同时向云端 OSS 上传分片的并发文件数（推荐 3）
                  </div>
                </div>
              </div>

              <div className="rounded-xl border border-border-main bg-subtle/50 p-4">
                <ToggleSwitch
                  checked={perf.use_temp_file_for_cross_cloud_copy}
                  onChange={(v) => updatePerfDraft({ use_temp_file_for_cross_cloud_copy: v })}
                  label="跨云复制启用本地中转复用（CopySpool 省 50% 流量）"
                  description="开启后跨云复制仅需从源盘下载一次，复用文件计算摘要尝试目标盘秒传并完成分片上传。"
                />
              </div>
            </section>
          </div>
        )}

        {/* ==================== 2. 零落盘上传与访达集成 ==================== */}
        {section === 'zero_disk' && perf && (
          <div className="space-y-5">
            <div>
              <h2 className="text-lg font-semibold text-ink-primary">零落盘上传与访达集成</h2>
              <p className="mt-0.5 text-xs text-ink-muted">
                配置挂载盘纯内存红线与 macOS 访达右键快捷流式上传，所有参数即时热生效
              </p>
            </div>

            {/* 挂载盘纯内存红线 */}
            <section className="space-y-5 rounded-2xl border border-border-main bg-surface p-5">
              <div className="text-sm font-semibold text-ink-primary">挂载盘纯内存上传红线</div>

              <PresetPillGroup
                label="单文件内存上限"
                description="超过此大小的访达拖拽写入将被立即拦截并释放内存，引导改用软件拖放或访达右键零落盘流式上传。"
                value={perf.mount_upload_max_file_bytes}
                options={MOUNT_MAX_FILE_PRESETS}
                onChange={(v) => updatePerfDraft({ mount_upload_max_file_bytes: v })}
                customUnit="MiB"
                unitFactor={1024 * 1024}
                min={1}
                max={4096}
              />

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="总内存上传缓冲池"
                  description="多个文件并发写入挂载盘时允许占用的峰值内存总和（自动不低于单文件上限）。"
                  value={perf.mount_upload_memory_pool_bytes}
                  options={MOUNT_MEMORY_POOL_PRESETS}
                  onChange={(v) => updatePerfDraft({ mount_upload_memory_pool_bytes: v })}
                  customUnit="MiB"
                  unitFactor={1024 * 1024}
                  min={64}
                  max={16384}
                />
              </div>
            </section>

            {/* 访达右键菜单集成 */}
            <section className="space-y-4 rounded-2xl border border-border-main bg-surface p-5">
              <div className="flex flex-wrap items-center justify-between gap-3">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-sm font-semibold text-ink-primary">
                    访达右键菜单集成（macOS Quick Action）
                  </span>
                  {finderStatus && (
                    <span
                      className={`inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[11px] font-medium ${
                        finderStatus.installed
                          ? 'bg-emerald-500/15 text-emerald-400'
                          : 'bg-elevated text-ink-muted'
                      }`}
                    >
                      {finderStatus.installed && <CheckCircle2 className="h-3 w-3" />}
                      {finderStatus.installed
                        ? '已安装 · 免辅助权限'
                        : finderStatus.supported
                          ? '未安装'
                          : '仅支持 macOS'}
                    </span>
                  )}
                </div>

                {finderStatus?.supported && (
                  <div className="flex items-center gap-2">
                    <button
                      type="button"
                      disabled={finderBusy}
                      onClick={() => void handleInstallFinder()}
                      className="rounded-lg bg-emerald-500 px-3 py-1.5 text-xs font-semibold text-slate-950 hover:bg-emerald-400 disabled:opacity-40"
                    >
                      {finderStatus.installed ? '刷新菜单' : '一键安装访达右键'}
                    </button>
                    {finderStatus.installed && (
                      <button
                        type="button"
                        disabled={finderBusy}
                        onClick={() => void handleUninstallFinder()}
                        className="rounded-lg border border-rose-500/35 px-3 py-1.5 text-xs text-rose-400 hover:bg-rose-500/10 disabled:opacity-40"
                      >
                        卸载
                      </button>
                    )}
                  </div>
                )}
              </div>

              <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border-main pt-4">
                <div>
                  <div className="text-xs font-medium text-ink-primary">右键触发行为</div>
                  <div className="mt-0.5 text-[11px] text-ink-muted">
                    在访达选中任意文件或文件夹右键「快速操作 → 上传到 SkyDock」后的响应方式
                  </div>
                </div>
                <SegmentedControl<FinderUploadMode>
                  value={perf.finder_upload_mode}
                  onChange={(v) => updatePerfDraft({ finder_upload_mode: v })}
                  options={[
                    { value: 'direct', label: '静默直传默认目录' },
                    { value: 'ask_window', label: '唤起窗口选择目录' },
                  ]}
                />
              </div>

              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <label className="space-y-1">
                  <span className="text-xs font-medium text-ink-primary">默认目标云盘</span>
                  <select
                    value={perf.finder_default_mount_id ?? ''}
                    onChange={(e) =>
                      updatePerfDraft({
                        finder_default_mount_id: e.target.value ? e.target.value : null,
                      })
                    }
                    className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary outline-none focus:border-sky-400"
                  >
                    <option value="">自动使用首个已启用云盘</option>
                    {mounts.map((m) => (
                      <option key={m.id} value={m.id}>
                        {m.name} ({m.mount_path})
                      </option>
                    ))}
                  </select>
                </label>

                <div className="space-y-1">
                  <span className="text-xs font-medium text-ink-primary">默认目标目录</span>
                  <div className="flex gap-2">
                    <div className="flex-1 truncate rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary">
                      {perf.finder_default_dir || '/'}
                    </div>
                    <button
                      type="button"
                      disabled={mounts.length === 0}
                      onClick={() => setFinderDirPickerOpen(true)}
                      className="inline-flex shrink-0 items-center gap-1 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs font-medium text-ink-primary hover:border-sky-400/60 disabled:opacity-40"
                    >
                      <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                      浏览选择…
                    </button>
                  </div>
                </div>
              </div>
            </section>

            {/* 忽略扩展名胶囊 */}
            <section className="rounded-2xl border border-border-main bg-surface p-5">
              <TagChipsSelector
                label="自动忽略的临时文件扩展名"
                description="点击胶囊即可开关，避免浏览器未下载完或编辑器临时文件触发无效上传。"
                selected={perf.upload_ignored_extensions}
                suggestions={IGNORED_EXTENSION_SUGGESTIONS}
                onChange={(next) => updatePerfDraft({ upload_ignored_extensions: next })}
              />
            </section>
          </div>
        )}

        {/* ==================== 3. 缓存池与目录规则 ==================== */}
        {section === 'cache' && perf && (
          <div className="space-y-5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <h2 className="text-lg font-semibold text-ink-primary">
                  双池媒体缓存、影视预热与目录规则
                </h2>
                <p className="mt-0.5 text-xs text-ink-muted">
                  L2-Hot 媒体热区与 L2-Stream 正片池物理隔离，4K 连续观影永不冲刷海报、字幕与视频首尾索引
                </p>
              </div>
              <div className="flex flex-wrap items-center gap-2">
                <button
                  type="button"
                  onClick={() => void handleVacuum()}
                  className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-2.5 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary"
                >
                  <Database className="h-3.5 w-3.5 text-sky-400" />
                  整理索引
                </button>
                <button
                  type="button"
                  onClick={() => setPurgeScope('stream_only')}
                  className="inline-flex items-center gap-1.5 rounded-lg border border-sky-500/40 bg-sky-500/10 px-2.5 py-1.5 text-xs font-medium text-sky-400 hover:bg-sky-500/20"
                  title="仅清理正片缓存与内存块，完整保留 L2-Hot 海报与视频首尾"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  清理正片（保留热区）
                </button>
                <button
                  type="button"
                  onClick={() => setPurgeScope('hot_only')}
                  className="inline-flex items-center gap-1.5 rounded-lg border border-amber-500/40 bg-amber-500/10 px-2.5 py-1.5 text-xs font-medium text-amber-400 hover:bg-amber-500/20"
                >
                  重置媒体热区
                </button>
                <button
                  type="button"
                  onClick={() => setPurgeScope('all')}
                  className="inline-flex items-center gap-1.5 rounded-lg border border-rose-500/40 bg-rose-500/10 px-2.5 py-1.5 text-xs font-medium text-rose-400 hover:bg-rose-500/20"
                >
                  清空全部
                </button>
              </div>
            </div>

            {/* 三卡可视化双池容量仪 + 宿主机磁盘守卫 */}
            <section className="grid grid-cols-1 gap-4 rounded-2xl border border-border-main bg-surface p-5 md:grid-cols-3">
              {/* L2-Hot 媒体热区持久化池 */}
              <div className="space-y-2 rounded-xl border border-emerald-500/25 bg-emerald-500/5 p-3.5">
                <div className="flex items-center justify-between gap-2 text-xs">
                  <span className="inline-flex items-center gap-1.5 font-semibold text-emerald-400">
                    <Flame className="h-3.5 w-3.5" />
                    L2-Hot 媒体热区
                  </span>
                  <span className="rounded bg-emerald-500/15 px-1.5 py-0.5 text-[10px] text-emerald-400">
                    受保护
                  </span>
                </div>
                <div className="flex items-baseline justify-between font-mono text-xs tabular-nums">
                  <span className="font-semibold text-ink-primary">
                    {formatBytes(hotUsedBytes)}
                  </span>
                  <span className="text-ink-muted">
                    / {hotCapBytes > 0 ? formatBytes(hotCapBytes) : '已关闭'}
                  </span>
                </div>
                <div className="h-2 w-full overflow-hidden rounded-full bg-elevated">
                  <div
                    className="h-full rounded-full bg-emerald-400 transition-all"
                    style={{ width: `${hotUsedPct}%` }}
                  />
                </div>
                <div className="flex flex-wrap gap-x-2.5 gap-y-0.5 text-[11px] text-ink-muted">
                  <span>视频首尾：{status?.cache.hot_protected_videos ?? 0} 部</span>
                  <span>海报/字幕：{status?.cache.hot_small_files ?? 0} 份</span>
                  <span>命中：{status?.cache.hot_hits ?? 0}</span>
                </div>
              </div>

              {/* L2-Stream 正片滑动池 */}
              <div className="space-y-2 rounded-xl border border-sky-500/25 bg-sky-500/5 p-3.5">
                <div className="flex items-center justify-between gap-2 text-xs">
                  <span className="font-semibold text-sky-400">L2-Stream 正片滑动池</span>
                  <span className="text-[10px] text-ink-muted">可随时回收</span>
                </div>
                <div className="flex items-baseline justify-between font-mono text-xs tabular-nums">
                  <span className="font-semibold text-ink-primary">
                    {formatBytes(streamUsedBytes)}
                  </span>
                  <span className="text-ink-muted">
                    / {streamCapBytes > 0 ? formatBytes(streamCapBytes) : '已关闭'}
                  </span>
                </div>
                <div className="h-2 w-full overflow-hidden rounded-full bg-elevated">
                  <div
                    className="h-full rounded-full bg-sky-400 transition-all"
                    style={{ width: `${streamUsedPct}%` }}
                  />
                </div>
                <div className="flex flex-wrap gap-x-2.5 gap-y-0.5 text-[11px] text-ink-muted">
                  <span>分段：{status?.cache.stream_disk_files ?? 0}</span>
                  <span>命中：{status?.cache.stream_hits ?? 0}</span>
                  <span>已淘汰：{status?.cache.disk_evicted_segments ?? 0}</span>
                </div>
              </div>

              {/* L1 内存池 & 宿主机 SSD 安全守卫 */}
              <div className="space-y-2 rounded-xl border border-border-main bg-subtle/60 p-3.5">
                <div className="flex items-center justify-between text-xs">
                  <span className="font-semibold text-ink-primary">L1 内存与磁盘守卫</span>
                  <span className="font-mono tabular-nums text-sky-400">
                    {status ? formatBytes(status.cache.chunk_memory_bytes) : '--'}
                  </span>
                </div>
                <div className="flex flex-wrap gap-x-2.5 gap-y-0.5 text-[11px] text-ink-muted">
                  <span>热块：{status?.cache.chunk_memory_entries ?? 0}</span>
                  <span>探针：{status?.cache.probe_memory_entries ?? 0}</span>
                  <span>
                    命中率：{status ? `${(status.cache.hit_rate * 100).toFixed(1)}%` : '--'}
                  </span>
                </div>
                <div className="border-t border-border-main pt-2 text-[11px]">
                  {status?.cache.disk_low_space_degraded ? (
                    <span className="inline-flex items-center gap-1 font-medium text-rose-400">
                      <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                      宿主机剩余{' '}
                      {status.cache.host_free_disk_bytes != null
                        ? formatBytes(status.cache.host_free_disk_bytes)
                        : '--'}
                      （已触发降级保护）
                    </span>
                  ) : (
                    <span className="inline-flex items-center gap-1 text-emerald-400">
                      <ShieldCheck className="h-3.5 w-3.5 shrink-0" />
                      宿主机 SSD 剩余：
                      {status?.cache.host_free_disk_bytes != null
                        ? formatBytes(status.cache.host_free_disk_bytes)
                        : '检测中'}
                    </span>
                  )}
                </div>
              </div>

              {hints.length > 0 && (
                <div className="space-y-2 border-t border-border-main pt-3 md:col-span-3">
                  <div className="flex items-center gap-1.5 text-xs font-medium text-amber-400">
                    <Flame className="h-3.5 w-3.5" />
                    当前活跃显式范围预读（{hints.length}）
                  </div>
                  <div className="space-y-1.5">
                    {hints.map((h) => (
                      <div
                        key={h.hint_id}
                        className="flex items-center justify-between rounded-lg border border-border-main bg-subtle px-3 py-1.5 text-xs"
                      >
                        <span className="truncate text-ink-secondary">
                          [{mountName(h.mount_id)}] {h.path} · {h.range_count} 段
                        </span>
                        <button
                          type="button"
                          onClick={() => void apiClient.cancelPrefetchHint(h.hint_id).then(loadAll)}
                          className="shrink-0 text-rose-400 hover:underline"
                        >
                          撤销预读
                        </button>
                      </div>
                    ))}
                  </div>
                </div>
              )}
            </section>

            {/* 本地磁盘缓存存储目录 */}
            <section className="space-y-3 rounded-2xl border border-border-main bg-surface p-5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-2">
                  <HardDrive className="h-4 w-4 text-sky-400" />
                  <span className="text-sm font-semibold text-ink-primary">
                    本地磁盘缓存存储目录
                  </span>
                  <span
                    className={`rounded-full px-2 py-0.5 text-[10px] font-medium ${
                      perf.disk_cache_dir?.trim()
                        ? 'bg-sky-500/15 text-sky-400'
                        : 'bg-elevated text-ink-muted'
                    }`}
                  >
                    {perf.disk_cache_dir?.trim() ? '自定义目录' : '默认目录'}
                  </span>
                  {savedCacheDir &&
                    status?.cache.active_cache_dir &&
                    status.cache.active_cache_dir !== savedCacheDir && (
                      <span className="inline-flex items-center gap-1 rounded-full bg-amber-500/15 px-2 py-0.5 text-[10px] font-medium text-amber-400">
                        <AlertTriangle className="h-3 w-3" />
                        自定义目录暂不可达，已自动回退默认目录
                      </span>
                    )}
                </div>

                <div className="flex flex-wrap items-center gap-2">
                  {isTauriRuntime() && status?.cache.active_cache_dir && (
                    <button
                      type="button"
                      onClick={() => void apiClient.openInFinder(status.cache.active_cache_dir!)}
                      className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-subtle px-2.5 py-1.5 text-xs text-ink-secondary hover:bg-elevated hover:text-ink-primary"
                    >
                      <ExternalLink className="h-3.5 w-3.5 text-sky-400" />
                      访达打开
                    </button>
                  )}
                  {(perf.disk_cache_dir?.trim() || savedCacheDir) && (
                    <button
                      type="button"
                      onClick={() => updatePerfDraft({ disk_cache_dir: null })}
                      className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-subtle px-2.5 py-1.5 text-xs text-ink-secondary hover:bg-elevated hover:text-ink-primary"
                    >
                      <RotateCcw className="h-3.5 w-3.5" />
                      恢复默认
                    </button>
                  )}
                </div>
              </div>

              <div className="flex flex-wrap items-center gap-2">
                {isTauriRuntime() ? (
                  <>
                    <div
                      title={
                        perf.disk_cache_dir?.trim() ||
                        status?.cache.active_cache_dir ||
                        status?.cache.default_cache_dir ||
                        ''
                      }
                      className="min-w-0 flex-1 truncate rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary"
                    >
                      {perf.disk_cache_dir?.trim() ||
                        status?.cache.default_cache_dir ||
                        status?.cache.active_cache_dir ||
                        '默认应用数据目录/cache'}
                    </div>
                    <button
                      type="button"
                      onClick={() => void handlePickCacheDir()}
                      className="inline-flex shrink-0 items-center gap-1.5 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs font-medium text-ink-primary hover:border-sky-400/60"
                    >
                      <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                      选择目录…
                    </button>
                  </>
                ) : (
                  <input
                    type="text"
                    value={perf.disk_cache_dir ?? ''}
                    onChange={(e) =>
                      updatePerfDraft({
                        disk_cache_dir: e.target.value ? e.target.value : null,
                      })
                    }
                    placeholder={`留空使用默认：${status?.cache.default_cache_dir || '<data_dir>/cache'}`}
                    className="min-w-0 flex-1 rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
                  />
                )}
              </div>

              <p className="text-[11px] leading-relaxed text-ink-muted">
                数据库与配置保留在应用数据目录，仅 L2 双池缓存（<code className="font-mono">hot/</code>{' '}
                与 <code className="font-mono">stream/</code>）存放在此目录（可指定外置高速 SSD）。宿主机磁盘剩余空间守卫将自动监测目标磁盘；切换目录保存后将清空旧目录缓存并在新目录立即生效，绝不误删同目录下其他个人文件。
              </p>
            </section>

            {/* 影视库预热中心（Infuse / VidHub / 访达加速） */}
            <section className="space-y-4 rounded-2xl border border-amber-500/30 bg-surface p-5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <div className="flex items-center gap-2 text-sm font-semibold text-ink-primary">
                    <Flame className="h-4 w-4 text-amber-400" />
                    影视库预热中心（Infuse / VidHub / 本地挂载加速）
                  </div>
                  <div className="mt-0.5 text-[11px] text-ink-muted">
                    夸克 30 文件批量解链 + 目录树/海报/字幕/视频首尾一次性入 L2-Hot，前台看片自动让路，断点免重拉
                  </div>
                </div>
                <button
                  type="button"
                  disabled={mounts.length === 0}
                  onClick={() => setWarmupModalOpen(true)}
                  className="inline-flex items-center gap-1.5 rounded-lg bg-amber-400 px-3 py-1.5 text-xs font-semibold text-slate-950 hover:bg-amber-300 disabled:opacity-40"
                >
                  <Plus className="h-3.5 w-3.5" />
                  添加预热目录
                </button>
              </div>

              {/* 实时与最近预热任务列表 */}
              {warmupJobs.length > 0 && (
                <div className="space-y-2">
                  <div className="text-xs font-medium text-ink-secondary">预热任务进度</div>
                  {warmupJobs.slice(0, 5).map((job) => {
                    const isActive =
                      job.status === 'running' ||
                      job.status === 'yielded_for_playback' ||
                      job.status === 'paused' ||
                      job.status === 'queued';
                    const pct =
                      job.total_candidates > 0
                        ? Math.min(
                            100,
                            Math.round((job.processed_candidates / job.total_candidates) * 100),
                          )
                        : job.status === 'completed'
                          ? 100
                          : 0;
                    return (
                      <div
                        key={job.id}
                        className="space-y-2 rounded-xl border border-border-main bg-subtle/65 p-3.5 text-xs"
                      >
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <div className="flex min-w-0 flex-wrap items-center gap-2">
                            <span className="font-semibold text-ink-primary">
                              [{mountName(job.mount_id)}]
                            </span>
                            <span className="truncate font-mono text-sky-400">
                              {job.folder_path}
                            </span>
                            <span className="rounded bg-elevated px-1.5 py-0.5 text-[10px] text-ink-muted">
                              {modeLabel(job.mode)}
                            </span>
                            {renderWarmupStatusBadge(job.status)}
                          </div>

                          {isActive && (
                            <div className="flex items-center gap-1.5">
                              {job.status === 'paused' ? (
                                <button
                                  type="button"
                                  onClick={() => void apiClient.resumeWarmupJob(job.id)}
                                  className="inline-flex items-center gap-1 rounded-md border border-sky-500/40 bg-sky-500/10 px-2 py-1 text-[11px] text-sky-400 hover:bg-sky-500/20"
                                >
                                  <Play className="h-3 w-3" />
                                  继续
                                </button>
                              ) : (
                                <button
                                  type="button"
                                  onClick={() => void apiClient.pauseWarmupJob(job.id)}
                                  className="inline-flex items-center gap-1 rounded-md border border-border-strong bg-surface px-2 py-1 text-[11px] text-ink-secondary hover:text-ink-primary"
                                >
                                  <Pause className="h-3 w-3" />
                                  暂停
                                </button>
                              )}
                              <button
                                type="button"
                                onClick={() => void apiClient.cancelWarmupJob(job.id)}
                                className="inline-flex items-center gap-1 rounded-md border border-rose-500/40 bg-rose-500/10 px-2 py-1 text-[11px] text-rose-400 hover:bg-rose-500/20"
                              >
                                <Square className="h-3 w-3" />
                                取消
                              </button>
                            </div>
                          )}
                        </div>

                        <div className="h-1.5 w-full overflow-hidden rounded-full bg-elevated">
                          <div
                            className={`h-full rounded-full transition-all ${
                              job.status === 'yielded_for_playback'
                                ? 'bg-amber-400'
                                : job.status === 'completed'
                                  ? 'bg-emerald-400'
                                  : job.status === 'failed'
                                    ? 'bg-rose-400'
                                    : 'bg-sky-400'
                            }`}
                            style={{ width: `${pct}%` }}
                          />
                        </div>

                        <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-ink-muted">
                          <span>
                            目录 {job.scanned_dirs} · 进度 {job.processed_candidates}/
                            {job.total_candidates} · 视频首尾 {job.warmed_videos} · 海报/字幕{' '}
                            {job.warmed_small_files} · 跳过已缓存 {job.skipped_cached}
                            {job.failed_items > 0 ? ` · 失败 ${job.failed_items}` : ''}
                          </span>
                          <span className="font-mono tabular-nums">
                            {formatBytes(job.bytes_fetched)}
                            {job.speed_bps > 0 ? ` · ${formatSpeed(job.speed_bps)}` : ''}
                          </span>
                        </div>
                        {job.current_item && isActive && (
                          <div className="truncate font-mono text-[10px] text-ink-muted">
                            当前处理：{job.current_item}
                          </div>
                        )}
                        {job.error && (
                          <div className="text-[11px] text-rose-400">错误：{job.error}</div>
                        )}
                      </div>
                    );
                  })}
                </div>
              )}

              {/* 已配置预热目录清单 */}
              <div className="space-y-2 border-t border-border-main pt-3">
                <div className="text-xs font-medium text-ink-secondary">已配置影视预热目录</div>
                {warmupProfiles.length === 0 ? (
                  <p className="py-4 text-center text-xs text-ink-muted">
                    尚未配置影视库目录。点击右上角「添加预热目录」或在「文件空间」右键任意影视文件夹点击「影视预热」即可秒开海报墙。
                  </p>
                ) : (
                  <div className="space-y-2">
                    {warmupProfiles.map((p) => (
                      <div
                        key={p.id}
                        className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border-main bg-subtle/60 px-3.5 py-2.5 text-xs"
                      >
                        <div className="min-w-0 space-y-0.5">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="font-semibold text-ink-primary">
                              [{mountName(p.mount_id)}]
                            </span>
                            <span className="truncate font-mono text-sky-400">
                              {p.folder_path}
                            </span>
                            <span className="rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] text-amber-400">
                              {modeLabel(p.mode)}
                            </span>
                            <span className="rounded bg-elevated px-1.5 py-0.5 text-[10px] text-ink-secondary">
                              {scheduleLabel(p.schedule)}
                            </span>
                            {p.pin_meta_ttl_zero && (
                              <span className="rounded bg-emerald-500/15 px-1.5 py-0.5 text-[10px] text-emerald-400">
                                目录 TTL 永不过期
                              </span>
                            )}
                          </div>
                          {p.last_summary && (
                            <div className="text-[11px] text-ink-muted">
                              上次完成：目录 {p.last_summary.scanned_dirs} · 视频首尾{' '}
                              {p.last_summary.warmed_videos} · 海报字幕{' '}
                              {p.last_summary.warmed_small_files} · 跳过已缓存{' '}
                              {p.last_summary.skipped_cached} · 共拉取{' '}
                              {formatBytes(p.last_summary.bytes_fetched)}
                            </div>
                          )}
                        </div>
                        <div className="flex shrink-0 items-center gap-2">
                          <button
                            type="button"
                            onClick={() => void handleRunWarmupProfile(p)}
                            className="inline-flex items-center gap-1 rounded-lg bg-amber-400 px-2.5 py-1 text-[11px] font-semibold text-slate-950 hover:bg-amber-300"
                          >
                            <Play className="h-3 w-3" />
                            立即预热
                          </button>
                          <button
                            type="button"
                            onClick={() => void handleDeleteWarmupProfile(p.id)}
                            className="text-rose-400 hover:underline"
                          >
                            删除
                          </button>
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </section>

            {/* 双池配额、热区范围与宿主机安全红线 */}
            <section className="space-y-5 rounded-2xl border border-border-main bg-surface p-5">
              <div className="text-sm font-semibold text-ink-primary">
                双池缓存容量与媒体热区策略
              </div>

              <PresetPillGroup
                label="L2-Hot 媒体热区独立配额"
                description="专用于持久化保存海报、字幕、NFO 及视频首尾索引，与正片池物理隔离，永不被 4K 观影冲刷；调低配额或设为 0 后保存即刻回收超额分片。"
                value={perf.hot_disk_cache_max_bytes}
                options={HOT_DISK_CACHE_PRESETS}
                onChange={(v) => updatePerfDraft({ hot_disk_cache_max_bytes: v })}
                customUnit="GiB"
                unitFactor={1024 * 1024 * 1024}
                min={0}
              />

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="L2-Stream 正片滑动池容量上限"
                  description="用于缓存观影过程中预读的 4 MiB 正片视频分片，超出后自动按下方淘汰策略回收；调低配额或设为 0（关闭正片落盘）后保存即刻生效。"
                  value={perf.disk_cache_max_bytes}
                  options={DISK_CACHE_MAX_PRESETS}
                  onChange={(v) => updatePerfDraft({ disk_cache_max_bytes: v })}
                  customUnit="GiB"
                  unitFactor={1024 * 1024 * 1024}
                  min={0}
                />
              </div>

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="正片滑动池闲置自动过期"
                  description="后台每小时巡检一次，自动清理超过指定天数未再访问的 L2-Stream 正片分片释放 SSD 空间；绝不会清理 L2-Hot 媒体热区（海报、字幕与视频首尾永久受保护）。"
                  value={perf.stream_cache_idle_expire_days}
                  options={STREAM_IDLE_EXPIRE_PRESETS}
                  onChange={(v) => updatePerfDraft({ stream_cache_idle_expire_days: v })}
                  customUnit="天（0 = 永不过期）"
                  min={0}
                  max={365}
                />
              </div>

              {/* 视频首尾保护三档 */}
              <div className="space-y-2 border-t border-border-main pt-4">
                <div className="text-xs font-medium text-ink-primary">
                  视频首尾秒开索引保护区间
                </div>
                <div className="text-[11px] text-ink-muted">
                  自动将每个视频的开头（MOOV/EBML 头）与结尾（索引 Cues）持久化到 L2-Hot，实现 Infuse 详情页零卡顿与秒起播。
                </div>
                <div className="grid grid-cols-1 gap-2.5 md:grid-cols-3">
                  {VIDEO_HEAD_TAIL_PRESETS.map((opt) => {
                    const active =
                      perf.video_head_cache_bytes === opt.head &&
                      perf.video_tail_cache_bytes === opt.tail;
                    return (
                      <button
                        key={opt.id}
                        type="button"
                        onClick={() =>
                          updatePerfDraft({
                            video_head_cache_bytes: opt.head,
                            video_tail_cache_bytes: opt.tail,
                          })
                        }
                        className={`rounded-xl border p-3 text-left transition-all ${
                          active
                            ? 'border-emerald-400/70 bg-emerald-500/12 ring-1 ring-emerald-400/25'
                            : 'border-border-main bg-subtle/60 hover:border-border-strong'
                        }`}
                      >
                        <div className="flex items-center justify-between gap-1 text-xs font-semibold text-ink-primary">
                          <span>{opt.label}</span>
                          {'recommended' in opt && opt.recommended && (
                            <span className="rounded bg-emerald-500/20 px-1.5 py-0.5 text-[10px] text-emerald-400">
                              推荐
                            </span>
                          )}
                        </div>
                        <p className="mt-1 text-[11px] leading-relaxed text-ink-muted">
                          {opt.desc}
                        </p>
                      </button>
                    );
                  })}
                </div>
              </div>

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="海报 / NFO / 字幕小文件自动入热区上限"
                  description="小于此阈值的图片、字幕与元数据文件在访问或预热时直接整文件常驻 L2-Hot，翻海报墙零回源。"
                  value={perf.hot_small_file_max_bytes}
                  options={HOT_SMALL_FILE_PRESETS}
                  onChange={(v) => updatePerfDraft({ hot_small_file_max_bytes: v })}
                  customUnit="MiB"
                  unitFactor={1024 * 1024}
                  min={0}
                />
              </div>

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="宿主机 SSD 剩余空间安全红线"
                  description="当本地硬盘剩余空间低于此值时自动停止正片落盘并暂停后台预热，彻底防止撑爆系统盘。"
                  value={perf.min_free_disk_bytes}
                  options={MIN_FREE_DISK_PRESETS}
                  onChange={(v) => updatePerfDraft({ min_free_disk_bytes: v })}
                  customUnit="GiB"
                  unitFactor={1024 * 1024 * 1024}
                  min={0}
                />
              </div>

              <div className="space-y-2 border-t border-border-main pt-4">
                <div className="text-xs font-medium text-ink-primary">
                  L2-Stream 正片池淘汰策略
                </div>
                <div className="grid grid-cols-1 gap-2.5 md:grid-cols-3">
                  {EVICTION_STRATEGY_OPTIONS.map((opt) => {
                    const active = perf.disk_cache_eviction_strategy === opt.value;
                    return (
                      <button
                        key={opt.value}
                        type="button"
                        onClick={() =>
                          updatePerfDraft({ disk_cache_eviction_strategy: opt.value })
                        }
                        className={`rounded-xl border p-3 text-left transition-all ${
                          active
                            ? 'border-sky-400/70 bg-sky-500/12 ring-1 ring-sky-400/25'
                            : 'border-border-main bg-subtle/60 hover:border-border-strong'
                        }`}
                      >
                        <div className="flex items-center justify-between gap-1 text-xs font-semibold text-ink-primary">
                          <span>{opt.title}</span>
                          {opt.recommended && (
                            <span className="rounded bg-sky-500/20 px-1.5 py-0.5 text-[10px] text-sky-400">
                              推荐
                            </span>
                          )}
                        </div>
                        <p className="mt-1 text-[11px] leading-relaxed text-ink-muted">
                          {opt.desc}
                        </p>
                      </button>
                    );
                  })}
                </div>
              </div>
            </section>

            {/* 后台影视库预热调度限流 */}
            <section className="space-y-5 rounded-2xl border border-border-main bg-surface p-5">
              <div>
                <div className="text-sm font-semibold text-ink-primary">后台预热调度与防风控限流</div>
                <div className="mt-0.5 text-[11px] text-ink-muted">
                  前台任意协议开始播放（WebDAV / HTTP / macFUSE / NFSv3）时，后台预热会自动瞬间让路，静音 5 秒后平滑恢复
                </div>
              </div>

              <PresetPillGroup
                label="预热并发协程数"
                description="同时向网盘 CDN 拉取海报与视频首尾的并发路数，建议保持 2 路以规避网盘限流。"
                value={perf.warmup_concurrency}
                options={WARMUP_CONCURRENCY_PRESETS}
                onChange={(v) => updatePerfDraft({ warmup_concurrency: v })}
                allowCustom={false}
              />

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="预热独立下行限速"
                  description="独立限制后台预热占用的宽带带宽，不影响前台观影速度。"
                  value={perf.warmup_speed_limit_kbps}
                  options={WARMUP_SPEED_PRESETS}
                  onChange={(v) => updatePerfDraft({ warmup_speed_limit_kbps: v })}
                  customUnit="MB/s（0 = 不限速）"
                  unitFactor={1024}
                  min={0}
                />
              </div>
            </section>

            {/* 目录缓存规则 & 目录 TTL 规则 */}
            <div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
              <section className="space-y-3 rounded-2xl border border-border-main bg-surface p-5">
                <div className="flex items-center justify-between">
                  <div>
                    <div className="text-sm font-semibold text-ink-primary">按目录磁盘缓存规则</div>
                    <div className="text-[11px] text-ink-muted">沿目录树最长前缀继承生效</div>
                  </div>
                  <button
                    type="button"
                    disabled={mounts.length === 0}
                    onClick={() => setCacheRuleModalOpen(true)}
                    className="inline-flex items-center gap-1 rounded-lg bg-sky-500 px-2.5 py-1.5 text-xs font-semibold text-slate-950 hover:bg-sky-400 disabled:opacity-40"
                  >
                    <Plus className="h-3.5 w-3.5" />
                    添加规则
                  </button>
                </div>

                {cacheRules.length === 0 ? (
                  <p className="py-6 text-center text-xs text-ink-muted">
                    暂无目录级缓存规则（默认遵循各云盘策略，也可在「文件空间」直接原地配置）
                  </p>
                ) : (
                  <div className="space-y-2">
                    {cacheRules.map((r) => (
                      <div
                        key={`${r.mount_id}:${r.folder_path}`}
                        className="flex items-center justify-between gap-2 rounded-xl border border-border-main bg-subtle/60 px-3 py-2.5 text-xs"
                      >
                        <div className="min-w-0">
                          <div className="truncate font-medium text-ink-primary">
                            [{mountName(r.mount_id)}] <span className="font-mono">{r.folder_path}</span>
                          </div>
                          <div className="mt-0.5 text-[11px] text-ink-muted">
                            {r.enabled ? '启用' : '禁用'} · {r.extension_filter_mode}
                            {r.extensions.length > 0 ? ` (${r.extensions.join(', ')})` : ''}
                            {r.min_file_size_bytes > 0
                              ? ` · ≥${formatBytes(r.min_file_size_bytes)}`
                              : ''}
                          </div>
                        </div>
                        <button
                          type="button"
                          onClick={() =>
                            void apiClient
                              .deleteFolderCacheRule(r.mount_id, r.folder_path)
                              .then(loadAll)
                          }
                          className="shrink-0 text-rose-400 hover:underline"
                        >
                          删除
                        </button>
                      </div>
                    ))}
                  </div>
                )}
              </section>

              <section className="space-y-3 rounded-2xl border border-border-main bg-surface p-5">
                <div className="flex items-center justify-between">
                  <div>
                    <div className="flex items-center gap-1.5 text-sm font-semibold text-ink-primary">
                      <Clock className="h-4 w-4 text-amber-400" />
                      按目录元数据刷新周期 (TTL)
                    </div>
                    <div className="text-[11px] text-ink-muted">设为永不过期可大幅加速影视目录</div>
                  </div>
                  <button
                    type="button"
                    disabled={mounts.length === 0}
                    onClick={() => setTtlRuleModalOpen(true)}
                    className="inline-flex items-center gap-1 rounded-lg bg-amber-400 px-2.5 py-1.5 text-xs font-semibold text-slate-950 hover:bg-amber-300 disabled:opacity-40"
                  >
                    <Plus className="h-3.5 w-3.5" />
                    添加规则
                  </button>
                </div>

                {ttlRules.length === 0 ? (
                  <p className="py-6 text-center text-xs text-ink-muted">
                    暂无独立目录 TTL 规则（默认遵循云盘全局 TTL）
                  </p>
                ) : (
                  <div className="space-y-2">
                    {ttlRules.map((r) => (
                      <div
                        key={`${r.mount_id}:${r.folder_path}`}
                        className="flex items-center justify-between gap-2 rounded-xl border border-border-main bg-subtle/60 px-3 py-2.5 text-xs"
                      >
                        <div className="min-w-0">
                          <div className="truncate font-medium text-ink-primary">
                            [{mountName(r.mount_id)}] <span className="font-mono">{r.folder_path}</span>
                          </div>
                          <div className="mt-0.5 text-[11px] text-amber-400">
                            {r.dir_cache_ttl_secs === 0
                              ? '永不过期（手动穿透刷新）'
                              : `${r.dir_cache_ttl_secs} 秒`}
                          </div>
                        </div>
                        <div className="flex shrink-0 items-center gap-2.5">
                          <button
                            type="button"
                            onClick={() =>
                              void apiClient.expireMetaCache(r.mount_id, r.folder_path).then(() =>
                                pushToast({
                                  kind: 'success',
                                  title: `已立即过期目录缓存：${r.folder_path}`,
                                }),
                              )
                            }
                            className="inline-flex items-center gap-0.5 text-sky-400 hover:underline"
                          >
                            <RefreshCw className="h-3 w-3" />
                            立即过期
                          </button>
                          <button
                            type="button"
                            onClick={() =>
                              void apiClient
                                .deleteFolderTtlRule(r.mount_id, r.folder_path)
                                .then(loadAll)
                            }
                            className="text-rose-400 hover:underline"
                          >
                            删除
                          </button>
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </section>
            </div>
          </div>
        )}

        {/* ==================== 4. 单云盘高级调优 ==================== */}
        {section === 'per_drive' && (
          <div className="space-y-5">
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div>
                <h2 className="text-lg font-semibold text-ink-primary">单云盘高级调优</h2>
                <p className="mt-0.5 text-xs text-ink-muted">
                  针对单个存储源独立配置凭证、自适应读缓冲、路由与 API/数据双代理分流
                </p>
              </div>
              {mounts.length > 0 && (
                <div className="flex items-center gap-2 rounded-lg border border-border-strong bg-surface px-3 py-1.5">
                  <HardDrive className="h-3.5 w-3.5 text-sky-400" />
                  <select
                    value={selectedMount?.id ?? ''}
                    onChange={(e) => setSelectedMountId(e.target.value)}
                    className="bg-transparent text-xs font-medium text-ink-primary outline-none"
                  >
                    {mounts.map((m) => (
                      <option key={m.id} value={m.id}>
                        {m.name} ({m.mount_path})
                      </option>
                    ))}
                  </select>
                </div>
              )}
            </div>

            {selectedMount ? (
              <div className="rounded-2xl border border-border-main bg-surface p-5">
                <MountConfigEditor
                  mount={selectedMount}
                  initialTab="cache"
                  onSaved={() => void onMountsChanged()}
                />
              </div>
            ) : (
              <div className="rounded-2xl border border-dashed border-border-strong bg-surface/60 p-10 text-center text-xs text-ink-muted">
                请先在「网盘与挂载」添加至少一个存储源。
              </div>
            )}
          </div>
        )}

        {/* ==================== 5. 系统维护与外观 ==================== */}
        {section === 'system' && perf && (
          <div className="space-y-5">
            <div>
              <h2 className="text-lg font-semibold text-ink-primary">系统维护与外观</h2>
              <p className="mt-0.5 text-xs text-ink-muted">
                后台微内核运行模式、菜单栏显示控制、外观主题与引擎保护参数
              </p>
            </div>

            {/* 后台微内核与菜单栏控制（桌面端专属核心卡片） */}
            {isTauriRuntime() && (
              <section className="space-y-4 rounded-2xl border border-sky-500/30 bg-surface p-5">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div className="text-sm font-semibold text-ink-primary">
                      后台微内核与菜单栏运行模式
                    </div>
                    <div className="mt-0.5 text-[11px] text-ink-muted">
                      关闭窗口不留页面渲染进程；隐藏菜单栏图标后后台仅剩 1 个纯 Rust 服务进程，需要窗口时直接打开程序即可
                    </div>
                  </div>
                  <button
                    type="button"
                    onClick={() => setQuitConfirm(true)}
                    className="inline-flex items-center gap-1.5 rounded-lg border border-rose-500/40 bg-rose-500/10 px-3 py-1.5 text-xs font-medium text-rose-400 hover:bg-rose-500/20"
                  >
                    <Power className="h-3.5 w-3.5" />
                    彻底退出后台服务
                  </button>
                </div>

                <div className="space-y-3.5 border-t border-border-main pt-4">
                  <ToggleSwitch
                    checked={perf.microkernel_mode}
                    onChange={(v) => updatePerfDraft({ microkernel_mode: v })}
                    label="微内核模式（关闭窗口立即销毁页面进程）"
                    description="开启后关闭程序窗口将彻底销毁 WKWebView 释放渲染内存，后台仅保留纯 Rust 核心服务与磁盘挂载。"
                  />

                  <ToggleSwitch
                    checked={perf.start_in_background}
                    onChange={(v) => updatePerfDraft({ start_in_background: v })}
                    label="启动时静默驻留后台"
                    description="启动程序时不自动弹出主窗口（首次未添加云盘时仍自动打开引导）；后台运行时再次打开程序立即唤起窗口。"
                  />

                  <ToggleSwitch
                    checked={perf.show_tray_icon}
                    onChange={(v) => updatePerfDraft({ show_tray_icon: v })}
                    label="在系统顶部菜单栏显示图标"
                    description="关闭后进入彻底隐身模式（无窗口、无 Dock、无菜单栏图标，0 视觉打扰）；随时在访达或 Spotlight 打开程序即可恢复窗口。"
                  />

                  {perf.show_tray_icon && (
                    <div className="space-y-3 border-l-2 border-sky-500/25 pl-4">
                      <ToggleSwitch
                        checked={perf.show_tray_transfer_speed}
                        onChange={(v) => updatePerfDraft({ show_tray_transfer_speed: v })}
                        label="菜单栏图标旁显示实时传输速率"
                        description="总开关：关闭后菜单栏仅保留纯图标（也可在菜单栏下拉「菜单栏速率显示」中快捷勾选）。"
                      />
                      {perf.show_tray_transfer_speed && (
                        <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                          <div className="rounded-xl border border-border-main bg-subtle/60 px-3.5 py-2.5">
                            <ToggleSwitch
                              size="sm"
                              checked={perf.show_tray_upload_speed}
                              onChange={(v) => updatePerfDraft({ show_tray_upload_speed: v })}
                              label="显示上行速率（↑）"
                              description="如 ↑1.2M"
                            />
                          </div>
                          <div className="rounded-xl border border-border-main bg-subtle/60 px-3.5 py-2.5">
                            <ToggleSwitch
                              size="sm"
                              checked={perf.show_tray_download_speed}
                              onChange={(v) => updatePerfDraft({ show_tray_download_speed: v })}
                              label="显示下行速率（↓）"
                              description="如 ↓18.4M"
                            />
                          </div>
                        </div>
                      )}
                    </div>
                  )}

                  <ToggleSwitch
                    checked={perf.launch_at_login}
                    onChange={(v) => updatePerfDraft({ launch_at_login: v })}
                    label="开机自动以微内核模式后台启动（macOS LaunchAgent）"
                    description="登录 macOS 后自动静默启动后台服务并恢复自动挂载磁盘，手动彻底退出后不会被系统强行拉起。"
                  />
                </div>
              </section>
            )}

            {/* 外观与下载偏好 */}
            <section className="space-y-4 rounded-2xl border border-border-main bg-surface p-5">
              <div className="text-sm font-semibold text-ink-primary">客户端外观与下载偏好</div>

              <div className="flex flex-wrap items-center justify-between gap-3">
                <div>
                  <div className="text-xs font-medium text-ink-primary">界面外观主题</div>
                  <div className="text-[11px] text-ink-muted">
                    支持 macOS 现代深海暗灰、清爽浅色或自动跟随系统切换
                  </div>
                </div>
                <SegmentedControl<ThemeMode>
                  value={preferences.theme}
                  onChange={(theme) => onUpdatePreferences({ ...preferences, theme })}
                  options={[
                    { value: 'dark', label: '深色', icon: <Moon className="h-3.5 w-3.5" /> },
                    { value: 'light', label: '浅色', icon: <Sun className="h-3.5 w-3.5" /> },
                    { value: 'system', label: '跟随系统', icon: <Monitor className="h-3.5 w-3.5" /> },
                  ]}
                />
              </div>

              {isTauriRuntime() && (
                <div className="space-y-3 border-t border-border-main pt-4">
                  <div className="space-y-1">
                    <span className="text-xs font-medium text-ink-primary">
                      默认多线程并行下载保存目录
                    </span>
                    <div className="flex gap-2">
                      <div className="flex-1 truncate rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary">
                        {preferences.defaultDownloadDir || '未设置（每次下载弹出系统文件夹选择）'}
                      </div>
                      <button
                        type="button"
                        onClick={() => void handlePickDownloadDir()}
                        className="inline-flex shrink-0 items-center gap-1 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs font-medium text-ink-primary hover:border-sky-400/60"
                      >
                        <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                        选择目录…
                      </button>
                    </div>
                  </div>
                  <ToggleSwitch
                    size="sm"
                    checked={preferences.askDownloadDirEachTime}
                    onChange={(v) =>
                      onUpdatePreferences({ ...preferences, askDownloadDirEachTime: v })
                    }
                    label="每次并行下载前都弹出文件夹选择器"
                    description="关闭时点击「并行下载」将直接保存到上方默认目录，零弹窗一键直下。"
                  />
                </div>
              )}
            </section>

            {/* 底层引擎保护参数 */}
            <section className="space-y-5 rounded-2xl border border-border-main bg-surface p-5">
              <div className="text-sm font-semibold text-ink-primary">引擎保护与背压阈值</div>

              <PresetPillGroup
                label="本地挂载写入防抖延迟"
                description="访达或编辑器保存小文件后等待多久再提交云端，避免连续多次保存重复触发上传。"
                value={perf.upload_delay_ms}
                options={UPLOAD_DELAY_PRESETS}
                onChange={(v) => updatePerfDraft({ upload_delay_ms: v })}
                customUnit="毫秒"
                min={200}
                step={100}
              />

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="云源异常熔断冷却时长"
                  description="上游连续报错（如 429 限流或网络闪断）时暂停回源的保护冷却时长，防止访达风暴持续轰炸。"
                  value={perf.source_unavailable_grace_secs}
                  options={SOURCE_GRACE_PRESETS}
                  onChange={(v) => updatePerfDraft({ source_unavailable_grace_secs: v })}
                  customUnit="秒"
                  min={0}
                  max={300}
                />
              </div>

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="本地元数据表最大条目上限"
                  description="SQLite 缓存的云盘目录文件索引上限，超出后自动清理最久未访问条目。"
                  value={perf.max_meta_entries}
                  options={MAX_META_ENTRIES_PRESETS}
                  onChange={(v) => updatePerfDraft({ max_meta_entries: v })}
                  customUnit="条"
                  min={1000}
                  step={10000}
                />
              </div>

              <div className="border-t border-border-main pt-4">
                <PresetPillGroup
                  label="历史传输记录自动保留周期"
                  description="后台定期清理已完成或失败的历史传输记录（同时最多保留最近 500 条终态记录），绝不触碰进行中、排队或已暂停的任务。"
                  value={perf.transfer_history_retention_days}
                  options={TRANSFER_RETENTION_PRESETS}
                  onChange={(v) => updatePerfDraft({ transfer_history_retention_days: v })}
                  customUnit="天（0 = 永久保留）"
                  min={0}
                  max={3650}
                />
              </div>

              <div className="space-y-2 border-t border-border-main pt-4">
                <div className="text-xs font-medium text-ink-primary">
                  批量递归上传队列背压水位（高水位暂停 / 低水位恢复）
                </div>
                <div className="text-[11px] text-ink-muted">
                  一次性上传数万个文件的目录树时控制队列内存占用，防止瞬时任务堆积。
                </div>
                <div className="flex flex-wrap gap-2">
                  {QUEUE_WATER_PRESETS.map((p) => {
                    const active =
                      perf.queue_high_water === p.high && perf.queue_low_water === p.low;
                    return (
                      <button
                        key={p.id}
                        type="button"
                        onClick={() =>
                          updatePerfDraft({ queue_high_water: p.high, queue_low_water: p.low })
                        }
                        className={`rounded-xl border px-3 py-2 text-left text-xs transition-all ${
                          active
                            ? 'border-sky-400/70 bg-sky-500/15 text-sky-400'
                            : 'border-border-main bg-subtle text-ink-secondary hover:text-ink-primary'
                        }`}
                      >
                        <div className="font-medium">{p.label}</div>
                        <div className="text-[10px] text-ink-muted">{p.desc}</div>
                      </button>
                    );
                  })}
                </div>
              </div>
            </section>
          </div>
        )}

        {/* 全局保存底部栏（在全局参数子页面常驻） */}
        {section !== 'per_drive' && perf && (
          <div className="sticky bottom-3 flex items-center justify-between gap-3 rounded-2xl border border-border-strong bg-surface/95 px-5 py-3 shadow-xl backdrop-blur-md">
            <div className="flex items-center gap-2 text-xs">
              <span
                className={`h-2 w-2 rounded-full ${
                  dirty ? 'bg-amber-400' : 'bg-emerald-400'
                }`}
              />
              <span className="text-ink-secondary">
                {dirty ? '检测到未保存的全局配置修改' : '所有全局策略已是最新并实时生效'}
              </span>
            </div>
            <button
              type="button"
              disabled={savingPerf || !dirty}
              onClick={() => void handleSavePerf()}
              className="inline-flex items-center gap-1.5 rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-semibold text-slate-950 hover:bg-sky-400 disabled:opacity-40"
            >
              <Save className="h-3.5 w-3.5" />
              {savingPerf ? '保存中…' : '保存更改'}
            </button>
          </div>
        )}
      </div>

      {/* ==================== 可视化弹窗合集 ==================== */}
      <CloudFolderPickerModal
        open={finderDirPickerOpen}
        title="选择访达右键默认上传目录"
        mounts={mounts}
        initialMountId={perf?.finder_default_mount_id ?? mounts[0]?.id}
        initialPath={perf?.finder_default_dir ?? '/'}
        onConfirm={(mid, path) => {
          updatePerfDraft({ finder_default_mount_id: mid, finder_default_dir: path });
          setFinderDirPickerOpen(false);
        }}
        onClose={() => setFinderDirPickerOpen(false)}
      />

      {/* 新增目录磁盘缓存规则弹窗 */}
      <Modal
        open={cacheRuleModalOpen}
        title="新增按目录磁盘缓存规则"
        subtitle="选定云盘与目录后，该目录及所有子目录均按最长前缀继承此规则"
        icon={<Database className="h-5 w-5 text-sky-400" />}
        size="md"
        onClose={() => setCacheRuleModalOpen(false)}
        footer={
          <>
            <button
              type="button"
              onClick={() => setCacheRuleModalOpen(false)}
              className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs text-ink-secondary"
            >
              取消
            </button>
            <button
              type="button"
              onClick={() => void handleSaveCacheRule()}
              className="rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-semibold text-slate-950 hover:bg-sky-400"
            >
              保存目录缓存规则
            </button>
          </>
        }
      >
        <div className="space-y-4">
          <div className="space-y-1">
            <span className="text-xs font-medium text-ink-primary">目标云盘与目录</span>
            <div className="flex gap-2">
              <div className="flex-1 truncate rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary">
                <span className="font-medium text-sky-400">{mountName(crMountId)}</span>:
                <span className="ml-1 font-mono">{crPath}</span>
              </div>
              <button
                type="button"
                onClick={() => setCacheRuleFolderPicker(true)}
                className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs text-ink-primary hover:border-sky-400/60"
              >
                <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                浏览选择…
              </button>
            </div>
          </div>

          <ToggleSwitch
            size="sm"
            checked={crEnabled}
            onChange={setCrEnabled}
            label="允许此目录文件写入本地磁盘缓存"
          />

          {crEnabled && (
            <>
              <div className="space-y-2">
                <span className="text-xs font-medium text-ink-primary">扩展名过滤</span>
                <SegmentedControl<ExtensionFilterMode>
                  size="xs"
                  value={crExtMode}
                  onChange={setCrExtMode}
                  options={[
                    { value: 'disabled', label: '全部文件' },
                    { value: 'include', label: '仅包含' },
                    { value: 'exclude', label: '排除' },
                  ]}
                />
                {crExtMode !== 'disabled' && (
                  <TagChipsSelector
                    selected={crExts}
                    suggestions={CACHE_EXTENSION_SUGGESTIONS}
                    onChange={setCrExts}
                  />
                )}
              </div>

              <div className="grid grid-cols-2 gap-3">
                <label className="space-y-1 text-xs">
                  <span className="font-medium text-ink-primary">最小缓存体积</span>
                  <select
                    value={crMinSize}
                    onChange={(e) => setCrMinSize(Number(e.target.value))}
                    className="w-full rounded-lg border border-border-strong bg-subtle px-2.5 py-1.5 text-xs text-ink-primary"
                  >
                    {FILE_SIZE_FILTER_PRESETS.map((o) => (
                      <option key={o.value} value={o.value}>
                        {o.label}
                      </option>
                    ))}
                  </select>
                </label>
                <label className="space-y-1 text-xs">
                  <span className="font-medium text-ink-primary">最大缓存体积</span>
                  <select
                    value={crMaxSize}
                    onChange={(e) => setCrMaxSize(Number(e.target.value))}
                    className="w-full rounded-lg border border-border-strong bg-subtle px-2.5 py-1.5 text-xs text-ink-primary"
                  >
                    {FILE_SIZE_FILTER_PRESETS.map((o) => (
                      <option key={o.value} value={o.value}>
                        {o.label}
                      </option>
                    ))}
                  </select>
                </label>
              </div>
            </>
          )}
        </div>
      </Modal>

      <CloudFolderPickerModal
        open={cacheRuleFolderPicker}
        title="选择应用磁盘缓存规则的目录"
        mounts={mounts}
        initialMountId={crMountId}
        initialPath={crPath}
        onConfirm={(mid, p) => {
          setCrMountId(mid);
          setCrPath(p);
          setCacheRuleFolderPicker(false);
        }}
        onClose={() => setCacheRuleFolderPicker(false)}
      />

      {/* 新增目录 TTL 规则弹窗 */}
      <Modal
        open={ttlRuleModalOpen}
        title="新增按目录元数据刷新周期 (TTL)"
        subtitle="对归档或影音目录设为「永不过期」，可免除重复回源请求"
        icon={<Clock className="h-5 w-5 text-amber-400" />}
        size="md"
        onClose={() => setTtlRuleModalOpen(false)}
        footer={
          <>
            <button
              type="button"
              onClick={() => setTtlRuleModalOpen(false)}
              className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs text-ink-secondary"
            >
              取消
            </button>
            <button
              type="button"
              onClick={() => void handleSaveTtlRule()}
              className="rounded-lg bg-amber-400 px-4 py-1.5 text-xs font-semibold text-slate-950 hover:bg-amber-300"
            >
              保存目录 TTL
            </button>
          </>
        }
      >
        <div className="space-y-4">
          <div className="space-y-1">
            <span className="text-xs font-medium text-ink-primary">目标云盘与目录</span>
            <div className="flex gap-2">
              <div className="flex-1 truncate rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary">
                <span className="font-medium text-sky-400">{mountName(trMountId)}</span>:
                <span className="ml-1 font-mono">{trPath}</span>
              </div>
              <button
                type="button"
                onClick={() => setTtlRuleFolderPicker(true)}
                className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs text-ink-primary hover:border-sky-400/60"
              >
                <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                浏览选择…
              </button>
            </div>
          </div>

          <PresetPillGroup
            label="元数据缓存有效期"
            value={trSecs}
            options={META_TTL_PRESETS}
            onChange={setTrSecs}
            customUnit="秒（0 = 永不过期）"
            min={0}
          />
        </div>
      </Modal>

      <CloudFolderPickerModal
        open={ttlRuleFolderPicker}
        title="选择应用目录 TTL 的文件夹"
        mounts={mounts}
        initialMountId={trMountId}
        initialPath={trPath}
        onConfirm={(mid, p) => {
          setTrMountId(mid);
          setTrPath(p);
          setTtlRuleFolderPicker(false);
        }}
        onClose={() => setTtlRuleFolderPicker(false)}
      />

      {/* 新增影视库预热目录弹窗 */}
      <Modal
        open={warmupModalOpen}
        title="添加影视库预热目录（Infuse / VidHub 加速）"
        subtitle="一次性将目录树、海报/字幕/NFO 与视频首尾索引持久化入 L2-Hot，观影时自动让路"
        icon={<Flame className="h-5 w-5 text-amber-400" />}
        size="md"
        onClose={() => setWarmupModalOpen(false)}
        footer={
          <>
            <button
              type="button"
              onClick={() => setWarmupModalOpen(false)}
              className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs text-ink-secondary"
            >
              取消
            </button>
            <button
              type="button"
              disabled={!wpMountId || wpSaving}
              onClick={() => void handleSaveWarmupProfile()}
              className="rounded-lg bg-amber-400 px-4 py-1.5 text-xs font-semibold text-slate-950 hover:bg-amber-300 disabled:opacity-40"
            >
              {wpSaving ? '保存中…' : wpRunNow ? '保存并立即预热' : '保存配置'}
            </button>
          </>
        }
      >
        <div className="space-y-4">
          <div className="space-y-1">
            <span className="text-xs font-medium text-ink-primary">目标云盘与影视目录</span>
            <div className="flex gap-2">
              <div className="flex-1 truncate rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary">
                <span className="font-medium text-sky-400">{mountName(wpMountId)}</span>:
                <span className="ml-1 font-mono">{wpPath}</span>
              </div>
              <button
                type="button"
                onClick={() => setWarmupFolderPicker(true)}
                className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs text-ink-primary hover:border-sky-400/60"
              >
                <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                浏览选择…
              </button>
            </div>
          </div>

          <div className="space-y-2">
            <span className="text-xs font-medium text-ink-primary">预热模式</span>
            <div className="grid grid-cols-1 gap-2">
              {WARMUP_MODE_OPTIONS.map((opt) => {
                const active = wpMode === opt.value;
                return (
                  <button
                    key={opt.value}
                    type="button"
                    onClick={() => setWpMode(opt.value)}
                    className={`rounded-xl border p-3 text-left transition-all ${
                      active
                        ? 'border-amber-400/70 bg-amber-500/12 ring-1 ring-amber-400/25'
                        : 'border-border-main bg-subtle/60 hover:border-border-strong'
                    }`}
                  >
                    <div className="flex items-center justify-between text-xs font-semibold text-ink-primary">
                      <span>{opt.title}</span>
                      {opt.recommended && (
                        <span className="rounded bg-amber-500/20 px-1.5 py-0.5 text-[10px] text-amber-400">
                          推荐
                        </span>
                      )}
                    </div>
                    <p className="mt-1 text-[11px] text-ink-muted">{opt.desc}</p>
                  </button>
                );
              })}
            </div>
          </div>

          <div className="space-y-1.5">
            <div className="text-xs font-medium text-ink-primary">定时增量补齐频率</div>
            <div className="text-[11px] text-ink-muted">
              开启定时后，后台会自动增量扫描新入库剧集并补齐海报与首尾索引。
            </div>
            <SegmentedControl<WarmupSchedule>
              size="xs"
              value={wpSchedule}
              onChange={(v) => setWpSchedule(v)}
              options={WARMUP_SCHEDULE_PRESETS.map((o) => ({
                value: o.value,
                label: o.label,
              }))}
            />
          </div>

          <div className="space-y-2.5 border-t border-border-main pt-3">
            <ToggleSwitch
              size="sm"
              checked={wpPinTtl}
              onChange={setWpPinTtl}
              label="自动将该目录设为元数据永不过期（TTL = 0）"
              description="强烈推荐：Infuse 与访达重复扫描时直接命中本地 SQLite，免除云盘 API 风控。"
            />
            <ToggleSwitch
              size="sm"
              checked={wpRunNow}
              onChange={setWpRunNow}
              label="保存后立即执行一次后台预热"
            />
          </div>
        </div>
      </Modal>

      <CloudFolderPickerModal
        open={warmupFolderPicker}
        title="选择需要预热的影视目录"
        mounts={mounts}
        initialMountId={wpMountId}
        initialPath={wpPath}
        onConfirm={(mid, p) => {
          setWpMountId(mid);
          setWpPath(p);
          setWarmupFolderPicker(false);
        }}
        onClose={() => setWarmupFolderPicker(false)}
      />

      <ConfirmDialog
        open={Boolean(purgeScope)}
        title={
          purgeScope === 'stream_only'
            ? '清理正片滑动缓存（保留媒体热区）？'
            : purgeScope === 'hot_only'
              ? '重置 L2-Hot 媒体热区？'
              : '一键清空全部内存与双池磁盘缓存？'
        }
        description={
          purgeScope === 'stream_only'
            ? '仅释放 L1 内存块与 L2-Stream 正片分段缓存并中止临时预读，L2-Hot 中的海报、字幕、NFO 及视频首尾索引将完整保留，不影响 Infuse 秒开。'
            : purgeScope === 'hot_only'
              ? '仅清空 L2-Hot 媒体热区中的所有海报、字幕与视频首尾索引（适合需要重新全量预热时使用），正片滑动缓存不受影响。'
              : '将同时清空 L1 内存热块、L2-Hot 媒体热区与 L2-Stream 正片缓存，并中止全部活跃预读任务。云端文件不受任何影响。'
        }
        confirmLabel="立即执行"
        danger={purgeScope !== 'stream_only'}
        busy={purging}
        onConfirm={handlePurgeCache}
        onClose={() => setPurgeScope(null)}
      />

      <ConfirmDialog
        open={Boolean(cacheDirSwitchTarget)}
        title="确认切换磁盘缓存目录并清空旧缓存？"
        description={`切换至「${
          cacheDirSwitchTarget?.disk_cache_dir?.trim() ||
          status?.cache.default_cache_dir ||
          '默认目录'
        }」前，将中止在途预热任务并清空旧目录中的全部 L2-Hot 媒体热区与 L2-Stream 正片缓存，随后在新目录全新开始（仅删除受管 hot/ 与 stream/，不触碰同目录下其他文件）。云端文件不受任何影响。`}
        confirmLabel="清空旧缓存并切换"
        danger
        busy={savingPerf}
        onConfirm={() => {
          if (cacheDirSwitchTarget) {
            void executeSavePerf(cacheDirSwitchTarget, true);
          }
        }}
        onClose={() => setCacheDirSwitchTarget(null)}
      />

      <ConfirmDialog
        open={quitConfirm}
        title="彻底退出 SkyDock 后台服务？"
        description="将安全卸载全部已挂载的本地磁盘并终止后台纯 Rust 微内核。如果只是想释放界面内存，直接关闭窗口即可。"
        confirmLabel="安全卸载并退出"
        danger
        onConfirm={() => void apiClient.quitApplication()}
        onClose={() => setQuitConfirm(false)}
      />
    </div>
  );
}
