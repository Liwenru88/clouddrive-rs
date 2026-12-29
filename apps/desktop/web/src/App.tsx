import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  Activity,
  AlertTriangle,
  ArrowDown,
  ArrowLeftRight,
  ArrowUp,
  FolderOpen,
  HardDrive,
  HeartPulse,
  KeyRound,
  Power,
  Settings,
  Upload,
  X,
} from 'lucide-react';
import { apiClient, formatBytes, formatSpeed, isTauriRuntime } from './lib/api';
import { subscribeVfsEvents } from './lib/events';
import { applyTheme, loadPreferences, savePreferences } from './lib/preferences';
import type { MountConfig, RuntimeStatus, TransferTask, UiPreferences } from './lib/types';
import { CloudFolderPickerModal } from './components/business/CloudFolderPickerModal';
import { MountConfigDrawer } from './components/business/MountConfigDrawer';
import { ConfirmDialog, Modal } from './components/ui/Modal';
import { ToastProvider, useToast } from './components/ui/Toast';
import { DashboardPage } from './pages/DashboardPage';
import { MountsPage } from './pages/MountsPage';
import { BrowserPage } from './pages/BrowserPage';
import { TransfersPage } from './pages/TransfersPage';
import { SettingsPage, type SettingsSection } from './pages/SettingsPage';

type TabKey = 'dashboard' | 'mounts' | 'browser' | 'transfers' | 'settings';

interface RejectedNotice {
  mount_id: string;
  parent_path: string;
  file_name: string;
  observed_bytes: number;
  limit_bytes: number;
  reason: string;
}

const NAV_ITEMS: Array<{
  key: TabKey;
  label: string;
  icon: React.ComponentType<{ className?: string }>;
}> = [
  { key: 'dashboard', label: '概览', icon: Activity },
  { key: 'mounts', label: '网盘与挂载', icon: HardDrive },
  { key: 'browser', label: '文件空间', icon: FolderOpen },
  { key: 'transfers', label: '传输中心', icon: ArrowLeftRight },
  { key: 'settings', label: '缓存与设置', icon: Settings },
];

function upsertTaskList(prev: TransferTask[], incoming: TransferTask): TransferTask[] {
  const idx = prev.findIndex((t) => t.id === incoming.id);
  if (idx === -1) {
    return [incoming, ...prev].slice(0, 200);
  }
  const next = [...prev];
  next[idx] = incoming;
  return next;
}

