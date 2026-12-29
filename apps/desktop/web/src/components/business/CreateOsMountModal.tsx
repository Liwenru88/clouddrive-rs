import { useEffect, useState } from 'react';
import {
  CheckCircle2,
  Copy,
  FolderOpen,
  HardDrive,
  Lock,
  PencilLine,
  XCircle,
} from 'lucide-react';
import { apiClient, formatBytes, isTauriRuntime } from '../../lib/api';
import { LOCAL_MOUNT_DIR_SUGGESTIONS } from '../../lib/presets';
import type {
  BackendProbe,
  MountConfig,
  OsMountBackendKind,
  OsMountSession,
} from '../../lib/types';
import { Modal } from '../ui/Modal';
import { SegmentedControl } from '../ui/SegmentedControl';
import { ToggleSwitch } from '../ui/ToggleSwitch';
import { useToast } from '../ui/Toast';

interface CreateOsMountModalProps {
  open: boolean;
  mounts: MountConfig[];
  probes: BackendProbe[];
  initialBackend?: OsMountBackendKind;
  initialSourceMountId?: string;
  mountMaxFileBytes?: number;
  onClose: () => void;
  onMounted: (session: OsMountSession) => void;
}

export function CreateOsMountModal({
  open,
  mounts,
  probes,
  initialBackend,
  initialSourceMountId,
  mountMaxFileBytes = 256 * 1024 * 1024,
  onClose,
  onMounted,
}: CreateOsMountModalProps) {
  const { pushToast } = useToast();
  const [sourceMountId, setSourceMountId] = useState('');
  const [backend, setBackend] = useState<OsMountBackendKind>('nfs');
  const [localDir, setLocalDir] = useState('~/QuarkDrive');
  const [volumeName, setVolumeName] = useState('QuarkDrive');
  const [rwMode, setRwMode] = useState<'ro' | 'rw'>('ro');
  const [ignoreJunk, setIgnoreJunk] = useState(true);
  const [autoMount, setAutoMount] = useState(false);
  const [allowOther, setAllowOther] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!open) return;
    setError(null);
    const defaultSource =
      initialSourceMountId !== undefined
        ? initialSourceMountId
        : (mounts.find((m) => m.enabled)?.id ?? mounts[0]?.id ?? '');
    setSourceMountId(defaultSource);

    if (initialBackend) {
      setBackend(initialBackend);
    } else {
      const firstReady = probes.find((p) => p.available)?.backend ?? 'nfs';
      setBackend(firstReady);
    }
  }, [open, initialBackend, initialSourceMountId, mounts, probes]);

  const handlePickParentDir = async () => {
    const picked = await apiClient.pickLocalPaths(true);
    if (picked.length > 0) {
      const base = picked[0].replace(/\/$/, '');
      const vol = (volumeName.trim() || 'QuarkDrive').replace(/[/:]/g, '-');
      setLocalDir(`${base}/${vol}`);
    }
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError(null);
    setSubmitting(true);
    try {
      const session = await apiClient.mountToLocal({
        source_mount_id: sourceMountId ? sourceMountId : null,
        backend,
        local_dir: localDir.trim(),
        volume_name: volumeName.trim() || null,
        read_only: rwMode === 'ro',
        auto_mount: autoMount,
        ignore_macos_junk: ignoreJunk,
        allow_other: backend === 'fuse' ? allowOther : false,
      });
      pushToast({
        kind: 'success',
        title: `已挂载「${session.volume_name}」到本机`,
        description: `${session.local_dir}（${session.read_only ? '只读保护' : '可读写 · 纯内存直传'}）`,
        actionLabel: isTauriRuntime() ? '访达打开' : undefined,
        onAction: isTauriRuntime() ? () => void apiClient.openInFinder(session.local_dir) : undefined,
      });
      onMounted(session);
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSubmitting(false);
    }
  };

  const selectedProbe = probes.find((p) => p.backend === backend);

  return (
    <Modal
      open={open}
      title="挂载到本地磁盘 / 目录"
      subtitle="将云盘映射为本机真实目录或访达磁盘卷，零拷贝流式读取"
      icon={<HardDrive className="h-5 w-5 text-sky-400" />}
      size="lg"
      onClose={onClose}
      footer={
        <>
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated"
          >
            取消
          </button>
          <button
            type="submit"
            form="create-os-mount-form"
            disabled={submitting || (selectedProbe != null && !selectedProbe.available)}
            className="rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-40"
          >
            {submitting ? '正在挂载…' : '立即挂载'}
          </button>
        </>
      }
    >
      <form id="create-os-mount-form" onSubmit={(e) => void handleSubmit(e)} className="space-y-4">
        {/* 1. 选择本地挂载引擎（三后端状态联动） */}
        <div className="space-y-1.5">
          <span className="text-xs font-medium text-ink-primary">1. 选择本地挂载引擎</span>
          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
            {probes.map((p) => {
              const active = backend === p.backend;
              return (
                <button
                  key={p.backend}
                  type="button"
                  disabled={!p.available}
                  onClick={() => setBackend(p.backend)}
                  className={`rounded-xl border p-3 text-left transition-all ${
                    active
                      ? 'border-sky-400/70 bg-sky-500/12 ring-1 ring-sky-400/30'
                      : p.available
                        ? 'border-border-main bg-subtle/60 hover:border-border-strong'
                        : 'cursor-not-allowed border-border-main bg-subtle/30 opacity-60'
                  }`}
                >
                  <div className="flex items-center justify-between gap-1">
                    <span className="text-xs font-semibold text-ink-primary">{p.label}</span>
                    {p.available ? (
                      <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-emerald-400" />
                    ) : (
                      <XCircle className="h-3.5 w-3.5 shrink-0 text-ink-muted" />
                    )}
                  </div>
                  <p className="mt-1 line-clamp-2 text-[11px] leading-relaxed text-ink-muted">
                    {p.summary}
                  </p>
                  {!p.available && p.install_hint && (
                    <div
                      onClick={(e) => {
                        e.stopPropagation();
                        void navigator.clipboard.writeText('brew install --cask macfuse');
                        pushToast({ kind: 'info', title: '已复制 macFUSE 安装命令' });
                      }}
                      className="mt-1.5 inline-flex cursor-pointer items-center gap-1 rounded bg-surface px-1.5 py-0.5 text-[10px] text-amber-400"
                    >
                      <Copy className="h-2.5 w-2.5" />
                      复制安装命令
                    </div>
                  )}
                </button>
              );
            })}
          </div>
        </div>

        {/* 2. 选择源网盘与卷名 */}
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <label className="space-y-1">
            <span className="text-xs font-medium text-ink-primary">2. 挂载源网盘</span>
            <select
              value={sourceMountId}
              onChange={(e) => {
                const next = e.target.value;
                setSourceMountId(next);
                const found = mounts.find((m) => m.id === next);
                if (found) {
                  setVolumeName(found.name);
                }
              }}
              className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary outline-none focus:border-sky-400"
            >
              <option value="">全部已启用网盘（聚合根目录 /）</option>
              {mounts.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.name} ({m.provider_type} · {m.mount_path})
                </option>
              ))}
            </select>
          </label>

          <label className="space-y-1">
            <span className="text-xs font-medium text-ink-primary">磁盘卷显示名称</span>
            <input
              value={volumeName}
              onChange={(e) => setVolumeName(e.target.value)}
              placeholder="QuarkDrive"
              className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary outline-none focus:border-sky-400"
            />
          </label>
        </div>

        {/* 3. 本机目标空目录（快捷预设 + 原生父目录选择） */}
        <div className="space-y-2">
          <div className="flex items-center justify-between">
            <span className="text-xs font-medium text-ink-primary">
              3. 本机挂载目标空目录（自动创建不存在的目录）
            </span>
          </div>
          <div className="flex gap-2">
            <input
              value={localDir}
              onChange={(e) => setLocalDir(e.target.value)}
              placeholder="~/QuarkDrive"
              required
              className="flex-1 rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
            />
            {isTauriRuntime() && (
              <button
                type="button"
                onClick={() => void handlePickParentDir()}
                className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs text-ink-primary hover:border-sky-400/60"
              >
                <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                选父目录
              </button>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="text-[11px] text-ink-muted">常用路径：</span>
            {LOCAL_MOUNT_DIR_SUGGESTIONS.map((p) => (
              <button
                key={p}
                type="button"
                onClick={() => setLocalDir(p)}
                className={`rounded-md border px-2 py-0.5 font-mono text-[11px] transition-colors ${
                  localDir === p
                    ? 'border-sky-400/60 bg-sky-500/15 text-sky-400'
                    : 'border-border-main bg-subtle text-ink-muted hover:text-ink-primary'
                }`}
              >
                {p}
              </button>
            ))}
          </div>
        </div>

        {/* 4. 读写模式与保护选项 */}
        <div className="space-y-3 rounded-xl border border-border-main bg-subtle/50 p-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div>
              <div className="text-xs font-medium text-ink-primary">访问权限模式</div>
              <div className="text-[11px] text-ink-muted">
                {rwMode === 'ro'
                  ? '只读安全模式：防访达误删云端文件，推荐用于影音播放与资料归档。'
                  : `可读写模式：${formatBytes(mountMaxFileBytes)} 以内纯内存 0 落盘直传，超限文件自动拦截并引导改用软件/访达右键流式上传。`}
              </div>
            </div>
            <SegmentedControl<'ro' | 'rw'>
              value={rwMode}
              onChange={setRwMode}
              options={[
                { value: 'ro', label: '只读安全', icon: <Lock className="h-3 w-3" /> },
                { value: 'rw', label: '可读写', icon: <PencilLine className="h-3 w-3" /> },
              ]}
            />
          </div>

          <div className="grid grid-cols-1 gap-3 border-t border-border-main pt-3 sm:grid-cols-2">
            <ToggleSwitch
              size="sm"
              checked={ignoreJunk}
              onChange={setIgnoreJunk}
              label="过滤 macOS 系统隐藏文件"
              description="拦截 .DS_Store / ._* 避免污染云盘"
            />
            <ToggleSwitch
              size="sm"
              checked={autoMount}
              onChange={setAutoMount}
              label="启动应用时自动恢复挂载"
              description="下次启动自动重挂此本机目录"
            />
          </div>

          {backend === 'fuse' && (
            <div className="border-t border-border-main pt-3">
              <ToggleSwitch
                size="sm"
                checked={allowOther}
                onChange={setAllowOther}
                label="允许局域网共享访问（macOS SMB / 其他用户可读）"
                description="开启后可将此挂载目录加入 macOS「文件共享」通过 SMB 给 Apple TV / iPad Infuse 扫库播放（推荐配合只读模式）"
              />
            </div>
          )}

          {backend === 'nfs' && (
            <div className="rounded-lg border border-sky-500/25 bg-sky-500/8 px-3 py-2 text-[11px] text-ink-secondary">
              免驱动 NFSv3 只读挂载已内置 30 秒内核属性快取与 512 KiB 读对齐，挂载后同样可直接加入 macOS「文件共享」经 SMB 共享给局域网设备。
            </div>
          )}
        </div>

        {error && (
          <div className="rounded-lg border border-rose-500/40 bg-rose-950/35 px-3 py-2 text-xs text-rose-300">
            {error}
          </div>
        )}
      </form>
    </Modal>
  );
}
