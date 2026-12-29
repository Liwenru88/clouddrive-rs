import { useEffect, useMemo, useState } from 'react';
import {
  ArrowDownCircle,
  ArrowUpCircle,
  Cpu,
  Pause,
  Play,
  RefreshCw,
  RotateCcw,
  Trash2,
  X,
  Zap,
} from 'lucide-react';
import { apiClient, formatBytes, formatEta, formatSpeed } from '../lib/api';
import { QUICK_TRANSFER_SPEED_PRESETS } from '../lib/presets';
import type {
  MountConfig,
  SystemPerformanceSettings,
  TransferSourceMode,
  TransferStage,
  TransferTask,
} from '../lib/types';
import { SegmentedControl } from '../components/ui/SegmentedControl';
import { Sparkline } from '../components/ui/Sparkline';
import { useToast } from '../components/ui/Toast';

interface TransfersPageProps {
  mounts: MountConfig[];
  tasks: TransferTask[];
  liveUploadBps?: number;
  liveDownloadBps?: number;
  uploadHistory: number[];
  downloadHistory: number[];
  onSyncTasks: (tasks: TransferTask[]) => void;
}

type StatusFilter = 'active' | 'completed' | 'failed';
type SourceFilter = 'all' | 'mount_memory' | 'local_stream' | 'download' | 'copy';

function stageLabel(task: TransferTask): string {
  if (task.rapid_uploaded && task.status === 'completed') {
    return '⚡ 极速秒传完成';
  }
  const stage: TransferStage = task.stage ?? (task.status === 'completed' ? 'completed' : 'queued');
  switch (stage) {
    case 'queued':
      return '排队等待';
    case 'hashing':
      return '流式计算哈希';
    case 'rapid_check':
      return '⚡ 秒传预检';
    case 'uploading':
      if (task.part_index && task.part_total && task.part_total > 1) {
        return `分片上传中 (${task.part_index}/${task.part_total})`;
      }
      return '上传中';
    case 'completing':
      return '合并分片入库';
    case 'downloading':
      if (task.part_index && task.part_total && task.part_total > 1) {
        return `并行下载 (${task.part_index}/${task.part_total})`;
      }
      return '并行下载中';
    case 'spooling':
      return '跨云中转拉取';
    case 'completed':
      return '已完成';
    case 'cancelled':
      return '已取消';
    case 'failed':
      return '失败';
  }
}

function sourceBadge(task: TransferTask): { text: string; className: string } {
  if (task.operator_type === 'download' || task.task_type === 'download') {
    return { text: '并行下载', className: 'bg-cyan-500/18 text-cyan-400' };
  }
  if (task.operator_type === 'copy' || task.source_mode === 'disk_spool') {
    return { text: '跨云中转', className: 'bg-amber-500/18 text-amber-400' };
  }
  const mode: TransferSourceMode = task.source_mode ?? 'local_stream';
  if (mode === 'memory') {
    return { text: '内存直传 · 0落盘', className: 'bg-violet-500/20 text-violet-300' };
  }
  return { text: '原文件流式 · 0落盘', className: 'bg-emerald-500/18 text-emerald-400' };
}

function isDownloadTask(task: TransferTask): boolean {
  return task.operator_type === 'download' || task.task_type === 'download';
}

