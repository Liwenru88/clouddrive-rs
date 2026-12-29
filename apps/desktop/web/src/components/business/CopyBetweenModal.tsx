import { useEffect, useState } from 'react';
import { ArrowRightLeft, FolderOpen } from 'lucide-react';
import { apiClient, formatBytes } from '../../lib/api';
import type { MountConfig, VfsNode } from '../../lib/types';
import { Modal } from '../ui/Modal';
import { useToast } from '../ui/Toast';
import { CloudFolderPickerModal } from './CloudFolderPickerModal';

interface CopyBetweenModalProps {
  open: boolean;
  mounts: MountConfig[];
  srcMountId: string;
  srcVirtualPath: string;
  node: VfsNode | null;
  onClose: () => void;
  onCopied?: () => void;
}

export function CopyBetweenModal({
  open,
  mounts,
  srcMountId,
  srcVirtualPath,
  node,
  onClose,
  onCopied,
}: CopyBetweenModalProps) {
  const { pushToast } = useToast();
  const [dstMountId, setDstMountId] = useState('');
  const [dstDir, setDstDir] = useState('/');
  const [dstFileName, setDstFileName] = useState('');
  const [pickerOpen, setPickerOpen] = useState(false);
  const [copying, setCopying] = useState(false);

  useEffect(() => {
    if (!open || !node) return;
    const other = mounts.find((m) => m.id !== srcMountId && m.enabled) ?? mounts[0];
    setDstMountId(other?.id ?? srcMountId);
    setDstDir('/');
    setDstFileName(node.name);
  }, [open, node, mounts, srcMountId]);

  const handleCopy = async () => {
    if (!node || !dstMountId) return;
    setCopying(true);
    try {
      await apiClient.copyBetweenMounts(
        srcMountId,
        srcVirtualPath,
        dstMountId,
        dstDir,
        dstFileName.trim() || node.name,
      );
      const dstName = mounts.find((m) => m.id === dstMountId)?.name ?? '目标云盘';
      pushToast({
        kind: 'success',
        title: `跨云复制完成：「${dstFileName.trim() || node.name}」`,
        description: `已复制至 ${dstName}:${dstDir}（优先触发目标云盘秒传与 CopySpool 省流）`,
      });
      onCopied?.();
      onClose();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '跨云复制失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setCopying(false);
    }
  };

  const dstMountName = mounts.find((m) => m.id === dstMountId)?.name ?? '请选择云盘';

  return (
    <>
      <Modal
        open={open && Boolean(node)}
        title="跨云复制文件（CopySpool 省流引擎）"
        subtitle={node ? `源文件：${srcVirtualPath}（${formatBytes(node.size)}）` : undefined}
        icon={<ArrowRightLeft className="h-5 w-5 text-sky-400" />}
        size="md"
        onClose={onClose}
        footer={
          <>
            <button
              type="button"
              disabled={copying}
              onClick={onClose}
              className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs text-ink-secondary hover:bg-elevated"
            >
              取消
            </button>
            <button
              type="button"
              disabled={copying || !dstMountId || !node}
              onClick={() => void handleCopy()}
              className="rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-40"
            >
              {copying ? '正在复制传输…' : '立即开始跨云复制'}
            </button>
          </>
        }
      >
        <div className="space-y-4">
          <div className="rounded-xl border border-sky-500/25 bg-sky-500/8 px-3.5 py-2.5 text-[11px] leading-relaxed text-ink-secondary">
            引擎将拉取源文件并计算摘要，优先尝试目标云盘极速秒传；未命中时复用已下载中转流直接上传，节省约 50% 源站下行流量。
          </div>

          <div className="space-y-1.5">
            <span className="text-xs font-medium text-ink-primary">目标云盘与目录</span>
            <div className="flex items-center gap-2">
              <div className="flex-1 truncate rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary">
                <span className="font-medium text-sky-400">{dstMountName}</span>
                <span className="mx-1 text-ink-muted">:</span>
                <span className="font-mono">{dstDir}</span>
              </div>
              <button
                type="button"
                onClick={() => setPickerOpen(true)}
                className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs font-medium text-ink-primary hover:border-sky-400/60"
              >
                <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                浏览选择…
              </button>
            </div>
          </div>

          <label className="block space-y-1">
            <span className="text-xs font-medium text-ink-primary">目标文件名</span>
            <input
              value={dstFileName}
              onChange={(e) => setDstFileName(e.target.value)}
              className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary outline-none focus:border-sky-400"
            />
          </label>
        </div>
      </Modal>

      <CloudFolderPickerModal
        open={pickerOpen}
        title="选择跨云复制目标目录"
        mounts={mounts}
        initialMountId={dstMountId}
        initialPath={dstDir}
        onConfirm={(mid, path) => {
          setDstMountId(mid);
          setDstDir(path);
          setPickerOpen(false);
        }}
        onClose={() => setPickerOpen(false)}
      />
    </>
  );
}
