import { useEffect, useState } from 'react';
import { Clock, Database, RefreshCw, Save, Trash2 } from 'lucide-react';
import { apiClient } from '../../lib/api';
import {
  CACHE_EXTENSION_SUGGESTIONS,
  FILE_SIZE_FILTER_PRESETS,
  META_TTL_PRESETS,
} from '../../lib/presets';
import type {
  EffectiveFolderCacheRule,
  ExtensionFilterMode,
  FolderCacheRule,
  FolderTtlRule,
} from '../../lib/types';
import { Drawer } from '../ui/Drawer';
import { PresetPillGroup } from '../ui/PresetPillGroup';
import { SegmentedControl } from '../ui/SegmentedControl';
import { TagChipsSelector } from '../ui/TagChipsSelector';
import { ToggleSwitch } from '../ui/ToggleSwitch';
import { useToast } from '../ui/Toast';

interface FolderPolicyDrawerProps {
  open: boolean;
  mountId: string;
  mountName: string;
  folderPath: string;
  onClose: () => void;
  onChanged?: () => void;
}

/** 文件空间原地「当前目录策略」抽屉：查看继承规则、直接配置缓存/TTL 或立即过期缓存 */
export function FolderPolicyDrawer({
  open,
  mountId,
  mountName,
  folderPath,
  onClose,
  onChanged,
}: FolderPolicyDrawerProps) {
  const { pushToast } = useToast();
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);

  const [effectiveCache, setEffectiveCache] = useState<EffectiveFolderCacheRule | null>(null);
  const [exactCacheRule, setExactCacheRule] = useState<FolderCacheRule | null>(null);
  const [exactTtlRule, setExactTtlRule] = useState<FolderTtlRule | null>(null);

  // 缓存规则表单状态
  const [overrideCache, setOverrideCache] = useState(false);
  const [cacheEnabled, setCacheEnabled] = useState(true);
  const [extMode, setExtMode] = useState<ExtensionFilterMode>('include');
  const [extensions, setExtensions] = useState<string[]>(['mp4', 'mkv']);
  const [minSize, setMinSize] = useState(0);
  const [maxSize, setMaxSize] = useState(0);

  // TTL 规则表单状态
  const [overrideTtl, setOverrideTtl] = useState(false);
  const [ttlSecs, setTtlSecs] = useState(0);

  useEffect(() => {
    if (!open || !mountId) return;
    setLoading(true);
    void Promise.all([
      apiClient.getEffectiveFolderCacheRule(mountId, folderPath),
      apiClient.listFolderCacheRules(mountId),
      apiClient.listFolderTtlRules(mountId),
    ])
      .then(([eff, cList, tList]) => {
        setEffectiveCache(eff);
        const exactC = cList.find((r) => r.folder_path === folderPath) ?? null;
        const exactT = tList.find((r) => r.folder_path === folderPath) ?? null;
        setExactCacheRule(exactC);
        setExactTtlRule(exactT);

        if (exactC) {
          setOverrideCache(true);
          setCacheEnabled(exactC.enabled);
          setExtMode(exactC.extension_filter_mode);
          setExtensions(exactC.extensions);
          setMinSize(exactC.min_file_size_bytes);
          setMaxSize(exactC.max_file_size_bytes);
        } else if (eff) {
          setOverrideCache(false);
          setCacheEnabled(eff.rule.enabled);
          setExtMode(eff.rule.extension_filter_mode);
          setExtensions(eff.rule.extensions);
          setMinSize(eff.rule.min_file_size_bytes);
          setMaxSize(eff.rule.max_file_size_bytes);
        } else {
          setOverrideCache(false);
          setCacheEnabled(true);
          setExtMode('include');
          setExtensions(['mp4', 'mkv']);
          setMinSize(0);
          setMaxSize(0);
        }

        if (exactT) {
          setOverrideTtl(true);
          setTtlSecs(exactT.dir_cache_ttl_secs);
        } else {
          setOverrideTtl(false);
          setTtlSecs(0);
        }
      })
      .finally(() => setLoading(false));
  }, [open, mountId, folderPath]);

  const handleSave = async () => {
    if (!mountId) return;
    setSaving(true);
    try {
      if (overrideCache) {
        await apiClient.upsertFolderCacheRule({
          mount_id: mountId,
          folder_path: folderPath,
          enabled: cacheEnabled,
          min_file_size_bytes: minSize,
          max_file_size_bytes: maxSize,
          extension_filter_mode: extMode,
          extensions,
          updated_at: new Date().toISOString(),
        });
      } else if (exactCacheRule) {
        await apiClient.deleteFolderCacheRule(mountId, folderPath);
      }

      if (overrideTtl) {
        await apiClient.upsertFolderTtlRule({
          mount_id: mountId,
          folder_path: folderPath,
          dir_cache_ttl_secs: ttlSecs,
          updated_at: new Date().toISOString(),
        });
      } else if (exactTtlRule) {
        await apiClient.deleteFolderTtlRule(mountId, folderPath);
      }

      pushToast({
        kind: 'success',
        title: `已保存目录策略：${folderPath}`,
      });
      onChanged?.();
      onClose();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '保存目录策略失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setSaving(false);
    }
  };

  const handleExpireNow = async () => {
    try {
      await apiClient.expireMetaCache(mountId, folderPath);
      pushToast({
        kind: 'success',
        title: '已立即过期当前目录元数据缓存',
        description: `下次访问 ${folderPath} 将穿透回源拉取最新列表`,
      });
      onChanged?.();
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '过期缓存失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  return (
    <Drawer
      open={open}
      title="当前目录缓存与刷新策略"
      subtitle={`${mountName} · ${folderPath}`}
      icon={<Database className="h-5 w-5 text-amber-400" />}
      onClose={onClose}
      footer={
        <>
          <button
            type="button"
            onClick={() => void handleExpireNow()}
            className="mr-auto inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs text-ink-secondary hover:bg-elevated hover:text-ink-primary"
          >
            <RefreshCw className="h-3.5 w-3.5 text-sky-400" />
            立即过期目录缓存
          </button>
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs text-ink-secondary hover:bg-elevated"
          >
            取消
          </button>
          <button
            type="button"
            disabled={saving || loading}
            onClick={() => void handleSave()}
            className="inline-flex items-center gap-1.5 rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-40"
          >
            <Save className="h-3.5 w-3.5" />
            {saving ? '保存中…' : '保存目录策略'}
          </button>
        </>
      }
    >
      <div className="space-y-5">
        {effectiveCache?.inherited_from && !exactCacheRule && (
          <div className="rounded-xl border border-amber-500/30 bg-amber-500/10 px-3.5 py-2.5 text-xs text-amber-300">
            当前目录正在继承父目录 <code className="font-mono">{effectiveCache.inherited_from}</code>{' '}
            的磁盘缓存规则。开启下方开关可为本目录单独覆写。
          </div>
        )}

        {/* 1. 目录级磁盘缓存规则 */}
        <section className="space-y-4 rounded-xl border border-border-main bg-subtle/50 p-4">
          <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2 text-xs font-semibold text-ink-primary">
              <Database className="h-4 w-4 text-sky-400" />
              独立磁盘缓存规则
            </div>
            <ToggleSwitch
              size="sm"
              checked={overrideCache}
              onChange={setOverrideCache}
            />
          </div>
          <p className="text-[11px] text-ink-muted">
            关闭时遵循父目录继承或云盘全局策略；开启后可精细控制本目录（及其子目录）是否落盘缓存及过滤后缀。
          </p>

          {overrideCache && (
            <div className="space-y-4 border-t border-border-main pt-3">
              <ToggleSwitch
                size="sm"
                checked={cacheEnabled}
                onChange={setCacheEnabled}
                label="允许本目录文件写入本地 L2 磁盘缓存"
              />

              {cacheEnabled && (
                <>
                  <div className="space-y-2">
                    <div className="text-xs font-medium text-ink-primary">扩展名过滤方式</div>
                    <SegmentedControl<ExtensionFilterMode>
                      size="xs"
                      value={extMode}
                      onChange={setExtMode}
                      options={[
                        { value: 'disabled', label: '全部文件' },
                        { value: 'include', label: '仅包含指定后缀' },
                        { value: 'exclude', label: '排除指定后缀' },
                      ]}
                    />
                    {extMode !== 'disabled' && (
                      <TagChipsSelector
                        selected={extensions}
                        suggestions={CACHE_EXTENSION_SUGGESTIONS}
                        onChange={setExtensions}
                      />
                    )}
                  </div>

                  <div className="grid grid-cols-2 gap-3">
                    <label className="space-y-1 text-xs">
                      <span className="font-medium text-ink-primary">最小缓存体积</span>
                      <select
                        value={minSize}
                        onChange={(e) => setMinSize(Number(e.target.value))}
                        className="w-full rounded-lg border border-border-strong bg-surface px-2.5 py-1.5 text-xs text-ink-primary"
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
                        value={maxSize}
                        onChange={(e) => setMaxSize(Number(e.target.value))}
                        className="w-full rounded-lg border border-border-strong bg-surface px-2.5 py-1.5 text-xs text-ink-primary"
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
          )}

          {exactCacheRule && !overrideCache && (
            <div className="flex items-center gap-1.5 text-[11px] text-rose-300">
              <Trash2 className="h-3.5 w-3.5" />
              保存后将删除本目录的独立磁盘缓存规则，恢复继承上级策略
            </div>
          )}
        </section>

        {/* 2. 目录级元数据 TTL */}
        <section className="space-y-4 rounded-xl border border-border-main bg-subtle/50 p-4">
          <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2 text-xs font-semibold text-ink-primary">
              <Clock className="h-4 w-4 text-amber-400" />
              独立目录刷新周期（元数据 TTL）
            </div>
            <ToggleSwitch size="sm" checked={overrideTtl} onChange={setOverrideTtl} />
          </div>
          <p className="text-[11px] text-ink-muted">
            对归档影视等很少变动的文件夹建议设为「永不过期」，列表秒开且不消耗网盘 API 额度（随时可手动穿透刷新）。
          </p>

          {overrideTtl && (
            <div className="border-t border-border-main pt-3">
              <PresetPillGroup
                value={ttlSecs}
                options={META_TTL_PRESETS}
                onChange={setTtlSecs}
                customUnit="秒（0 = 永不过期）"
                min={0}
              />
            </div>
          )}
        </section>
      </div>
    </Drawer>
  );
}
