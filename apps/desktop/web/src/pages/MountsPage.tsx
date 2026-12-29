import { useEffect, useState } from 'react';
import {
  AlertTriangle,
  CheckCircle2,
  Cloud,
  Copy,
  ExternalLink,
  FolderOpen,
  HardDrive,
  HeartPulse,
  KeyRound,
  Lock,
  Network,
  PencilLine,
  Plus,
  RefreshCw,
  SlidersHorizontal,
  Trash2,
  Unplug,
} from 'lucide-react';
import { apiClient, formatBytes, isTauriRuntime } from '../lib/api';
import { LAN_NFS_PORT_PRESETS } from '../lib/presets';
import type {
  BackendProbe,
  LanNfsStatus,
  MountConfig,
  OsMountBackendKind,
  OsMountSession,
  ProviderHealth,
  SystemPerformanceSettings,
} from '../lib/types';
import { AddMountModal } from '../components/business/AddMountModal';
import { CreateOsMountModal } from '../components/business/CreateOsMountModal';
import {
  MountConfigDrawer,
  type MountConfigTab,
} from '../components/business/MountConfigDrawer';
import { ConfirmDialog } from '../components/ui/Modal';
import { PresetPillGroup } from '../components/ui/PresetPillGroup';
import { SegmentedControl } from '../components/ui/SegmentedControl';
import { ToggleSwitch } from '../components/ui/ToggleSwitch';
import { useToast } from '../components/ui/Toast';

interface MountsPageProps {
  mounts: MountConfig[];
  sourceStates: Record<string, { state: string; reason: string }>;
  cookieAlerts: Record<string, string>;
  onMountsChanged: () => Promise<void> | void;
  onOpenBrowserMount: (mountId: string) => void;
  onClearMountAlert?: (mountId: string) => void;
}