function AppShell() {
  const { pushToast } = useToast();
  const [tab, setTab] = useState<TabKey>('dashboard');
  const [preferences, setPreferences] = useState<UiPreferences>(() => loadPreferences());

  const [tasks, setTasks] = useState<TransferTask[]>([]);
  const [mounts, setMounts] = useState<MountConfig[]>([]);
  const [runtimeStatus, setRuntimeStatus] = useState<RuntimeStatus | null>(null);
  const [uploadHistory, setUploadHistory] = useState<number[]>(() => new Array(16).fill(0));
  const [downloadHistory, setDownloadHistory] = useState<number[]>(() => new Array(16).fill(0));

  const [browserTarget, setBrowserTarget] = useState<{ mountId: string; path: string } | null>(
    null,
  );
  const [settingsInitialSection, setSettingsInitialSection] = useState<SettingsSection | null>(
    null,
  );
  const [rejectedNotice, setRejectedNotice] = useState<RejectedNotice | null>(null);
  const [cookieAlerts, setCookieAlerts] = useState<Record<string, string>>({});
  const [sourceStates, setSourceStates] = useState<
    Record<string, { state: string; reason: string }>
  >({});
  const [quickEditMount, setQuickEditMount] = useState<MountConfig | null>(null);
  const [quitConfirmOpen, setQuitConfirmOpen] = useState(false);

  // 访达右键 AskWindow 弹窗状态
  const [externalPaths, setExternalPaths] = useState<string[] | null>(null);
  const [extMountId, setExtMountId] = useState('');
  const [extDir, setExtDir] = useState('/');
  const [extDirPickerOpen, setExtDirPickerOpen] = useState(false);
  const [extSubmitting, setExtSubmitting] = useState(false);

  // 应用明暗主题
  useEffect(() => {
    return applyTheme(preferences.theme);
  }, [preferences.theme]);

  // 首次桌面端自动探测默认下载目录
  useEffect(() => {
    if (!isTauriRuntime() || preferences.defaultDownloadDir) return;
    void apiClient
      .getDefaultDownloadsDir()
      .then((dir) => {
        if (!dir) return;
        setPreferences((prev) => {
          if (prev.defaultDownloadDir) return prev;
          const next = { ...prev, defaultDownloadDir: dir };
          savePreferences(next);
          return next;
        });
      })
      .catch(() => {});
  }, [preferences.defaultDownloadDir]);

  const handleUpdatePreferences = useCallback((next: UiPreferences) => {
    setPreferences(next);
    savePreferences(next);
  }, []);

  const refreshMounts = useCallback(async () => {
    try {
      const list = await apiClient.listMounts();
      setMounts(list);
      if (list.length > 0) {
        setExtMountId((prev) => prev || list[0].id);
      }
    } catch {
      // 静默容错
    }
  }, []);

  useEffect(() => {
    void Promise.all([
      apiClient.listTransfers(),
      apiClient.listMounts(),
      apiClient.consumePendingUiState(),
    ])
      .then(([taskList, mountList, pending]) => {
        setTasks(taskList);
        setMounts(mountList);
        if (mountList.length > 0) {
          setExtMountId((prev) => prev || mountList[0].id);
        }
        if (pending) {
          if (
            pending.initial_route === 'dashboard' ||
            pending.initial_route === 'mounts' ||
            pending.initial_route === 'browser' ||
            pending.initial_route === 'transfers' ||
            pending.initial_route === 'settings'
          ) {
            setTab(pending.initial_route);
          }
          if (pending.external_upload_paths.length > 0) {
            setExternalPaths(pending.external_upload_paths);
          }
          if (pending.rejected_notice) {
            setRejectedNotice(pending.rejected_notice);
          }
          if (Object.keys(pending.cookie_alerts).length > 0) {
            setCookieAlerts(pending.cookie_alerts);
          }
          if (Object.keys(pending.source_faults).length > 0) {
            setSourceStates(pending.source_faults);
          }
        }
      })
      .catch(() => {});

    const unsub = subscribeVfsEvents((ev) => {
      if (ev.type === 'transfer_updated') {
        setTasks((prev) => upsertTaskList(prev, ev.task));
      } else if (ev.type === 'upload_rejected') {
        setRejectedNotice({
          mount_id: ev.mount_id,
          parent_path: ev.parent_path,
          file_name: ev.file_name,
          observed_bytes: ev.observed_bytes,
          limit_bytes: ev.limit_bytes,
          reason: ev.reason,
        });
      } else if (ev.type === 'cookie_expiring') {
        setCookieAlerts((prev) => ({ ...prev, [ev.mount_id]: ev.reason }));
        pushToast({
          kind: 'warning',
          title: '检测到云盘 Cookie 临期或失效',
          description: ev.reason,
        });
      } else if (ev.type === 'source_state_changed') {
        setSourceStates((prev) => ({
          ...prev,
          [ev.mount_id]: { state: ev.state, reason: ev.reason },
        }));
      } else if (ev.type === 'external_upload_requested') {
        setExternalPaths(ev.local_paths);
        void apiClient.listMounts().then((list) => {
          setMounts(list);
          if (list.length > 0) {
            setExtMountId((prev) => prev || list[0].id);
          }
        });
      } else if (ev.type === 'open_console_requested') {
        if (
          ev.route === 'dashboard' ||
          ev.route === 'mounts' ||
          ev.route === 'browser' ||
          ev.route === 'transfers' ||
          ev.route === 'settings'
        ) {
          setTab(ev.route);
        }
      } else if (ev.type === 'mount_changed') {
        void refreshMounts();
      } else if (ev.type === 'disk_space_low' && ev.degraded) {
        pushToast({
          kind: 'warning',
          title: '宿主机磁盘剩余空间低于安全红线',
          description: `剩余 ${formatBytes(ev.free_bytes)}（阈值 ${formatBytes(ev.threshold_bytes)}），已自动跳过正片缓存落盘并暂停后台预热`,
          actionLabel: '前往清理正片缓存',
          onAction: () => {
            setSettingsInitialSection('cache');
            setTab('settings');
          },
        });
      }
    });

    return unsub;
  }, [pushToast, refreshMounts]);

  const activeStats = useMemo(() => {
    let activeCount = 0;
    let totalSpeed = 0;
    let upSpeed = 0;
    let downSpeed = 0;
    for (const t of tasks) {
      if (t.status === 'running' || t.status === 'pending' || t.status === 'paused') {
        activeCount += 1;
        const spd = t.speed_bps ?? 0;
        totalSpeed += spd;
        if (t.operator_type === 'download' || t.task_type === 'download') {
          downSpeed += spd;
        } else {
          upSpeed += spd;
        }
      }
    }
    return { activeCount, totalSpeed, upSpeed, downSpeed };
  }, [tasks]);

  // 每 1 秒轻量轮询全链路实时上下行速率（覆盖流式播放、macFUSE、NFSv3、WebDAV、预热与传输队列）并驱动波形图
  useEffect(() => {
    let cancelled = false;
    const poll = () => {
      void apiClient
        .getStatus()
        .then((st) => {
          if (cancelled) return;
          setRuntimeStatus(st);
          const up = st.upload_speed_bps ?? 0;
          const down = st.download_speed_bps ?? 0;
          setUploadHistory((prev) => [...prev.slice(-19), up]);
          setDownloadHistory((prev) => [...prev.slice(-19), down]);
        })
        .catch(() => {
          if (cancelled) return;
          setUploadHistory((prev) => [...prev.slice(-19), 0]);
          setDownloadHistory((prev) => [...prev.slice(-19), 0]);
        });
    };
    poll();
    const timer = window.setInterval(poll, 1000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, []);

  const liveUploadBps = Math.max(runtimeStatus?.upload_speed_bps ?? 0, activeStats.upSpeed);
  const liveDownloadBps = Math.max(runtimeStatus?.download_speed_bps ?? 0, activeStats.downSpeed);

  const handleJumpToRejectedTarget = () => {
    if (!rejectedNotice) return;
    setBrowserTarget({ mountId: rejectedNotice.mount_id, path: rejectedNotice.parent_path });
    setTab('browser');
  };

  const handlePickAndUploadRejected = async () => {
    if (!rejectedNotice || !isTauriRuntime()) {
      handleJumpToRejectedTarget();
      return;
    }
    try {
      const picked = await apiClient.pickLocalPaths(false);
      if (picked.length === 0) return;
      const summary = await apiClient.uploadLocalPaths(
        rejectedNotice.mount_id,
        rejectedNotice.parent_path,
        picked,
      );
      setRejectedNotice(null);
      pushToast({
        kind: 'success',
        title: `已开始零落盘流式上传 ${summary.accepted_files} 个文件`,
        description: '可在传输中心查看 64 KiB 实时速率与剩余时间',
      });
      setTab('transfers');
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '流式上传入队失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handleConfirmExternalUpload = async () => {
    if (!externalPaths || externalPaths.length === 0 || !extMountId) return;
    setExtSubmitting(true);
    try {
      const summary = await apiClient.uploadLocalPaths(
        extMountId,
        extDir.trim() || '/',
        externalPaths,
      );
      setExternalPaths(null);
      pushToast({
        kind: 'success',
        title: '访达右键零落盘上传已启动',
        description: `${summary.accepted_files} 个文件 / ${summary.created_dirs} 个目录 → ${extDir}`,
      });
      setTab('transfers');
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '访达右键上传入队失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setExtSubmitting(false);
    }
  };

  const handleRecoverFaultMount = async (mountId: string) => {
    try {
      const res = await apiClient.checkMountHealth(mountId);
      if (res.ok) {
        setSourceStates((prev) => {
          const next = { ...prev };
          delete next[mountId];
          return next;
        });
        pushToast({ kind: 'success', title: '云源已恢复在线', description: res.message });
      } else {
        pushToast({ kind: 'warning', title: '测活仍异常', description: res.message });
      }
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '恢复检测失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const cookieAlertEntries = Object.entries(cookieAlerts);
  const faultEntries = Object.entries(sourceStates).filter(
    ([, v]) => v.state !== 'available' && v.state !== 'ok',
  );
  const extMountName = mounts.find((m) => m.id === extMountId)?.name ?? '请选择云盘';

  return (
    <div className="flex h-screen overflow-hidden bg-canvas text-ink-primary">
      {/* 左侧主导航栏 */}
      <aside className="flex w-56 shrink-0 flex-col border-r border-border-main bg-sidebar px-3.5 py-4">
        <div className="mb-6 flex items-center gap-2.5 px-2">
          <img
            src="/favicon.png"
            alt="SkyDock"
            className="h-9 w-9 shrink-0 rounded-lg object-contain"
          />
          <div className="min-w-0">
            <div className="truncate text-sm font-semibold text-ink-primary">SkyDock</div>
            <div className="text-[11px] text-ink-muted">
              {isTauriRuntime() ? 'macOS 桌面版' : 'Web 控制台'}
            </div>
          </div>
        </div>

        <nav className="space-y-1">
          {NAV_ITEMS.map(({ key, label, icon: Icon }) => {
            const active = tab === key;
            return (
              <button
                key={key}
                type="button"
                onClick={() => setTab(key)}
                className={`flex w-full items-center justify-between gap-2 rounded-xl px-3 py-2 text-left text-xs font-medium transition-all ${
                  active
                    ? 'bg-sky-500/16 text-sky-400 shadow-xs ring-1 ring-sky-400/25'
                    : 'text-ink-secondary hover:bg-surface/70 hover:text-ink-primary'
                }`}
              >
                <span className="inline-flex items-center gap-2.5">
                  <Icon className="h-4 w-4 shrink-0" />
                  <span>{label}</span>
                </span>
                {key === 'transfers' && activeStats.activeCount > 0 && (
                  <span className="inline-flex items-center gap-1 rounded-full bg-sky-500/20 px-2 py-0.5 font-mono text-[10px] font-semibold tabular-nums text-sky-400">
                    {activeStats.activeCount}
                    {activeStats.totalSpeed > 0 ? ` · ${formatSpeed(activeStats.totalSpeed)}` : ''}
                  </span>
                )}
              </button>
            );
          })}
        </nav>

        <div className="mt-auto space-y-2">
          {/* 全站常驻实时上行/下行速率面板（覆盖流式播放、挂载、预热与传输队列） */}
          <button
            type="button"
            onClick={() => setTab('transfers')}
            title="点击打开传输中心查看实时波形与任务详情"
            className="w-full rounded-xl border border-border-main bg-surface/80 px-3 py-2.5 text-left hover:border-border-strong hover:bg-elevated/60"
          >
            <div className="flex items-center justify-between text-[10px] font-medium text-ink-muted">
              <span>实时网络速率</span>
              <span
                className={`h-1.5 w-1.5 rounded-full ${
                  liveUploadBps > 0 || liveDownloadBps > 0
                    ? 'animate-pulse bg-emerald-400'
                    : 'bg-ink-muted/50'
                }`}
              />
            </div>
            <div className="mt-1.5 grid grid-cols-2 gap-1.5 font-mono text-[11px] font-semibold tabular-nums">
              <div className="inline-flex min-w-0 items-center gap-1 text-sky-400">
                <ArrowUp className="h-3 w-3 shrink-0" />
                <span className="truncate">
                  {liveUploadBps > 0 ? formatSpeed(liveUploadBps) : '0 B/s'}
                </span>
              </div>
              <div className="inline-flex min-w-0 items-center gap-1 text-emerald-400">
                <ArrowDown className="h-3 w-3 shrink-0" />
                <span className="truncate">
                  {liveDownloadBps > 0 ? formatSpeed(liveDownloadBps) : '0 B/s'}
                </span>
              </div>
            </div>
          </button>

          <div className="rounded-xl border border-emerald-500/25 bg-emerald-500/8 px-3 py-2.5">
            <div className="flex items-center gap-2 text-[11px] font-medium text-emerald-400">
              <span className="h-2 w-2 rounded-full bg-emerald-400" />
              微内核运行中 · 零落盘
            </div>
            <div className="mt-1 text-[10px] leading-relaxed text-ink-muted">
              关闭窗口自动释放页面进程，后台核心持续挂载
            </div>
          </div>
          {isTauriRuntime() && (
            <button
              type="button"
              onClick={() => setQuitConfirmOpen(true)}
              className="flex w-full items-center justify-center gap-1.5 rounded-xl border border-rose-500/25 bg-surface/60 px-3 py-2 text-[11px] font-medium text-rose-400 transition-colors hover:border-rose-500/45 hover:bg-rose-500/10"
            >
              <Power className="h-3.5 w-3.5" />
              彻底退出后台服务
            </button>
          )}
        </div>
      </aside>

      {/* 右侧主视图区 */}
      <main className="relative flex-1 overflow-y-auto px-6 py-6 md:px-8">
        <div className="mx-auto max-w-6xl space-y-4">
          {/* 告警 1：挂载盘超大文件拒收引导条 */}
          {rejectedNotice && (
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-amber-500/45 bg-amber-500/10 px-4 py-3 text-xs">
              <div className="flex items-start gap-2.5">
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-400" />
                <div className="space-y-0.5">
                  <div className="font-semibold text-ink-primary">
                    已拦截超大文件挂载盘写入：「{rejectedNotice.file_name}」（已达{' '}
                    {formatBytes(rejectedNotice.observed_bytes)} / 上限{' '}
                    {formatBytes(rejectedNotice.limit_bytes)}）
                  </div>
                  <div className="text-ink-secondary">{rejectedNotice.reason}</div>
                </div>
              </div>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={handleJumpToRejectedTarget}
                  className="rounded-lg border border-amber-400/50 bg-amber-500/15 px-2.5 py-1.5 font-medium text-amber-300 hover:bg-amber-500/25"
                >
                  打开目标目录拖入
                </button>
                {isTauriRuntime() && (
                  <button
                    type="button"
                    onClick={() => void handlePickAndUploadRejected()}
                    className="inline-flex items-center gap-1 rounded-lg bg-amber-400 px-2.5 py-1.5 font-semibold text-slate-950 hover:bg-amber-300"
                  >
                    <Upload className="h-3.5 w-3.5" />
                    选择文件流式上传
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => setRejectedNotice(null)}
                  className="rounded p-1 text-ink-muted hover:bg-elevated"
                >
                  <X className="h-4 w-4" />
                </button>
              </div>
            </div>
          )}

          {/* 告警 2：Cookie 临期或失效一键修复条 */}
          {cookieAlertEntries.map(([mountId, reason]) => {
            const targetMount = mounts.find((m) => m.id === mountId);
            return (
              <div
                key={`cookie-${mountId}`}
                className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-rose-500/45 bg-rose-500/10 px-4 py-3 text-xs"
              >
                <div className="flex items-start gap-2.5">
                  <KeyRound className="mt-0.5 h-4 w-4 shrink-0 text-rose-400" />
                  <div>
                    <div className="font-semibold text-ink-primary">
                      存储源「{targetMount?.name ?? mountId}」Cookie 临期或认证失效
                    </div>
                    <div className="text-ink-secondary">{reason}</div>
                  </div>
                </div>
                <div className="flex items-center gap-2">
                  {targetMount && (
                    <button
                      type="button"
                      onClick={() => setQuickEditMount(targetMount)}
                      className="rounded-lg bg-rose-500 px-3 py-1.5 font-semibold text-white hover:bg-rose-400"
                    >
                      立即无损更新 Cookie
                    </button>
                  )}
                  <button
                    type="button"
                    onClick={() =>
                      setCookieAlerts((prev) => {
                        const next = { ...prev };
                        delete next[mountId];
                        return next;
                      })
                    }
                    className="rounded p-1 text-ink-muted hover:bg-elevated"
                  >
                    <X className="h-4 w-4" />
                  </button>
                </div>
              </div>
            );
          })}

          {/* 告警 3：云源熔断冷却提醒 */}
          {faultEntries.map(([mountId, info]) => {
            const targetMount = mounts.find((m) => m.id === mountId);
            return (
              <div
                key={`fault-${mountId}`}
                className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-amber-500/40 bg-amber-500/10 px-4 py-2.5 text-xs"
              >
                <div className="flex items-center gap-2">
                  <AlertTriangle className="h-4 w-4 shrink-0 text-amber-400" />
                  <span>
                    存储源「{targetMount?.name ?? mountId}」处于熔断冷却态：{info.reason}
                  </span>
                </div>
                <button
                  type="button"
                  onClick={() => void handleRecoverFaultMount(mountId)}
                  className="inline-flex items-center gap-1 rounded-lg border border-amber-400/50 bg-amber-500/15 px-2.5 py-1 font-medium text-amber-300 hover:bg-amber-500/25"
                >
                  <HeartPulse className="h-3.5 w-3.5" />
                  立即测活恢复
                </button>
              </div>
            );
          })}

          {/* 五大页面路由 */}
          {tab === 'dashboard' && (
            <DashboardPage
              mounts={mounts}
              tasks={tasks}
              liveUploadBps={liveUploadBps}
              liveDownloadBps={liveDownloadBps}
              sourceStates={sourceStates}
              onNavigate={setTab}
              onOpenWarmupCenter={() => {
                setSettingsInitialSection('cache');
                setTab('settings');
              }}
              onOpenBrowserMount={(mountId) => {
                setBrowserTarget({ mountId, path: '/' });
                setTab('browser');
              }}
            />
          )}

          {tab === 'mounts' && (
            <MountsPage
              mounts={mounts}
              sourceStates={sourceStates}
              cookieAlerts={cookieAlerts}
              onMountsChanged={refreshMounts}
              onOpenBrowserMount={(mountId) => {
                setBrowserTarget({ mountId, path: '/' });
                setTab('browser');
              }}
              onClearMountAlert={(mountId) => {
                void apiClient.clearMountAlerts(mountId);
                setCookieAlerts((prev) => {
                  const next = { ...prev };
                  delete next[mountId];
                  return next;
                });
                setSourceStates((prev) => {
                  const next = { ...prev };
                  delete next[mountId];
                  return next;
                });
              }}
            />
          )}

          {tab === 'browser' && (
            <BrowserPage
              mounts={mounts}
              preferences={preferences}
              initialTarget={browserTarget}
              onClearInitialTarget={() => setBrowserTarget(null)}
              onSwitchToTransfers={() => setTab('transfers')}
              onSwitchToMounts={() => setTab('mounts')}
              onSwitchToWarmup={() => {
                setSettingsInitialSection('cache');
                setTab('settings');
              }}
            />
          )}

          {tab === 'transfers' && (
            <TransfersPage
              mounts={mounts}
              tasks={tasks}
              liveUploadBps={liveUploadBps}
              liveDownloadBps={liveDownloadBps}
              uploadHistory={uploadHistory}
              downloadHistory={downloadHistory}
              onSyncTasks={setTasks}
            />
          )}

          {tab === 'settings' && (
            <SettingsPage
              mounts={mounts}
              preferences={preferences}
              initialSection={settingsInitialSection}
              onConsumeInitialSection={() => setSettingsInitialSection(null)}
              onUpdatePreferences={handleUpdatePreferences}
              onMountsChanged={refreshMounts}
            />
          )}
        </div>

        {/* 右下角迷你活跃传输浮条（非传输中心页显示） */}
        {tab !== 'transfers' && activeStats.activeCount > 0 && (
          <button
            type="button"
            onClick={() => setTab('transfers')}
            className="fixed right-6 bottom-5 z-30 flex items-center gap-3 rounded-xl border border-sky-400/40 bg-surface/95 px-4 py-2.5 text-left shadow-xl backdrop-blur-md transition-transform hover:-translate-y-0.5"
          >
            <Upload className="h-4 w-4 animate-pulse text-sky-400" />
            <div>
              <div className="text-xs font-semibold tabular-nums text-ink-primary">
                正在传输 {activeStats.activeCount} 个任务 · {formatSpeed(activeStats.totalSpeed)}
              </div>
              <div className="mt-1 h-1 w-40 overflow-hidden rounded-full bg-elevated">
                <div className="h-full w-2/3 animate-pulse rounded-full bg-sky-400" />
              </div>
            </div>
          </button>
        )}
      </main>

      {/* 快速更新 Cookie 抽屉（响应顶部 Cookie 过期告警） */}
      <MountConfigDrawer
        mount={quickEditMount}
        initialTab="basic"
        onClose={() => setQuickEditMount(null)}
        onSaved={(updated) => {
          setCookieAlerts((prev) => {
            const next = { ...prev };
            delete next[updated.id];
            return next;
          });
          void refreshMounts();
        }}
      />

      {/* 访达右键 AskWindow 模式确认目标弹窗（可视化选目录） */}
      <Modal
        open={Boolean(externalPaths && externalPaths.length > 0)}
        title={`访达右键零落盘流式上传（${externalPaths?.length ?? 0} 项）`}
        subtitle="原文件直接流式上传，0 临时盘写入，支持 64 KiB 实时进度"
        icon={<Upload className="h-5 w-5 text-sky-400" />}
        size="md"
        onClose={() => setExternalPaths(null)}
        footer={
          <>
            <button
              type="button"
              onClick={() => setExternalPaths(null)}
              className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs text-ink-secondary hover:bg-elevated"
            >
              取消
            </button>
            <button
              type="button"
              disabled={!extMountId || extSubmitting}
              onClick={() => void handleConfirmExternalUpload()}
              className="rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-semibold text-slate-950 hover:bg-sky-400 disabled:opacity-40"
            >
              {extSubmitting ? '正在入队…' : '立即开始零落盘流式上传'}
            </button>
          </>
        }
      >
        <div className="space-y-4">
          <div className="max-h-36 space-y-1 overflow-y-auto rounded-xl border border-border-main bg-subtle/70 p-2.5 text-xs text-ink-secondary">
            {(externalPaths ?? []).map((p) => (
              <div key={p} className="truncate font-mono">
                {p}
              </div>
            ))}
          </div>

          <div className="space-y-1.5">
            <span className="text-xs font-medium text-ink-primary">目标云盘与目录</span>
            <div className="flex items-center gap-2">
              <div className="flex-1 truncate rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary">
                <span className="font-medium text-sky-400">{extMountName}</span>
                <span className="mx-1 text-ink-muted">:</span>
                <span className="font-mono">{extDir}</span>
              </div>
              <button
                type="button"
                disabled={mounts.length === 0}
                onClick={() => setExtDirPickerOpen(true)}
                className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs font-medium text-ink-primary hover:border-sky-400/60"
              >
                <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                浏览选择…
              </button>
            </div>
          </div>
        </div>
      </Modal>

      <CloudFolderPickerModal
        open={extDirPickerOpen}
        title="选择访达右键上传目标目录"
        mounts={mounts}
        initialMountId={extMountId}
        initialPath={extDir}
        onConfirm={(mid, path) => {
          setExtMountId(mid);
          setExtDir(path);
          setExtDirPickerOpen(false);
        }}
        onClose={() => setExtDirPickerOpen(false)}
      />

      <ConfirmDialog
        open={quitConfirmOpen}
        title="彻底退出 SkyDock 后台服务？"
        description="将安全卸载全部已挂载的本地磁盘并停止 Rust 后台微内核服务。若仅需关闭界面释放内存，直接点击窗口左上角红色关闭按钮即可。"
        confirmLabel="安全卸载并退出"
        danger
        onConfirm={() => void apiClient.quitApplication()}
        onClose={() => setQuitConfirmOpen(false)}
      />
    </div>
  );
}

export function App() {
  return (
    <ToastProvider>
      <AppShell />
    </ToastProvider>
  );
}
