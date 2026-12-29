import { useEffect, useMemo, useState } from 'react';
import {
  Activity,
  ArrowRight,
  CheckCircle2,
  Copy,
  Database,
  ExternalLink,
  Flame,
  FolderOpen,
  HardDrive,
  RefreshCw,
  Server,
  ShieldCheck,
  Sparkles,
  Trash2,
  Unplug,
} from 'lucide-react';
import {
  apiClient,
  formatBytes,
  formatDuration,
  formatSpeed,
  isTauriRuntime,
} from '../lib/api';
import type {
  FinderQuickActionStatus,
  MountConfig,
  OsMountSession,
  RuntimeStatus,
  SystemPerformanceSettings,
  TransferTask,
  WarmupJobSnapshot,
} from '../lib/types';
import { ConfirmDialog } from '../components/ui/Modal';
import { useToast } from '../components/ui/Toast';

interface DashboardPageProps {
  mounts: MountConfig[];
  tasks: TransferTask[];
  liveUploadBps?: number;
  liveDownloadBps?: number;
  sourceStates: Record<string, { state: string; reason: string }>;
  onNavigate: (tab: 'mounts' | 'browser' | 'transfers' | 'settings') => void;
  onOpenWarmupCenter?: () => void;
  onOpenBrowserMount: (mountId: string) => void;
}