export function MountsPage({
  mounts,
  sourceStates,
  cookieAlerts,
  onMountsChanged,
  onOpenBrowserMount,
  onClearMountAlert,
}: MountsPageProps) {
  const { pushToast } = useToast();
  const [probes, setProbes] = useState<BackendProbe[]>([]);
  const [osMounts, setOsMounts] = useState<OsMountSession[]>([]);
  const [perf, setPerf] = useState<SystemPerformanceSettings | null>(null);
  const [lanNfs, setLanNfs] = useState<LanNfsStatus | null>(null);
  const [lanNfsBusy, setLanNfsBusy] = useState(false);
  const [healthMap, setHealthMap] = useState<Record<string, ProviderHealth>>({});
  const [checkingId, setCheckingId] = useState<string | null>(null);

  // 弹窗与抽屉状态
  const [addMountOpen, setAddMountOpen] = useState(false);
  const [createOsOpen, setCreateOsOpen] = useState(false);
  const [createOsBackend, setCreateOsBackend] = useState<OsMountBackendKind | undefined>(undefined);
  const [createOsSourceId, setCreateOsSourceId] = useState<string | undefined>(undefined);
  const [drawerState, setDrawerState] = useState<{
    mount: MountConfig;
    tab: MountConfigTab;
  } | null>(null);

  // 确认弹窗状态
  const [confirmDeleteMount, setConfirmDeleteMount] = useState<MountConfig | null>(null);
  const [confirmUnmount, setConfirmUnmount] = useState<OsMountSession | null>(null);
  const [confirmToggleRw, setConfirmToggleRw] = useState<{
    session: OsMountSession;
    nextReadOnly: boolean;
  } | null>(null);
  const [actionBusy, setActionBusy] = useState(false);

  const loadLocalState = async () => {
    try {
      const [probeList, osList, perfSettings, lanNfsRes] = await Promise.all([
        apiClient.probeOsMountBackends(),
        apiClient.listOsMounts(),
        apiClient.getPerformanceSettings(),
        apiClient.getLanNfsStatus(),
      ]);
      setProbes(probeList);
      setOsMounts(osList);
      setPerf(perfSettings);
      setLanNfs(lanNfsRes);
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '加载本地挂载状态失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  useEffect(() => {
    void loadLocalState();
  }, []);

  const mountMaxFileBytes = perf?.mount_upload_max_file_bytes ?? 256 * 1024 * 1024;

  const handleToggleMountEnabled = async (mount: MountConfig, nextEnabled: boolean) => {
    try {
      await apiClient.updateMount(mount.id, { enabled: nextEnabled });
      await onMountsChanged();
      pushToast({
        kind: 'success',
        title: nextEnabled ? `已启用「${mount.name}」` : `已停用「${mount.name}」`,
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '切换存储源状态失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handleHealthCheck = async (mount: MountConfig) => {
    setCheckingId(mount.id);
    try {
      const res = await apiClient.checkMountHealth(mount.id);
      setHealthMap((prev) => ({ ...prev, [mount.id]: res }));
      if (res.ok) {
        onClearMountAlert?.(mount.id);
      }
      pushToast({
        kind: res.ok ? 'success' : 'warning',
        title: res.ok ? `「${mount.name}」连通正常` : `「${mount.name}」测活异常`,
        description: res.message,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setHealthMap((prev) => ({ ...prev, [mount.id]: { ok: false, message: msg } }));
      pushToast({ kind: 'error', title: `「${mount.name}」测活失败`, description: msg });
    } finally {
      setCheckingId(null);
    }
  };

  const handleDeleteMountConfirmed = async () => {
    if (!confirmDeleteMount) return;
    setActionBusy(true);
    try {
      await apiClient.deleteMount(confirmDeleteMount.id);
      pushToast({ kind: 'success', title: `已移除存储源「${confirmDeleteMount.name}」` });
      setConfirmDeleteMount(null);
      await onMountsChanged();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '移除存储源失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setActionBusy(false);
    }
  };

  const handleUnmountConfirmed = async () => {
    if (!confirmUnmount) return;
    setActionBusy(true);
    try {
      await apiClient.unmountLocal(confirmUnmount.id);
      pushToast({ kind: 'success', title: `已安全卸载「${confirmUnmount.volume_name}」` });
      setConfirmUnmount(null);
      await loadLocalState();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '卸载本地磁盘失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setActionBusy(false);
    }
  };

  const handleUpdateLanNfs = async (patch: Partial<SystemPerformanceSettings>) => {
    if (!perf) return;
    setLanNfsBusy(true);
    try {
      const updated = await apiClient.updatePerformanceSettings({ ...perf, ...patch });
      setPerf(updated);
      const nextStatus = await apiClient.getLanNfsStatus();
      setLanNfs(nextStatus);
      pushToast({
        kind: nextStatus.error ? 'warning' : 'success',
        title: nextStatus.error
          ? '局域网 NFSv3 启动失败'
          : updated.lan_nfs_enabled
            ? `局域网只读 NFSv3 共享已监听 :${nextStatus.port}`
            : '已停止局域网只读 NFSv3 共享',
        description: nextStatus.error ?? undefined,
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '更新局域网 NFSv3 配置失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setLanNfsBusy(false);
    }
  };

  const handleRemountSession = async (session: OsMountSession, readOnlyOverride?: boolean) => {
    setActionBusy(true);
    try {
      if (session.status === 'mounted') {
        await apiClient.unmountLocal(session.id);
      } else {
        // 先清理旧会话记录避免同路径冲突
        await apiClient.unmountLocal(session.id).catch(() => {});
      }
      const next = await apiClient.mountToLocal({
        source_mount_id: session.source_mount_id ?? null,
        backend: session.backend,
        local_dir: session.local_dir,
        volume_name: session.volume_name,
        read_only: readOnlyOverride ?? session.read_only,
        auto_mount: session.auto_mount,
        ignore_macos_junk: session.ignore_macos_junk,
        allow_other: session.allow_other ?? false,
      });
      pushToast({
        kind: 'success',
        title: `已重新挂载「${next.volume_name}」`,
        description: `${next.local_dir}（${next.read_only ? '只读保护' : '可读写模式'}）`,
      });
      setConfirmToggleRw(null);
      await loadLocalState();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '重新挂载失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setActionBusy(false);
    }
  };

  const backendBadgeLabel = (backend: OsMountBackendKind) => {
    switch (backend) {
      case 'nfs':
        return 'NFSv3';
      case 'fuse':
        return 'macFUSE';
      case 'webdav_mount':
        return 'WebDAV';
    }
  };

  return (
    <div className="space-y-7">
      {/* 顶部标题与两大高频新建入口 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-2xl font-semibold tracking-tight text-ink-primary">网盘与挂载</h1>
          <p className="mt-1 text-xs text-ink-muted">
            管理云盘存储源与本机真实磁盘挂载，所有后端能力一站式配置与切换
          </p>
        </div>

        <div className="flex items-center gap-2.5">
          <button
            type="button"
            onClick={() => setAddMountOpen(true)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3.5 py-2 text-xs font-medium text-ink-primary hover:bg-elevated"
          >
            <Plus className="h-3.5 w-3.5 text-sky-400" />
            添加云盘
          </button>
          <button
            type="button"
            onClick={() => {
              setCreateOsBackend(undefined);
              setCreateOsSourceId(undefined);
              setCreateOsOpen(true);
            }}
            className="inline-flex items-center gap-1.5 rounded-lg bg-sky-500 px-3.5 py-2 text-xs font-semibold text-slate-950 hover:bg-sky-400"
          >
            <HardDrive className="h-3.5 w-3.5" />
            挂载到本地
          </button>
        </div>
      </div>

      {/* ==================== 上半区：本地挂载磁盘 ==================== */}
      <section className="space-y-3.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h2 className="text-sm font-semibold text-ink-primary">
            本地挂载磁盘（{osMounts.length}）
          </h2>

          {/* 三后端可点选状态灯条 */}
          <div className="flex flex-wrap items-center gap-2">
            {probes.map((probe) => (
              <button
                key={probe.backend}
                type="button"
                onClick={() => {
                  if (probe.available) {
                    setCreateOsBackend(probe.backend);
                    setCreateOsSourceId(undefined);
                    setCreateOsOpen(true);
                  } else if (probe.install_hint) {
                    void navigator.clipboard.writeText('brew install --cask macfuse');
                    pushToast({
                      kind: 'warning',
                      title: `${probe.label} 尚未安装`,
                      description: `已复制安装命令：brew install --cask macfuse`,
                    });
                  }
                }}
                title={probe.summary}
                className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-[11px] font-medium transition-colors ${
                  probe.available
                    ? 'border-emerald-500/30 bg-emerald-500/8 text-ink-secondary hover:border-sky-400/60 hover:text-ink-primary'
                    : 'border-border-main bg-subtle/60 text-ink-muted hover:border-amber-400/50'
                }`}
              >
                <span
                  className={`h-1.5 w-1.5 rounded-full ${
                    probe.available ? 'bg-emerald-400' : 'bg-slate-500'
                  }`}
                />
                <span>
                  {backendBadgeLabel(probe.backend)} · {probe.available ? '就绪' : '未安装'}
                </span>
                {!probe.available && probe.install_hint && (
                  <Copy className="h-2.5 w-2.5 text-amber-400" />
                )}
              </button>
            ))}
          </div>
        </div>

        {osMounts.length === 0 ? (
          <div className="flex flex-col items-center justify-center rounded-2xl border border-dashed border-border-strong bg-surface/60 px-6 py-10 text-center">
            <HardDrive className="h-8 w-8 text-sky-400/70" />
            <div className="mt-2.5 text-sm font-medium text-ink-primary">
              还没有活跃的本地磁盘挂载
            </div>
            <p className="mt-1 max-w-md text-xs text-ink-muted">
              点击右上角「挂载到本地」，任选 NFSv3 免驱动或 macFUSE 原生磁盘，把云盘映射为本机目录。
            </p>
            <button
              type="button"
              onClick={() => {
                setCreateOsBackend(undefined);
                setCreateOsSourceId(undefined);
                setCreateOsOpen(true);
              }}
              className="mt-4 inline-flex items-center gap-1.5 rounded-lg bg-sky-500 px-4 py-2 text-xs font-semibold text-slate-950 hover:bg-sky-400"
            >
              <Plus className="h-3.5 w-3.5" />
              立即挂载本地磁盘
            </button>
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
            {osMounts.map((s) => {
              const sourceMount = mounts.find((m) => m.id === s.source_mount_id);
              const isMounted = s.status === 'mounted';
              return (
                <div
                  key={s.id}
                  className="flex flex-col justify-between gap-4 rounded-2xl border border-border-main bg-surface p-4.5 transition-colors hover:border-border-strong"
                >
                  <div className="space-y-3">
                    <div className="flex items-start justify-between gap-2">
                      <div className="flex items-start gap-2.5 min-w-0">
                        <div className="mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-sky-500/15 text-sky-400">
                          <HardDrive className="h-4.5 w-4.5" />
                        </div>
                        <div className="min-w-0">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="truncate text-sm font-semibold text-ink-primary">
                              {s.volume_name}
                            </span>
                            <span
                              className={`inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium ${
                                isMounted
                                  ? 'bg-emerald-500/15 text-emerald-400'
                                  : 'bg-amber-500/15 text-amber-400'
                              }`}
                            >
                              {isMounted ? '已挂载' : s.status === 'error' ? '异常' : '未挂载'}
                            </span>
                          </div>
                          <div className="mt-0.5 truncate font-mono text-xs text-sky-400">
                            {s.local_dir}
                          </div>
                        </div>
                      </div>

                      <span className="shrink-0 rounded-md border border-border-main bg-subtle px-2 py-0.5 text-[11px] font-medium text-ink-secondary">
                        {backendBadgeLabel(s.backend)}
                      </span>
                    </div>

                    {/* 内联读写分段切换器 */}
                    <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border-main bg-subtle/50 px-3 py-2">
                      <SegmentedControl<'ro' | 'rw'>
                        size="xs"
                        value={s.read_only ? 'ro' : 'rw'}
                        onChange={(mode) => {
                          const nextRo = mode === 'ro';
                          if (nextRo === s.read_only) return;
                          setConfirmToggleRw({ session: s, nextReadOnly: nextRo });
                        }}
                        options={[
                          { value: 'ro', label: '只读', icon: <Lock className="h-3 w-3" /> },
                          { value: 'rw', label: '可读写', icon: <PencilLine className="h-3 w-3" /> },
                        ]}
                      />
                      <span className="text-[11px] text-ink-muted">
                        {s.read_only
                          ? '防误删保护'
                          : `${formatBytes(mountMaxFileBytes)} 内纯内存直传`}
                      </span>
                    </div>

                    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-ink-muted">
                      <span>源：{sourceMount ? sourceMount.name : '全部聚合根目录'}</span>
                      {s.auto_mount && <span>· 启动自动恢复</span>}
                      {s.ignore_macos_junk && <span>· 过滤隐藏文件</span>}
                      {s.allow_other && (
                        <span className="text-emerald-400">· 已开放 SMB / 多用户共享</span>
                      )}
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-2 border-t border-border-main pt-3">
                    {isTauriRuntime() && isMounted && (
                      <button
                        type="button"
                        onClick={() => void apiClient.openInFinder(s.local_dir)}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink-primary hover:border-sky-400/60"
                      >
                        <ExternalLink className="h-3.5 w-3.5 text-sky-400" />
                        访达打开
                      </button>
                    )}
                    <button
                      type="button"
                      disabled={actionBusy}
                      onClick={() => void handleRemountSession(s)}
                      className={`inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium ${
                        isMounted
                          ? 'border border-border-strong bg-surface text-ink-secondary hover:bg-elevated hover:text-ink-primary'
                          : 'bg-sky-500 text-slate-950 hover:bg-sky-400'
                      }`}
                    >
                      <RefreshCw className="h-3.5 w-3.5" />
                      {isMounted ? '重新挂载' : '立即挂载'}
                    </button>
                    <button
                      type="button"
                      onClick={() => setConfirmUnmount(s)}
                      className="ml-auto inline-flex items-center gap-1.5 rounded-lg border border-rose-500/35 bg-rose-500/8 px-3 py-1.5 text-xs font-medium text-rose-400 hover:bg-rose-500/18"
                    >
                      <Unplug className="h-3.5 w-3.5" />
                      {isMounted ? '卸载' : '删除记录'}
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </section>

      {/* ==================== 中部：局域网只读 NFSv3 共享网关 ==================== */}
      {perf && (
        <section className="space-y-4 rounded-2xl border border-border-main bg-surface p-5">
          <div className="flex flex-wrap items-start justify-between gap-3">
            <div className="flex items-start gap-3">
              <div className="mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-emerald-500/15 text-emerald-400">
                <Network className="h-4.5 w-4.5" />
              </div>
              <div>
                <div className="flex flex-wrap items-center gap-2">
                  <h2 className="text-sm font-semibold text-ink-primary">
                    局域网只读 NFSv3 媒体共享
                  </h2>
                  <span
                    className={`inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium ${
                      lanNfs?.running
                        ? 'bg-emerald-500/15 text-emerald-400'
                        : lanNfs?.error
                          ? 'bg-rose-500/15 text-rose-400'
                          : 'bg-elevated text-ink-muted'
                    }`}
                  >
                    {lanNfs?.running
                      ? `已开启 · :${lanNfs.port}`
                      : lanNfs?.error
                        ? '监听异常'
                        : '未开启'}
                  </span>
                  <span className="rounded bg-subtle px-1.5 py-0.5 text-[10px] text-ink-muted">
                    强制只读保护 · 免 root 监听
                  </span>
                </div>
                <p className="mt-1 text-xs text-ink-muted">
                  直接将内置 NFSv3 暴露给局域网设备（Linux / macOS / Kodi 等免装驱动直连），所有读取与 WebDAV / macFUSE 共享同一份 L2-Hot 媒体热区。
                </p>
              </div>
            </div>

            <ToggleSwitch
              checked={perf.lan_nfs_enabled}
              disabled={lanNfsBusy}
              onChange={(checked) => void handleUpdateLanNfs({ lan_nfs_enabled: checked })}
              label={perf.lan_nfs_enabled ? '已启用' : '启用共享'}
            />
          </div>

          <div className="grid grid-cols-1 gap-4 border-t border-border-main pt-4 lg:grid-cols-2">
            <PresetPillGroup
              label="监听端口"
              description="默认 2049 标准 NFS 端口；若与系统已有 nfsd 冲突可一键切换 12049。"
              value={perf.lan_nfs_port || 2049}
              options={LAN_NFS_PORT_PRESETS}
              onChange={(port) => void handleUpdateLanNfs({ lan_nfs_port: port })}
              allowCustom={false}
            />

            <label className="space-y-1.5">
              <span className="text-xs font-medium text-ink-primary">共享云盘范围</span>
              <select
                disabled={lanNfsBusy}
                value={perf.lan_nfs_mount_id ?? ''}
                onChange={(e) =>
                  void handleUpdateLanNfs({
                    lan_nfs_mount_id: e.target.value ? e.target.value : null,
                  })
                }
                className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary outline-none focus:border-sky-400"
              >
                <option value="">全部已启用云盘（聚合根目录 /）</option>
                {mounts.map((m) => (
                  <option key={m.id} value={m.id}>
                    仅共享「{m.name}」({m.mount_path})
                  </option>
                ))}
              </select>
              <p className="text-[11px] text-ink-muted">
                修改端口或共享范围即时热生效；若 Apple TV Infuse 需 111 端口发现，可改用 WebDAV 或上方本地挂载经 macOS SMB 共享。
              </p>
            </label>
          </div>

          {lanNfs?.error && (
            <div className="rounded-xl border border-rose-500/40 bg-rose-950/30 px-3.5 py-2.5 text-xs text-rose-300">
              {lanNfs.error}
            </div>
          )}

          {lanNfs?.running && lanNfs.export_urls.length > 0 && (
            <div className="space-y-2 rounded-xl border border-emerald-500/25 bg-subtle/60 p-3.5">
              <div className="text-[11px] font-medium text-emerald-400">
                可直接复制的连接地址（同局域网设备可用）
              </div>
              <div className="grid grid-cols-1 gap-2 md:grid-cols-2">
                {lanNfs.export_urls.map((url, idx) => (
                  <div
                    key={url}
                    className="flex items-center justify-between gap-2 rounded-lg border border-border-main bg-surface px-3 py-2 text-xs"
                  >
                    <div className="min-w-0">
                      <div className="truncate font-mono text-sky-400">{url}</div>
                      {lanNfs.mount_commands[idx] && (
                        <div className="mt-0.5 truncate font-mono text-[10px] text-ink-muted">
                          {lanNfs.mount_commands[idx]}
                        </div>
                      )}
                    </div>
                    <div className="flex shrink-0 items-center gap-1.5">
                      <button
                        type="button"
                        onClick={() => {
                          void navigator.clipboard.writeText(url);
                          pushToast({ kind: 'success', title: '已复制 NFS 地址', description: url });
                        }}
                        className="rounded border border-border-strong bg-elevated px-2 py-1 text-[11px] text-ink-primary hover:border-sky-400/60"
                      >
                        复制地址
                      </button>
                      {lanNfs.mount_commands[idx] && (
                        <button
                          type="button"
                          onClick={() => {
                            void navigator.clipboard.writeText(lanNfs.mount_commands[idx]);
                            pushToast({
                              kind: 'success',
                              title: '已复制 mount 命令',
                            });
                          }}
                          className="rounded border border-border-strong bg-elevated px-2 py-1 text-[11px] text-ink-secondary hover:text-ink-primary"
                        >
                          复制命令
                        </button>
                      )}
                    </div>
                  </div>
                ))}
              </div>
            </div>
          )}
        </section>
      )}

      {/* ==================== 下半区：已连接云盘源 ==================== */}
      <section className="space-y-3.5">
        <h2 className="text-sm font-semibold text-ink-primary">
          已连接云盘源（{mounts.length}）
        </h2>

        {mounts.length === 0 ? (
          <div className="rounded-2xl border border-dashed border-border-strong bg-surface/60 px-6 py-10 text-center">
            <Cloud className="mx-auto h-8 w-8 text-sky-400/70" />
            <div className="mt-2.5 text-sm font-medium text-ink-primary">尚未添加任何云盘存储源</div>
            <p className="mt-1 text-xs text-ink-muted">
              点击上方「添加云盘」粘贴夸克 Cookie 或映射本地文件夹即可开始使用。
            </p>
          </div>
        ) : (
          <div className="space-y-3">
            {mounts.map((mount) => {
              const health = healthMap[mount.id];
              const state = sourceStates[mount.id];
              const cookieWarn = cookieAlerts[mount.id];
              const isFault = state && state.state !== 'available' && state.state !== 'ok';
              const usedPct =
                health?.total_bytes && health.used_bytes != null && health.total_bytes > 0
                  ? Math.min(100, Math.round((health.used_bytes / health.total_bytes) * 100))
                  : null;

              return (
                <div
                  key={mount.id}
                  className={`rounded-2xl border bg-surface p-4.5 transition-colors ${
                    cookieWarn || isFault
                      ? 'border-amber-500/45'
                      : 'border-border-main hover:border-border-strong'
                  }`}
                >
                  <div className="flex flex-wrap items-start justify-between gap-4">
                    <div className="flex min-w-0 items-start gap-3">
                      <div className="mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-sky-500/15 text-sky-400">
                        {mount.provider_type === 'local' ? (
                          <HardDrive className="h-4.5 w-4.5" />
                        ) : (
                          <Cloud className="h-4.5 w-4.5" />
                        )}
                      </div>
                      <div className="min-w-0">
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="text-sm font-semibold text-ink-primary">
                            {mount.name}
                          </span>
                          <span className="rounded-md bg-sky-500/15 px-2 py-0.5 text-[11px] font-medium text-sky-400">
                            {mount.provider_type}
                          </span>
                          <code className="text-xs text-ink-muted">{mount.mount_path}</code>
                        </div>
                        <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-ink-muted">
                          <span>
                            TTL {mount.meta_ttl_secs === 0 ? '永不过期' : `${mount.meta_ttl_secs}s`}
                          </span>
                          <span>· 路由 {mount.middlewares.route_mode}</span>
                          <span>
                            · 分块 {Math.round(mount.cache_policy.chunk_size_bytes / (1024 * 1024))}{' '}
                            MiB
                          </span>
                          <span>· 并发 {mount.cache_policy.max_download_threads} 线程</span>
                        </div>
                      </div>
                    </div>

                    <div className="flex items-center gap-3">
                      {cookieWarn ? (
                        <span className="inline-flex items-center gap-1 rounded-full bg-amber-500/15 px-2.5 py-0.5 text-[11px] text-amber-400">
                          <AlertTriangle className="h-3 w-3" />
                          Cookie 需更新
                        </span>
                      ) : isFault ? (
                        <span className="inline-flex items-center gap-1 rounded-full bg-rose-500/15 px-2.5 py-0.5 text-[11px] text-rose-400">
                          <AlertTriangle className="h-3 w-3" />
                          熔断冷却中
                        </span>
                      ) : mount.provider_type === 'quark' && mount.enabled ? (
                        <span className="inline-flex items-center gap-1 text-[11px] text-emerald-400">
                          <span className="h-1.5 w-1.5 rounded-full bg-emerald-400" />
                          Cookie 正常 · 自动续期
                        </span>
                      ) : null}

                      <ToggleSwitch
                        size="sm"
                        checked={mount.enabled}
                        onChange={(v) => void handleToggleMountEnabled(mount, v)}
                      />
                    </div>
                  </div>

                  {/* 容量条与健康信息 */}
                  {health && (
                    <div className="mt-3 space-y-1.5 rounded-xl border border-border-main bg-subtle/50 px-3.5 py-2.5">
                      <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
                        <span
                          className={`inline-flex items-center gap-1.5 ${
                            health.ok ? 'text-emerald-400' : 'text-rose-400'
                          }`}
                        >
                          <CheckCircle2 className="h-3.5 w-3.5" />
                          {health.message}
                        </span>
                        {health.total_bytes != null && health.used_bytes != null && (
                          <span className="font-mono text-[11px] tabular-nums text-ink-secondary">
                            已用 {formatBytes(health.used_bytes)} / {formatBytes(health.total_bytes)}
                            {usedPct != null ? ` (${usedPct}%)` : ''}
                          </span>
                        )}
                      </div>
                      {usedPct != null && (
                        <div className="h-1.5 w-full overflow-hidden rounded-full bg-elevated">
                          <div
                            className="h-full rounded-full bg-sky-400 transition-all"
                            style={{ width: `${usedPct}%` }}
                          />
                        </div>
                      )}
                    </div>
                  )}

                  {/* 卡片操作区 */}
                  <div className="mt-3.5 flex flex-wrap items-center gap-2 border-t border-border-main pt-3">
                    <button
                      type="button"
                      onClick={() => setDrawerState({ mount, tab: 'cache' })}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-elevated px-3 py-1.5 text-xs font-medium text-ink-primary hover:border-sky-400/60"
                    >
                      <SlidersHorizontal className="h-3.5 w-3.5 text-sky-400" />
                      策略配置
                    </button>

                    {mount.provider_type === 'quark' && (
                      <button
                        type="button"
                        onClick={() => setDrawerState({ mount, tab: 'basic' })}
                        className={`inline-flex items-center gap-1.5 rounded-lg border px-3 py-1.5 text-xs font-medium ${
                          cookieWarn
                            ? 'border-amber-400/60 bg-amber-500/15 text-amber-300 hover:bg-amber-500/25'
                            : 'border-border-strong bg-surface text-ink-secondary hover:bg-elevated hover:text-ink-primary'
                        }`}
                      >
                        <KeyRound className="h-3.5 w-3.5 text-amber-400" />
                        更新 Cookie
                      </button>
                    )}

                    <button
                      type="button"
                      disabled={!mount.enabled}
                      onClick={() => {
                        setCreateOsSourceId(mount.id);
                        setCreateOsBackend(undefined);
                        setCreateOsOpen(true);
                      }}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
                    >
                      <HardDrive className="h-3.5 w-3.5 text-sky-400" />
                      挂载到本地
                    </button>

                    <button
                      type="button"
                      disabled={!mount.enabled}
                      onClick={() => onOpenBrowserMount(mount.id)}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
                    >
                      <FolderOpen className="h-3.5 w-3.5" />
                      浏览文件
                    </button>

                    <button
                      type="button"
                      disabled={checkingId === mount.id || !mount.enabled}
                      onClick={() => void handleHealthCheck(mount)}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
                    >
                      <HeartPulse
                        className={`h-3.5 w-3.5 text-emerald-400 ${
                          checkingId === mount.id ? 'animate-pulse' : ''
                        }`}
                      />
                      {checkingId === mount.id ? '测活中…' : '测活与容量'}
                    </button>

                    <button
                      type="button"
                      onClick={() => setConfirmDeleteMount(mount)}
                      className="ml-auto inline-flex items-center gap-1.5 rounded-lg border border-rose-500/35 bg-rose-500/8 px-3 py-1.5 text-xs font-medium text-rose-400 hover:bg-rose-500/18"
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                      移除
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </section>

      {/* 向导弹窗与策略抽屉 */}
      <AddMountModal
        open={addMountOpen}
        onClose={() => setAddMountOpen(false)}
        onCreated={() => void onMountsChanged()}
      />

      <CreateOsMountModal
        open={createOsOpen}
        mounts={mounts}
        probes={probes}
        initialBackend={createOsBackend}
        initialSourceMountId={createOsSourceId}
        mountMaxFileBytes={mountMaxFileBytes}
        onClose={() => setCreateOsOpen(false)}
        onMounted={() => void loadLocalState()}
      />

      <MountConfigDrawer
        mount={drawerState?.mount ?? null}
        initialTab={drawerState?.tab ?? 'basic'}
        onClose={() => setDrawerState(null)}
        onSaved={(updated) => {
          onClearMountAlert?.(updated.id);
          void onMountsChanged();
        }}
      />

      {/* 统一高危确认弹窗 */}
      <ConfirmDialog
        open={Boolean(confirmDeleteMount)}
        title={`移除存储源「${confirmDeleteMount?.name ?? ''}」？`}
        description="移除后将清除该存储源配置及本地元数据缓存（不会删除您的云盘真实文件）。若正有本地目录挂载指向此盘，请先卸载本地磁盘。"
        confirmLabel="确认移除"
        danger
        busy={actionBusy}
        onConfirm={handleDeleteMountConfirmed}
        onClose={() => setConfirmDeleteMount(null)}
      />

      <ConfirmDialog
        open={Boolean(confirmUnmount)}
        title={`卸载本地磁盘「${confirmUnmount?.volume_name ?? ''}」？`}
        description={`即将从本机卸载 ${confirmUnmount?.local_dir ?? ''}。请确保访达或播放器中未占用该目录内的文件。`}
        confirmLabel="安全卸载"
        danger
        busy={actionBusy}
        onConfirm={handleUnmountConfirmed}
        onClose={() => setConfirmUnmount(null)}
      />

      <ConfirmDialog
        open={Boolean(confirmToggleRw)}
        title={
          confirmToggleRw?.nextReadOnly
            ? '切换为「只读安全模式」？'
            : '切换为「可读写模式」？'
        }
        description={
          confirmToggleRw?.nextReadOnly
            ? `将短暂重新挂载 ${confirmToggleRw.session.local_dir} 并启用只读保护，防止误删云端文件。`
            : `将短暂重新挂载 ${confirmToggleRw?.session.local_dir ?? ''}。可读写模式下，${formatBytes(mountMaxFileBytes)} 以内的访达写入走纯内存 0 落盘直传，超限文件自动拦截并引导改用软件或访达右键流式上传。`
        }
        confirmLabel="确认并重新挂载"
        busy={actionBusy}
        onConfirm={() => {
          if (confirmToggleRw) {
            return handleRemountSession(confirmToggleRw.session, confirmToggleRw.nextReadOnly);
          }
        }}
        onClose={() => setConfirmToggleRw(null)}
      />
    </div>
  );
}
