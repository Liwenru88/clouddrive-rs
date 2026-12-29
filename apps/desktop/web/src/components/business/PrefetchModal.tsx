import { useState } from 'react';
import { Flame } from 'lucide-react';
import { apiClient, formatBytes } from '../../lib/api';
import { PREFETCH_TTL_PRESETS } from '../../lib/presets';
import type { ByteRange, VfsNode } from '../../lib/types';
import { Modal } from '../ui/Modal';
import { PresetPillGroup } from '../ui/PresetPillGroup';
import { useToast } from '../ui/Toast';

type PrefetchMode = 'media_head_tail' | 'head_32m' | 'full_file';

interface PrefetchModalProps {
  open: boolean;
  mountId: string;
  virtualPath: string;
  node: VfsNode | null;
  onClose: () => void;
}

const MiB = 1024 * 1024;

export function PrefetchModal({
  open,
  mountId,
  virtualPath,
  node,
  onClose,
}: PrefetchModalProps) {
  const { pushToast } = useToast();
  const [mode, setMode] = useState<PrefetchMode>('media_head_tail');
  const [ttlSecs, setTtlSecs] = useState(300);
  const [submitting, setSubmitting] = useState(false);

  const buildRanges = (size: number, selectedMode: PrefetchMode): ByteRange[] => {
    if (size <= 0) return [];
    if (selectedMode === 'full_file') {
      return [{ start: 0, end: size }];
    }
    if (selectedMode === 'head_32m') {
      return [{ start: 0, end: Math.min(size, 32 * MiB) }];
    }
    // 影音秒开：首 16 MiB（索引/开头画面）+ 尾 4 MiB（MP4 moov / MKV Cues 拖动索引）
    const headEnd = Math.min(size, 16 * MiB);
    const tailStart = Math.max(headEnd, size - 4 * MiB);
    const ranges: ByteRange[] = [{ start: 0, end: headEnd }];
    if (tailStart < size) {
      ranges.push({ start: tailStart, end: size });
    }
    return ranges;
  };

  const handleSubmit = async () => {
    if (!node || !mountId) return;
    setSubmitting(true);
    try {
      const ranges = buildRanges(node.size, mode);
      const reply = await apiClient.submitPrefetchHint(mountId, virtualPath, ranges, ttlSecs);
      pushToast({
        kind: 'success',
        title: `已提交预热缓存「${node.name}」`,
        description: `已受理 ${reply.accepted_range_count} 个字节区间，播放或拖动可秒开`,
      });
      onClose();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '提交预热失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      open={open && Boolean(node)}
      title="一键预热文件缓存"
      subtitle={node ? `${node.name}（${formatBytes(node.size)}）` : undefined}
      icon={<Flame className="h-5 w-5 text-amber-400" />}
      size="md"
      onClose={onClose}
      footer={
        <>
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs text-ink-secondary hover:bg-elevated"
          >
            取消
          </button>
          <button
            type="button"
            disabled={submitting || !node}
            onClick={() => void handleSubmit()}
            className="rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-40"
          >
            {submitting ? '正在提交…' : '立即开始后台预热'}
          </button>
        </>
      }
    >
      <div className="space-y-4">
        <div className="space-y-2">
          <div className="text-xs font-medium text-ink-primary">选择预热范围模式</div>
          <div className="space-y-2">
            {[
              {
                id: 'media_head_tail' as const,
                title: '影音秒开预热（首 16 MiB + 尾 4 MiB）',
                badge: '推荐',
                desc: '同时预加载视频开头与末尾 moov/Cues 索引，播放器打开与拖动进度条瞬间响应。',
              },
              {
                id: 'head_32m' as const,
                title: '头部深度预热（首 32 MiB）',
                desc: '适合高码率蓝光原盘，预留更长的起播缓冲余量。',
              },
              {
                id: 'full_file' as const,
                title: '完整文件预热（0 → EOF）',
                desc: '适合文档、压缩包或中小体积视频，后台全量拉入本地分层缓存。',
              },
            ].map((item) => {
              const active = mode === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => setMode(item.id)}
                  className={`w-full rounded-xl border p-3 text-left transition-all ${
                    active
                      ? 'border-sky-400/70 bg-sky-500/12 ring-1 ring-sky-400/25'
                      : 'border-border-main bg-subtle/60 hover:border-border-strong'
                  }`}
                >
                  <div className="flex items-center gap-2 text-xs font-semibold text-ink-primary">
                    <span>{item.title}</span>
                    {item.badge && (
                      <span className="rounded bg-sky-500/20 px-1.5 py-0.5 text-[10px] text-sky-400">
                        {item.badge}
                      </span>
                    )}
                  </div>
                  <p className="mt-1 text-[11px] text-ink-muted">{item.desc}</p>
                </button>
              );
            })}
          </div>
        </div>

        <PresetPillGroup
          label="预热任务有效期"
          description="超时后自动结束尚未完成的后台预热任务，也可在「缓存与设置 → 缓存池」随时撤销。"
          value={ttlSecs}
          options={PREFETCH_TTL_PRESETS}
          onChange={setTtlSecs}
          customUnit="秒"
          min={10}
          max={3600}
        />
      </div>
    </Modal>
  );
}