export function DashboardPage({
  mounts,
  tasks,
  liveUploadBps,
  liveDownloadBps,
  sourceStates,
  onNavigate,
  onOpenWarmupCenter,
  onOpenBrowserMount,
}: DashboardPageProps) {
  const { pushToast } = useToast();
  const [status, setStatus] = useState<RuntimeStatus | null>(null);
  const [perf, setPerf] = useState<SystemPerformanceSettings | null>(null);
  const [osMounts, setOsMounts] = useState<OsMountSession[]>([]);
  const [warmupJobs, setWarmupJobs] = useState<WarmupJobSnapshot[]>([]);
  const [finderStatus, setFinderStatus] = useState<FinderQuickActionStatus | null>(null);
  const [loading, setLoading] = useState(false);
  const [purgeConfirm, setPurgeConfirm] = useState(false);
  const [purging, setPurging] = useState(false);

  const load = async () => {
    setLoading(true);
    try {
      const [st, perfRes, osList, finder, jobs] = await Promise.all([
        apiClient.getStatus(),
        apiClient.getPerformanceSettings(),
        apiClient.listOsMounts(),
        apiClient.getFinderQuickActionStatus(),
        apiClient.listWarmupJobs(),
      ]);
      setStatus(st);
      setPerf(perfRes);
      setOsMounts(osList);
      setFinderStatus(finder);
      setWarmupJobs(jobs);
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '无法读取引擎运行状态',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load();
    const timer = window.setInterval(() => void load(), 6000);
    return () => window.clearInterval(timer);
  }, []);

  const liveMetrics = useMemo(() => {
    const activeTasks = tasks.filter(
      (t) => t.status === 'running' || t.status === 'pending' || t.status === 'paused',
    );
    let upSpeed = 0;
    let downSpeed = 0;
    for (const t of activeTasks) {
      if (t.operator_type === 'download' || t.task_type === 'download') {
        downSpeed += t.speed_bps ?? 0;
      } else {
        upSpeed += t.speed_bps ?? 0;
      }
    }
    return { activeTasks, upSpeed, downSpeed };
  }, [tasks]);

  const mountedSessions = osMounts.filter((s) => s.status === 'mounted');
  const activeWarmup = warmupJobs.find((j) =>
    ['queued', 'running', 'yielded_for_playback', 'paused'].includes(j.status),
  );
  const hitRatePct = status ? Math.round(status.cache.hit_rate * 1000) / 10 : 0;
  const hotCapBytes = perf?.hot_disk_cache_max_bytes ?? 2 * 1024 * 1024 * 1024;
  const streamCapBytes = perf?.disk_cache_max_bytes ?? 6 * 1024 * 1024 * 1024;
  const hotUsedPct =
    status && hotCapBytes > 0
      ? Math.min(100, Math.round((status.cache.hot_disk_bytes / hotCapBytes) * 100))
      : 0;
  const streamUsedPct =
    status && streamCapBytes > 0
      ? Math.min(100, Math.round((status.cache.stream_disk_bytes / streamCapBytes) * 100))
      : 0;

  const copyText = async (label: string, value: string) => {
    await navigator.clipboard.writeText(value);
    pushToast({ kind: 'success', title: `已复制 ${label}`, description: value });
  };

  const handleInstallFinder = async () => {
    try {
      const next = await apiClient.installFinderQuickAction();
      setFinderStatus(next);
      pushToast({
        kind: 'success',
        title: `已安装访达右键菜单「${next.service_name}」`,
        description: '在访达任意文件右键「快速操作」即可零落盘流式上传',
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '安装访达右键菜单失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handlePurge = async () => {
    setPurging(true);
    try {
      const res = await apiClient.purgeCache('stream_only');
      pushToast({
        kind: 'success',
        title: '已清理正片滑动缓存（媒体热区完整保留）',
        description: `共释放 ${formatBytes(res.reclaimed_bytes)}，所有海报、字幕与影片首尾均未受影响`,
      });
      setPurgeConfirm(false);
      await load();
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

  const handleUnmountQuick = async (session: OsMountSession) => {
    try {
      await apiClient.unmountLocal(session.id);
      pushToast({ kind: 'success', title: `已安全卸载「${session.volume_name}」` });
      await load();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '卸载失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  return (
    <div className="space-y-6">
      {/* 头部标题与运行态摘要 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-2xl font-semibold leading-tight tracking-tight text-ink-primary">
            工作台概览
          </h1>
          {status && (
            <div className="mt-1.5 flex flex-wrap items-center gap-2 text-xs text-ink-muted">
              <span>版本 v{status.version}</span>
              <span>·</span>
              <span>已稳定运行 {formatDuration(status.uptime_secs)}</span>
            </div>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-2">
          {activeWarmup && (
            <button
              type="button"
              onClick={() => (onOpenWarmupCenter ? onOpenWarmupCenter() : onNavigate('settings'))}
              className={`inline-flex items-center gap-1.5 rounded-lg border px-3 py-1.5 text-xs font-medium ${
                activeWarmup.status === 'yielded_for_playback'
                  ? 'border-emerald-500/40 bg-emerald-500/12 text-emerald-400'
                  : 'border-amber-500/40 bg-amber-500/12 text-amber-400'
              }`}
            >
              <Flame className="h-3.5 w-3.5" />
              {activeWarmup.status === 'yielded_for_playback'
                ? `预热已为观影让路 · ${activeWarmup.folder_path}`
                : `正在预热影视库 · ${activeWarmup.processed_candidates}/${activeWarmup.total_candidates || '...'}`}
            </button>
          )}
          {finderStatus?.supported && !finderStatus.installed && (
            <button
              type="button"
              onClick={() => void handleInstallFinder()}
              className="inline-flex items-center gap-1.5 rounded-lg border border-emerald-500/40 bg-emerald-500/12 px-3 py-1.5 text-xs font-medium text-emerald-400 hover:bg-emerald-500/20"
            >
              <Sparkles className="h-3.5 w-3.5" />
              一键安装访达右键上传
            </button>
          )}
          <button
            type="button"
            onClick={() => void load()}
            className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} />
            刷新状态
          </button>
        </div>
      </div>

      {/* 4 张核心 KPI 指标卡 */}
      <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 xl:grid-cols-4">
        <div className="rounded-xl border border-border-main bg-surface p-4">
          <div className="flex items-center justify-between text-xs text-ink-muted">
            <span>在线云盘与本地磁盘</span>
            <HardDrive className="h-4 w-4 text-sky-400" />
          </div>
          <div className="mt-2 flex items-baseline gap-2 tabular-nums">
            <span className="text-2xl font-semibold text-ink-primary">
              {status ? status.active_mounts : '--'}
            </span>
            <span className="text-xs text-ink-muted">
              / {status ? status.total_mounts : '--'} 云盘
            </span>
            <span className="ml-auto rounded-full bg-sky-500/15 px-2 py-0.5 text-[11px] font-medium text-sky-400">
              {mountedSessions.length} 本地磁盘
            </span>
          </div>
          <div className="mt-2 text-[11px] text-ink-muted">
            元数据索引 {status ? status.cache.meta_entries.toLocaleString() : '--'} 条
          </div>
        </div>

        <div className="rounded-xl border border-border-main bg-surface p-4">
          <div className="flex items-center justify-between text-xs text-ink-muted">
            <span>分块缓存命中率</span>
            <Activity className="h-4 w-4 text-emerald-400" />
          </div>
          <div className="mt-2 text-2xl font-semibold tabular-nums text-ink-primary">
            {status ? `${hitRatePct.toFixed(1)}%` : '--'}
          </div>
          <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-elevated">
            <div
              className="h-full rounded-full bg-emerald-400 transition-all"
              style={{ width: `${Math.min(100, hitRatePct)}%` }}
            />
          </div>
          <div className="mt-1.5 text-[11px] tabular-nums text-ink-muted">
            {status
              ? `命中 ${status.cache.chunk_hits} · 回源 ${status.cache.chunk_misses}`
              : '等待流式读取'}
          </div>
        </div>

        <div className="rounded-xl border border-border-main bg-surface p-4">
          <div className="flex items-center justify-between text-xs text-ink-muted">
            <span>累计流式代理流量</span>
            <Server className="h-4 w-4 text-violet-400" />
          </div>
          <div className="mt-2 text-2xl font-semibold tabular-nums text-ink-primary">
            {status ? formatBytes(status.cache.bytes_served) : '--'}
          </div>
          <div className="mt-2 flex items-center gap-2 font-mono text-[11px] font-medium tabular-nums text-ink-muted">
            <span className="text-sky-400">
              ↑{' '}
              {(liveUploadBps ?? status?.upload_speed_bps ?? liveMetrics.upSpeed) > 0
                ? formatSpeed(liveUploadBps ?? status?.upload_speed_bps ?? liveMetrics.upSpeed)
                : '0 B/s'}
            </span>
            <span>·</span>
            <span className="text-emerald-400">
              ↓{' '}
              {(liveDownloadBps ?? status?.download_speed_bps ?? liveMetrics.downSpeed) > 0
                ? formatSpeed(
                    liveDownloadBps ?? status?.download_speed_bps ?? liveMetrics.downSpeed,
                  )
                : '0 B/s'}
            </span>
          </div>
        </div>

        <div className="rounded-xl border border-border-main bg-surface p-4">
          <div className="flex items-center justify-between text-xs text-ink-muted">
            <span>物理双池磁盘缓存</span>
            <button
              type="button"
              onClick={() => setPurgeConfirm(true)}
              className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-sky-400 hover:bg-sky-500/10"
              title="仅清理正片滑动缓存，完整保留媒体热区"
            >
              <Trash2 className="h-3 w-3" />
              清正片
            </button>
          </div>
          <div className="mt-2 space-y-1.5 text-[11px] tabular-nums">
            <div className="flex items-center justify-between">
              <span className="text-amber-400">媒体热区 (L2-Hot)</span>
              <span className="font-mono text-ink-primary">
                {status ? formatBytes(status.cache.hot_disk_bytes) : '--'} /{' '}
                {hotCapBytes > 0 ? formatBytes(hotCapBytes) : '关'}
              </span>
            </div>
            <div className="h-1.5 w-full overflow-hidden rounded-full bg-elevated">
              <div
                className="h-full rounded-full bg-amber-400 transition-all"
                style={{ width: `${hotUsedPct}%` }}
              />
            </div>
            <div className="flex items-center justify-between pt-0.5">
              <span className="text-sky-400">正片滑动池</span>
              <span className="font-mono text-ink-secondary">
                {status ? formatBytes(status.cache.stream_disk_bytes) : '--'} /{' '}
                {streamCapBytes > 0 ? formatBytes(streamCapBytes) : '不限'}
              </span>
            </div>
            <div className="h-1.5 w-full overflow-hidden rounded-full bg-elevated">
              <div
                className="h-full rounded-full bg-sky-400 transition-all"
                style={{ width: `${streamUsedPct}%` }}
              />
            </div>
          </div>
          <div className="mt-1.5 text-[11px] tabular-nums text-ink-muted">
            已保护 {status?.cache.hot_protected_videos ?? 0} 部视频首尾 ·{' '}
            {status?.cache.hot_small_files ?? 0} 个海报/字幕
          </div>
        </div>
      </div>

      {/* 中部双栏快捷工作区 */}
      <div className="grid grid-cols-1 gap-5 lg:grid-cols-2">
        {/* 左栏：本地挂载磁盘快捷入口 */}
        <section className="flex flex-col rounded-xl border border-border-main bg-surface p-5">
          <div className="mb-3 flex items-center justify-between">
            <div className="flex items-center gap-2 text-sm font-semibold text-ink-primary">
              <HardDrive className="h-4 w-4 text-sky-400" />
              本地挂载磁盘（{mountedSessions.length}）
            </div>
            <button
              type="button"
              onClick={() => onNavigate('mounts')}
              className="inline-flex items-center gap-1 text-xs text-sky-400 hover:underline"
            >
              管理挂载
              <ArrowRight className="h-3.5 w-3.5" />
            </button>
          </div>

          {mountedSessions.length === 0 ? (
            <div className="flex flex-1 flex-col items-center justify-center rounded-xl border border-dashed border-border-strong bg-subtle/40 px-4 py-8 text-center">
              <HardDrive className="h-7 w-7 text-ink-muted opacity-50" />
              <div className="mt-2 text-xs font-medium text-ink-primary">尚未挂载本地磁盘</div>
              <p className="mt-1 text-[11px] text-ink-muted">
                可将夸克网盘通过 NFSv3 / macFUSE 挂载到本机目录，在访达中像本地盘一样直接使用
              </p>
              <button
                type="button"
                onClick={() => onNavigate('mounts')}
                className="mt-3 rounded-lg bg-sky-500 px-3.5 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400"
              >
                去挂载本地磁盘
              </button>
            </div>
          ) : (
            <div className="space-y-2.5">
              {mountedSessions.map((s) => (
                <div
                  key={s.id}
                  className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border-main bg-subtle/60 px-3.5 py-3"
                >
                  <div className="min-w-0">
                    <div className="flex items-center gap-2">
                      <span className="truncate text-xs font-semibold text-ink-primary">
                        {s.volume_name}
                      </span>
                      <span className="rounded bg-sky-500/15 px-1.5 py-0.5 text-[10px] font-medium text-sky-400">
                        {s.backend}
                      </span>
                      <span
                        className={`rounded px-1.5 py-0.5 text-[10px] ${
                          s.read_only
                            ? 'bg-amber-500/15 text-amber-400'
                            : 'bg-emerald-500/15 text-emerald-400'
                        }`}
                      >
                        {s.read_only ? '只读' : '可读写'}
                      </span>
                    </div>
                    <div className="mt-0.5 truncate font-mono text-[11px] text-ink-muted">
                      {s.local_dir}
                    </div>
                  </div>
                  <div className="flex items-center gap-1.5">
                    {isTauriRuntime() && (
                      <button
                        type="button"
                        onClick={() => void apiClient.openInFinder(s.local_dir)}
                        className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-surface px-2.5 py-1 text-[11px] text-ink-secondary hover:bg-elevated hover:text-ink-primary"
                      >
                        <ExternalLink className="h-3 w-3" />
                        访达打开
                      </button>
                    )}
                    <button
                      type="button"
                      onClick={() => void handleUnmountQuick(s)}
                      className="inline-flex items-center gap-1 rounded-lg border border-rose-500/35 px-2 py-1 text-[11px] text-rose-400 hover:bg-rose-500/10"
                    >
                      <Unplug className="h-3 w-3" />
                      卸载
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )}
        </section>

        {/* 右栏：实时传输与云盘健康快照 */}
        <section className="flex flex-col rounded-xl border border-border-main bg-surface p-5">
          <div className="mb-3 flex items-center justify-between">
            <div className="flex items-center gap-2 text-sm font-semibold text-ink-primary">
              <Database className="h-4 w-4 text-emerald-400" />
              {liveMetrics.activeTasks.length > 0
                ? `正在传输（${liveMetrics.activeTasks.length}）`
                : `已连接云盘源（${mounts.length}）`}
            </div>
            <button
              type="button"
              onClick={() =>
                onNavigate(liveMetrics.activeTasks.length > 0 ? 'transfers' : 'mounts')
              }
              className="inline-flex items-center gap-1 text-xs text-sky-400 hover:underline"
            >
              {liveMetrics.activeTasks.length > 0 ? '进入传输中心' : '管理云盘'}
              <ArrowRight className="h-3.5 w-3.5" />
            </button>
          </div>

          {liveMetrics.activeTasks.length > 0 ? (
            <div className="space-y-2.5">
              {liveMetrics.activeTasks.slice(0, 3).map((t) => {
                const pct =
                  t.total_bytes > 0
                    ? Math.min(100, Math.round((t.done_bytes / t.total_bytes) * 1000) / 10)
                    : 0;
                return (
                  <div
                    key={t.id}
                    className="rounded-xl border border-border-main bg-subtle/60 px-3.5 py-2.5"
                  >
                    <div className="flex items-center justify-between gap-2 text-xs">
                      <span className="truncate font-medium text-ink-primary">{t.dst_path}</span>
                      <span className="shrink-0 font-mono text-sky-400 tabular-nums">
                        {pct.toFixed(1)}% · {formatSpeed(t.speed_bps)}
                      </span>
                    </div>
                    <div className="mt-1.5 h-1.5 overflow-hidden rounded-full bg-elevated">
                      <div
                        className="h-full rounded-full bg-sky-400 transition-all"
                        style={{ width: `${pct}%` }}
                      />
                    </div>
                  </div>
                );
              })}
            </div>
          ) : mounts.length === 0 ? (
            <div className="flex flex-1 flex-col items-center justify-center rounded-xl border border-dashed border-border-strong bg-subtle/40 px-4 py-8 text-center">
              <FolderOpen className="h-7 w-7 text-ink-muted opacity-50" />
              <div className="mt-2 text-xs font-medium text-ink-primary">暂无已连接存储源</div>
              <button
                type="button"
                onClick={() => onNavigate('mounts')}
                className="mt-3 rounded-lg bg-sky-500 px-3.5 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400"
              >
                添加夸克网盘
              </button>
            </div>
          ) : (
            <div className="space-y-2">
              {mounts.slice(0, 4).map((m) => {
                const state = sourceStates[m.id];
                const isFault = state && state.state !== 'available' && state.state !== 'ok';
                return (
                  <div
                    key={m.id}
                    className="flex items-center justify-between gap-3 rounded-xl border border-border-main bg-subtle/60 px-3.5 py-2.5"
                  >
                    <div className="min-w-0">
                      <div className="flex items-center gap-2">
                        <span className="truncate text-xs font-semibold text-ink-primary">
                          {m.name}
                        </span>
                        <span className="rounded bg-elevated px-1.5 py-0.5 text-[10px] text-ink-muted">
                          {m.provider_type}
                        </span>
                        {!m.enabled ? (
                          <span className="text-[11px] text-ink-muted">已停用</span>
                        ) : isFault ? (
                          <span className="text-[11px] text-rose-400">异常冷却中</span>
                        ) : (
                          <span className="inline-flex items-center gap-1 text-[11px] text-emerald-400">
                            <CheckCircle2 className="h-3 w-3" />
                            在线
                          </span>
                        )}
                      </div>
                      <div className="mt-0.5 font-mono text-[11px] text-ink-muted">
                        {m.mount_path} · TTL {m.meta_ttl_secs === 0 ? '永不过期' : `${m.meta_ttl_secs}s`}
                      </div>
                    </div>
                    <button
                      type="button"
                      disabled={!m.enabled}
                      onClick={() => onOpenBrowserMount(m.id)}
                      className="rounded-lg border border-border-strong bg-surface px-2.5 py-1 text-[11px] font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
                    >
                      浏览文件
                    </button>
                  </div>
                );
              })}
            </div>
          )}
        </section>
      </div>

      {/* 协议网关接入地址 */}
      <section className="rounded-xl border border-border-main bg-surface p-5">
        <div className="mb-3.5 flex flex-wrap items-center justify-between gap-2">
          <div>
            <h2 className="text-sm font-semibold text-ink-primary">已启用本地协议网关</h2>
            <p className="mt-0.5 text-[11px] text-ink-muted">
              可直接接入 Infuse、VidHub、IINA、访达 ⌘K 或命令行工具
            </p>
          </div>
          <span className="inline-flex items-center gap-1.5 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-1 text-[11px] text-emerald-400">
            <ShieldCheck className="h-3.5 w-3.5" />
            仅绑定本地回环 · 零外部暴露
          </span>
        </div>

        <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
          {[
            {
              label: 'WebDAV 挂载地址',
              hint: 'Infuse / VidHub / 访达 ⌘K',
              value: status?.webdav_endpoint ?? 'http://127.0.0.1:19798/dav/',
            },
            {
              label: 'HTTP 流式代理基址',
              hint: '支持 Range 拖动与 302 分流',
              value: status?.http_endpoint ?? 'http://127.0.0.1:19798',
            },
            {
              label: 'gRPC 控制与流接口',
              hint: 'CLI / 自动化脚本对接',
              value: status?.grpc_endpoint ?? 'http://127.0.0.1:19799',
            },
          ].map((item) => (
            <div
              key={item.label}
              className="flex flex-col justify-between gap-2 rounded-xl border border-border-main bg-subtle/60 p-3.5"
            >
              <div>
                <div className="text-xs font-medium text-ink-primary">{item.label}</div>
                <div className="text-[11px] text-ink-muted">{item.hint}</div>
                <code className="mt-2 block truncate rounded bg-surface px-2 py-1 font-mono text-xs text-sky-400">
                  {item.value}
                </code>
              </div>
              <button
                type="button"
                onClick={() => void copyText(item.label, item.value)}
                className="inline-flex w-fit items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-2.5 py-1 text-[11px] font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary"
              >
                <Copy className="h-3 w-3" />
                一键复制
              </button>
            </div>
          ))}
        </div>
      </section>

      <ConfirmDialog
        open={purgeConfirm}
        title="清理正片滑动缓存（保留媒体热区）？"
        description="仅清理 L1 内存块与 L2-Stream 正片滑动缓存并中止临时预读，L2-Hot 中的海报、字幕、NFO 及视频首尾索引将完整保留。如需重置热区请前往「缓存与设置」。"
        confirmLabel="仅清理正片缓存"
        busy={purging}
        onConfirm={handlePurge}
        onClose={() => setPurgeConfirm(false)}
      />
    </div>
  );
}