export function TransfersPage({
  mounts,
  tasks,
  liveUploadBps,
  liveDownloadBps,
  uploadHistory,
  downloadHistory,
  onSyncTasks,
}: TransfersPageProps) {
  const { pushToast } = useToast();
  const [perf, setPerf] = useState<SystemPerformanceSettings | null>(null);
  const [statusFilter, setStatusFilter] = useState<StatusFilter>('active');
  const [sourceFilter, setSourceFilter] = useState<SourceFilter>('all');
  const [hiddenCompletedIds, setHiddenCompletedIds] = useState<Set<string>>(new Set());
  const [refreshing, setRefreshing] = useState(false);

  const loadMeta = async () => {
    setRefreshing(true);
    try {
      const [freshTasks, perfSettings] = await Promise.all([
        apiClient.listTransfers(),
        apiClient.getPerformanceSettings(),
      ]);
      onSyncTasks(freshTasks);
      setPerf(perfSettings);
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '刷新传输队列失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setRefreshing(false);
    }
  };

  useEffect(() => {
    void loadMeta();
  }, []);

  const mountName = (id: string) => mounts.find((m) => m.id === id)?.name ?? id.slice(0, 8);

  const visibleTasks = useMemo(
    () => tasks.filter((t) => !(t.status === 'completed' && hiddenCompletedIds.has(t.id))),
    [tasks, hiddenCompletedIds],
  );

  const counters = useMemo(() => {
    let active = 0;
    let completed = 0;
    let failed = 0;
    let upSpeed = 0;
    let downSpeed = 0;
    let memActiveBytes = 0;

    for (const t of visibleTasks) {
      if (t.status === 'running' || t.status === 'pending' || t.status === 'paused') {
        active += 1;
        if (isDownloadTask(t)) downSpeed += t.speed_bps ?? 0;
        else upSpeed += t.speed_bps ?? 0;
        if (t.source_mode === 'memory') {
          memActiveBytes += Math.max(0, t.total_bytes - t.done_bytes);
        }
      } else if (t.status === 'completed') {
        completed += 1;
      } else {
        failed += 1;
      }
    }
    return { active, completed, failed, upSpeed, downSpeed, memActiveBytes };
  }, [visibleTasks]);

  const filteredTasks = useMemo(() => {
    return visibleTasks.filter((t) => {
      const statusOk =
        statusFilter === 'active'
          ? t.status === 'running' || t.status === 'pending' || t.status === 'paused'
          : statusFilter === 'completed'
            ? t.status === 'completed'
            : t.status === 'failed' || t.stage === 'cancelled';
      if (!statusOk) return false;

      if (sourceFilter === 'all') return true;
      if (sourceFilter === 'mount_memory') return t.source_mode === 'memory';
      if (sourceFilter === 'local_stream') {
        return !isDownloadTask(t) && t.source_mode !== 'memory' && t.operator_type !== 'copy';
      }
      if (sourceFilter === 'download') return isDownloadTask(t);
      if (sourceFilter === 'copy') return t.operator_type === 'copy' || t.source_mode === 'disk_spool';
      return true;
    });
  }, [visibleTasks, statusFilter, sourceFilter]);

  const handleQuickSpeedLimit = async (kbps: number) => {
    if (!perf) return;
    try {
      const updated = await apiClient.updatePerformanceSettings({
        ...perf,
        max_download_speed_kbps: kbps,
        max_upload_speed_kbps: kbps,
      });
      setPerf(updated);
      pushToast({
        kind: 'success',
        title: kbps === 0 ? '已恢复全速传输（不限速）' : `全局上下行已限速至 ${kbps / 1024} MB/s`,
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '调整限速失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handleBatchPauseResume = async () => {
    const activeList = visibleTasks.filter(
      (t) => t.status === 'running' || t.status === 'pending' || t.status === 'paused',
    );
    if (activeList.length === 0) return;
    const hasRunning = activeList.some((t) => t.status === 'running' || t.status === 'pending');
    for (const t of activeList) {
      if (hasRunning && t.status !== 'paused') {
        await apiClient.pauseTransfer(t.id);
      } else if (!hasRunning && t.status === 'paused') {
        await apiClient.resumeTransfer(t.id);
      }
    }
    pushToast({
      kind: 'info',
      title: hasRunning ? '已暂停全部活跃任务' : '已恢复全部暂停任务',
    });
  };

  const handleClearCompleted = () => {
    const ids = visibleTasks.filter((t) => t.status === 'completed').map((t) => t.id);
    if (ids.length === 0) return;
    setHiddenCompletedIds((prev) => new Set([...prev, ...ids]));
    pushToast({ kind: 'info', title: `已清空 ${ids.length} 条已完成记录` });
  };

  const handleRetryTask = async (task: TransferTask) => {
    try {
      if (isDownloadTask(task) && task.src_path && task.dst_path) {
        await apiClient.downloadLocalFile(task.mount_id, task.src_path, task.dst_path);
        pushToast({ kind: 'success', title: `已重新加入并行下载队列` });
      } else if (task.source_mode !== 'memory' && task.src_path && task.dst_path) {
        const parent = task.dst_path.includes('/')
          ? task.dst_path.slice(0, task.dst_path.lastIndexOf('/')) || '/'
          : '/';
        await apiClient.uploadLocalPaths(task.mount_id, parent, [task.src_path]);
        pushToast({ kind: 'success', title: `已重新加入零落盘上传队列` });
      } else {
        pushToast({
          kind: 'warning',
          title: '纯内存临时任务无法自动重试',
          description: '请在访达重新写入或直接拖入软件窗口流式上传',
        });
      }
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '重试任务失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const memPoolCap = perf?.mount_upload_memory_pool_bytes ?? 1024 * 1024 * 1024;
  const memPoolPct =
    memPoolCap > 0 ? Math.min(100, Math.round((counters.memActiveBytes / memPoolCap) * 100)) : 0;
  const activeSpeedPreset =
    perf && perf.max_download_speed_kbps === perf.max_upload_speed_kbps
      ? perf.max_download_speed_kbps
      : -1;
  const hasRunningActive = visibleTasks.some(
    (t) => t.status === 'running' || t.status === 'pending',
  );

  return (
    <div className="space-y-5">
      {/* 顶部标题、全局限速胶囊与批量控制 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-3">
          <h1 className="text-2xl font-semibold tracking-tight text-ink-primary">传输中心</h1>
          <span className="inline-flex items-center gap-1.5 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-0.5 text-[11px] font-medium text-emerald-400">
            <span className="h-1.5 w-1.5 animate-pulse rounded-full bg-emerald-400" />
            64 KiB 实时推送
          </span>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          {/* 一键全局限速胶囊 */}
          <div className="inline-flex items-center rounded-lg border border-border-main bg-surface p-0.5">
            {QUICK_TRANSFER_SPEED_PRESETS.map((opt) => {
              const active = activeSpeedPreset === opt.value;
              return (
                <button
                  key={opt.value}
                  type="button"
                  onClick={() => void handleQuickSpeedLimit(opt.value)}
                  className={`rounded-md px-2.5 py-1 text-[11px] font-medium transition-colors ${
                    active
                      ? 'bg-sky-500/20 text-sky-400'
                      : 'text-ink-muted hover:text-ink-primary'
                  }`}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>

          <button
            type="button"
            disabled={counters.active === 0}
            onClick={() => void handleBatchPauseResume()}
            className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
          >
            {hasRunningActive ? <Pause className="h-3.5 w-3.5" /> : <Play className="h-3.5 w-3.5" />}
            {hasRunningActive ? '全部暂停' : '全部恢复'}
          </button>

          <button
            type="button"
            disabled={counters.completed === 0}
            onClick={handleClearCompleted}
            className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
          >
            <Trash2 className="h-3.5 w-3.5" />
            清空已完成
          </button>

          <button
            type="button"
            onClick={() => void loadMeta()}
            className="rounded-lg border border-border-strong bg-surface p-1.5 text-ink-secondary hover:bg-elevated hover:text-ink-primary"
            title="强制同步列表"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${refreshing ? 'animate-spin' : ''}`} />
          </button>
        </div>
      </div>

      {/* 3 张实时仪表卡片 */}
      <div className="grid grid-cols-1 gap-4 md:grid-cols-3">
        <div className="flex items-center justify-between gap-3 rounded-2xl border border-border-main bg-surface p-4">
          <div>
            <div className="flex items-center gap-1.5 text-xs text-ink-muted">
              <ArrowUpCircle className="h-3.5 w-3.5 text-sky-400" />
              实时上行速度（含挂载/直传）
            </div>
            <div className="mt-1.5 text-2xl font-semibold tabular-nums text-sky-400">
              {Math.max(counters.upSpeed, liveUploadBps ?? 0) > 0
                ? formatSpeed(Math.max(counters.upSpeed, liveUploadBps ?? 0))
                : '0 B/s'}
            </div>
          </div>
          <Sparkline values={uploadHistory} strokeColor="#38bdf8" fillId="cd-up-grad" />
        </div>

        <div className="flex items-center justify-between gap-3 rounded-2xl border border-border-main bg-surface p-4">
          <div>
            <div className="flex items-center gap-1.5 text-xs text-ink-muted">
              <ArrowDownCircle className="h-3.5 w-3.5 text-emerald-400" />
              实时下行速度（含观影/预热）
            </div>
            <div className="mt-1.5 text-2xl font-semibold tabular-nums text-emerald-400">
              {Math.max(counters.downSpeed, liveDownloadBps ?? 0) > 0
                ? formatSpeed(Math.max(counters.downSpeed, liveDownloadBps ?? 0))
                : '0 B/s'}
            </div>
          </div>
          <Sparkline values={downloadHistory} strokeColor="#34d399" fillId="cd-down-grad" />
        </div>

        <div className="flex flex-col justify-between rounded-2xl border border-border-main bg-surface p-4">
          <div className="flex items-center justify-between text-xs text-ink-muted">
            <span className="inline-flex items-center gap-1.5">
              <Cpu className="h-3.5 w-3.5 text-violet-400" />
              内存直传缓冲池
            </span>
            <span className="text-[11px] text-emerald-400">全链路 0 临时写盘</span>
          </div>
          <div className="mt-1.5 flex items-baseline gap-1.5 tabular-nums">
            <span className="text-xl font-semibold text-ink-primary">
              {formatBytes(counters.memActiveBytes)}
            </span>
            <span className="text-xs text-ink-muted">/ {formatBytes(memPoolCap)}</span>
          </div>
          <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-elevated">
            <div
              className="h-full rounded-full bg-violet-400 transition-all duration-200"
              style={{ width: `${Math.max(memPoolPct, counters.memActiveBytes > 0 ? 4 : 0)}%` }}
            />
          </div>
        </div>
      </div>

      {/* 状态分栏与来源过滤胶囊 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <SegmentedControl<StatusFilter>
          value={statusFilter}
          onChange={setStatusFilter}
          options={[
            { value: 'active', label: `进行中 (${counters.active})` },
            { value: 'completed', label: `已完成 (${counters.completed})` },
            { value: 'failed', label: `异常 / 已取消 (${counters.failed})` },
          ]}
        />

        <div className="flex flex-wrap items-center gap-1.5">
          {[
            { id: 'all' as const, label: '全部来源' },
            { id: 'mount_memory' as const, label: '挂载内存直传' },
            { id: 'local_stream' as const, label: '软件流式上传' },
            { id: 'download' as const, label: '并行下载' },
            { id: 'copy' as const, label: '跨云复制' },
          ].map((item) => {
            const active = sourceFilter === item.id;
            return (
              <button
                key={item.id}
                type="button"
                onClick={() => setSourceFilter(item.id)}
                className={`rounded-full border px-2.5 py-1 text-[11px] font-medium transition-colors ${
                  active
                    ? 'border-sky-400/60 bg-sky-500/18 text-sky-400'
                    : 'border-border-main bg-surface text-ink-muted hover:text-ink-primary'
                }`}
              >
                {item.label}
              </button>
            );
          })}
        </div>
      </div>

      {/* 任务卡片列表 */}
      {filteredTasks.length === 0 ? (
        <div className="rounded-2xl border border-dashed border-border-strong bg-surface/60 px-6 py-14 text-center text-xs text-ink-muted">
          {statusFilter === 'active'
            ? '当前没有进行中的传输任务。可在「文件空间」拖入文件/文件夹、按 ⌘V 粘贴，或在访达右键「快速操作」上传。'
            : '当前筛选条件下没有传输记录。'}
        </div>
      ) : (
        <div className="space-y-3">
          {filteredTasks.map((task) => {
            const pct =
              task.total_bytes > 0
                ? Math.min(100, Math.round((task.done_bytes / task.total_bytes) * 1000) / 10)
                : task.status === 'completed'
                  ? 100
                  : 0;
            const isActive =
              task.status === 'running' || task.status === 'pending' || task.status === 'paused';
            const isFailed = task.status === 'failed' || task.stage === 'cancelled';
            const badge = sourceBadge(task);
            const barColor = isFailed
              ? 'bg-rose-500'
              : task.status === 'completed'
                ? 'bg-emerald-400'
                : task.status === 'paused'
                  ? 'bg-amber-400'
                  : task.source_mode === 'memory'
                    ? 'bg-violet-400'
                    : isDownloadTask(task)
                      ? 'bg-emerald-400'
                      : 'bg-sky-400';

            return (
              <div
                key={task.id}
                className="rounded-2xl border border-border-main bg-surface p-4 transition-colors hover:border-border-strong"
              >
                <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
                  <div className="flex min-w-0 flex-wrap items-center gap-2">
                    <span className="max-w-md truncate font-medium text-ink-primary">
                      {isDownloadTask(task)
                        ? `${task.src_path} → ${task.dst_path}`
                        : task.dst_path}
                    </span>
                    <span className="rounded bg-elevated px-1.5 py-0.5 text-[11px] text-ink-secondary">
                      {mountName(task.mount_id)}
                    </span>
                    <span className={`rounded px-1.5 py-0.5 text-[11px] font-medium ${badge.className}`}>
                      {badge.text}
                    </span>
                    <span
                      className={`inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] font-medium ${
                        isFailed
                          ? 'bg-rose-500/18 text-rose-400'
                          : task.status === 'completed'
                            ? 'bg-emerald-500/18 text-emerald-400'
                            : 'bg-sky-500/15 text-sky-400'
                      }`}
                    >
                      {task.rapid_uploaded && <Zap className="h-3 w-3" />}
                      {stageLabel(task)}
                    </span>
                  </div>

                  <div className="flex items-center gap-2">
                    <span className="font-mono font-semibold tabular-nums text-ink-primary">
                      {pct.toFixed(1)}%
                    </span>
                    {isActive && (
                      <>
                        {task.status === 'paused' ? (
                          <button
                            type="button"
                            onClick={() => void apiClient.resumeTransfer(task.id)}
                            title="恢复传输"
                            className="rounded-lg border border-border-strong bg-subtle p-1.5 text-emerald-400 hover:bg-elevated"
                          >
                            <Play className="h-3 w-3" />
                          </button>
                        ) : (
                          <button
                            type="button"
                            onClick={() => void apiClient.pauseTransfer(task.id)}
                            title="暂停传输"
                            className="rounded-lg border border-border-strong bg-subtle p-1.5 text-amber-400 hover:bg-elevated"
                          >
                            <Pause className="h-3 w-3" />
                          </button>
                        )}
                        <button
                          type="button"
                          onClick={() => void apiClient.cancelTransfer(task.id)}
                          title="取消任务"
                          className="rounded-lg border border-rose-500/35 bg-rose-500/10 p-1.5 text-rose-400 hover:bg-rose-500/20"
                        >
                          <X className="h-3 w-3" />
                        </button>
                      </>
                    )}
                    {isFailed && (
                      <button
                        type="button"
                        onClick={() => void handleRetryTask(task)}
                        title="重试此任务"
                        className="inline-flex items-center gap-1 rounded-lg border border-sky-500/40 bg-sky-500/12 px-2 py-1 text-[11px] font-medium text-sky-400 hover:bg-sky-500/20"
                      >
                        <RotateCcw className="h-3 w-3" />
                        重试
                      </button>
                    )}
                  </div>
                </div>

                <div className="mt-2.5 h-1.5 w-full overflow-hidden rounded-full bg-elevated">
                  <div
                    className={`h-full rounded-full transition-all duration-150 ${barColor}`}
                    style={{ width: `${Math.min(100, pct)}%` }}
                  />
                </div>

                <div className="mt-2 flex flex-wrap items-center justify-between gap-2 text-[11px] tabular-nums text-ink-muted">
                  <span>
                    {formatBytes(task.done_bytes)} / {formatBytes(task.total_bytes)}
                    {isActive && (
                      <>
                        {' · '}速率{' '}
                        <span className="font-mono text-ink-primary">
                          {formatSpeed(task.speed_bps)}
                        </span>
                        {' · '}剩余{' '}
                        <span className="font-mono text-ink-primary">
                          {formatEta(task.eta_secs)}
                        </span>
                      </>
                    )}
                  </span>
                  {task.error && (
                    <span className="max-w-lg truncate text-rose-400">错误：{task.error}</span>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
