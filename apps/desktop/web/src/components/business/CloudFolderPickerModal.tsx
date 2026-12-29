import { useCallback, useEffect, useState } from 'react';
import { ChevronRight, Folder, FolderPlus, HardDrive, Loader2, RefreshCw } from 'lucide-react';
import { apiClient } from '../../lib/api';
import type { MountConfig, VfsNode } from '../../lib/types';
import { Modal } from '../ui/Modal';

interface CloudFolderPickerModalProps {
  open: boolean;
  title?: string;
  subtitle?: string;
  mounts: MountConfig[];
  initialMountId?: string;
  initialPath?: string;
  lockMount?: boolean;
  confirmLabel?: string;
  onConfirm: (mountId: string, folderPath: string) => void | Promise<void>;
  onClose: () => void;
}

/** 可视化云盘目录树选择弹窗：告别一切手打路径，支持弹窗内直接新建文件夹 */
export function CloudFolderPickerModal({
  open,
  title = '选择目标云盘目录',
  subtitle = '点击进入子目录，支持直接新建目录并一键选中当前位置',
  mounts,
  initialMountId,
  initialPath = '/',
  lockMount = false,
  confirmLabel = '选择此目录',
  onConfirm,
  onClose,
}: CloudFolderPickerModalProps) {
  const enabledMounts = mounts.filter((m) => m.enabled);
  const availableMounts = enabledMounts.length > 0 ? enabledMounts : mounts;

  const [mountId, setMountId] = useState('');
  const [currentPath, setCurrentPath] = useState('/');
  const [folders, setFolders] = useState<VfsNode[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const [newDirName, setNewDirName] = useState('');
  const [submitting, setSubmitting] = useState(false);

  const loadFolders = useCallback(async (targetMountId: string, path: string, refresh = false) => {
    if (!targetMountId) return;
    setLoading(true);
    setError(null);
    try {
      const list = await apiClient.listDir(targetMountId, path, refresh);
      const dirs = list
        .filter((n) => n.kind === 'directory')
        .sort((a, b) => a.name.localeCompare(b.name, 'zh-CN'));
      setFolders(dirs);
      setCurrentPath(path);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      setFolders([]);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    const defaultMount =
      (initialMountId && availableMounts.some((m) => m.id === initialMountId)
        ? initialMountId
        : availableMounts[0]?.id) ?? '';
    const startPath = initialPath && initialPath.startsWith('/') ? initialPath : '/';
    setMountId(defaultMount);
    setCurrentPath(startPath);
    setCreating(false);
    setNewDirName('');
    if (defaultMount) {
      void loadFolders(defaultMount, startPath, false);
    }
  }, [open, initialMountId, initialPath]);

  const joinChild = (name: string) =>
    currentPath === '/' ? `/${name}` : `${currentPath.replace(/\/$/, '')}/${name}`;

  const handleCreateSubdir = async (e: React.FormEvent) => {
    e.preventDefault();
    const clean = newDirName.trim();
    if (!clean || !mountId) return;
    setError(null);
    try {
      const nextPath = joinChild(clean);
      await apiClient.createDir(mountId, nextPath);
      setNewDirName('');
      setCreating(false);
      await loadFolders(mountId, nextPath, true);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  const handleConfirm = async () => {
    if (!mountId) return;
    setSubmitting(true);
    try {
      await onConfirm(mountId, currentPath || '/');
    } finally {
      setSubmitting(false);
    }
  };

  const segments = currentPath.split('/').filter(Boolean);
  const currentMountName = availableMounts.find((m) => m.id === mountId)?.name ?? '云盘';

  return (
    <Modal
      open={open}
      title={title}
      subtitle={subtitle}
      icon={<Folder className="h-5 w-5 text-sky-400" />}
      size="md"
      onClose={onClose}
      footer={
        <>
          <div className="mr-auto max-w-[260px] truncate text-[11px] text-ink-muted">
            已选：<span className="font-mono text-ink-primary">{currentMountName}:{currentPath}</span>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated"
          >
            取消
          </button>
          <button
            type="button"
            disabled={!mountId || submitting}
            onClick={() => void handleConfirm()}
            className="rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-40"
          >
            {submitting ? '处理中…' : confirmLabel}
          </button>
        </>
      }
    >
      <div className="space-y-3">
        {/* 云盘切换与工具栏 */}
        <div className="flex flex-wrap items-center gap-2">
          <div className="flex flex-1 items-center gap-2 rounded-lg border border-border-strong bg-subtle px-2.5 py-1.5">
            <HardDrive className="h-3.5 w-3.5 shrink-0 text-sky-400" />
            <select
              value={mountId}
              disabled={lockMount}
              onChange={(e) => {
                const nextId = e.target.value;
                setMountId(nextId);
                void loadFolders(nextId, '/', false);
              }}
              className="w-full bg-transparent text-xs font-medium text-ink-primary outline-none disabled:opacity-70"
            >
              {availableMounts.length === 0 && <option value="">暂无可用云盘</option>}
              {availableMounts.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.name} ({m.mount_path})
                </option>
              ))}
            </select>
          </div>

          <button
            type="button"
            disabled={!mountId}
            onClick={() => setCreating((v) => !v)}
            className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-subtle px-2.5 py-1.5 text-xs text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
          >
            <FolderPlus className="h-3.5 w-3.5 text-sky-400" />
            新建文件夹
          </button>
          <button
            type="button"
            disabled={!mountId || loading}
            onClick={() => void loadFolders(mountId, currentPath, true)}
            className="rounded-lg border border-border-strong bg-subtle p-1.5 text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
            title="穿透刷新"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} />
          </button>
        </div>

        {/* 面包屑 */}
        <div className="flex flex-wrap items-center gap-1 rounded-lg border border-border-main bg-subtle/70 px-2.5 py-1.5 text-xs">
          <button
            type="button"
            onClick={() => void loadFolders(mountId, '/')}
            className="rounded px-1.5 py-0.5 font-medium text-sky-400 hover:bg-elevated"
          >
            根目录
          </button>
          {segments.map((seg, i) => {
            const target = `/${segments.slice(0, i + 1).join('/')}`;
            return (
              <span key={target} className="inline-flex items-center gap-0.5">
                <ChevronRight className="h-3 w-3 text-ink-muted" />
                <button
                  type="button"
                  onClick={() => void loadFolders(mountId, target)}
                  className="rounded px-1.5 py-0.5 text-ink-secondary hover:bg-elevated hover:text-ink-primary"
                >
                  {seg}
                </button>
              </span>
            );
          })}
        </div>

        {/* 内联新建子目录 */}
        {creating && (
          <form onSubmit={(e) => void handleCreateSubdir(e)} className="flex items-center gap-2">
            <input
              autoFocus
              value={newDirName}
              onChange={(e) => setNewDirName(e.target.value)}
              placeholder="输入新建文件夹名称"
              className="flex-1 rounded-lg border border-sky-400/60 bg-subtle px-3 py-1.5 text-xs text-ink-primary outline-none"
            />
            <button
              type="submit"
              disabled={!newDirName.trim()}
              className="rounded-lg bg-sky-500 px-3 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-40"
            >
              创建并进入
            </button>
          </form>
        )}

        {error && (
          <div className="rounded-lg border border-rose-500/40 bg-rose-950/30 px-3 py-2 text-xs text-rose-300">
            {error}
          </div>
        )}

        {/* 子目录列表 */}
        <div className="h-60 overflow-y-auto rounded-xl border border-border-main bg-subtle/40 p-1.5">
          {loading ? (
            <div className="flex h-full items-center justify-center gap-2 text-xs text-ink-muted">
              <Loader2 className="h-4 w-4 animate-spin text-sky-400" />
              正在加载云盘目录…
            </div>
          ) : folders.length === 0 ? (
            <div className="flex h-full flex-col items-center justify-center gap-1 text-center text-xs text-ink-muted">
              <Folder className="h-7 w-7 opacity-40" />
              <span>当前目录下没有子文件夹</span>
              <span className="text-[11px] opacity-80">可直接点击右下角按钮选择当前位置</span>
            </div>
          ) : (
            <div className="space-y-0.5">
              {folders.map((dir) => (
                <button
                  key={dir.id}
                  type="button"
                  onClick={() => void loadFolders(mountId, joinChild(dir.name))}
                  className="flex w-full items-center justify-between rounded-lg px-3 py-2 text-left text-xs text-ink-primary transition-colors hover:bg-elevated"
                >
                  <span className="inline-flex min-w-0 items-center gap-2">
                    <Folder className="h-4 w-4 shrink-0 text-amber-400" />
                    <span className="truncate font-medium">{dir.name}</span>
                  </span>
                  <ChevronRight className="h-3.5 w-3.5 shrink-0 text-ink-muted" />
                </button>
              ))}
            </div>
          )}
        </div>
      </div>
    </Modal>
  );
}
