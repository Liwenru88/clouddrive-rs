import { useEffect, useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  FolderOpen,
  Globe,
  KeyRound,
  QrCode,
  Save,
  SlidersHorizontal,
} from 'lucide-react';
import { apiClient, isTauriRuntime } from '../../lib/api';
import {
  CACHE_EXTENSION_SUGGESTIONS,
  CHUNK_SIZE_PRESETS,
  DEFAULT_READ_LEN_PRESETS,
  FILE_SIZE_FILTER_PRESETS,
  META_TTL_PRESETS,
  MIN_READ_LEN_PRESETS,
  MOUNT_READ_MEM_PRESETS,
  RATE_LIMIT_PRESETS,
  READ_TIMEOUT_PRESETS,
  SESSION_GAP_PRESETS,
} from '../../lib/presets';
import type { ExtensionFilterMode, MountConfig, ProxyConfig, RouteMode } from '../../lib/types';
import { Drawer } from '../ui/Drawer';
import { PresetPillGroup } from '../ui/PresetPillGroup';
import { SegmentedControl } from '../ui/SegmentedControl';
import { TagChipsSelector } from '../ui/TagChipsSelector';
import { ToggleSwitch } from '../ui/ToggleSwitch';
import { useToast } from '../ui/Toast';
import { QuarkQrLoginBox } from './QuarkQrLoginBox';

export type MountConfigTab = 'basic' | 'cache' | 'network';

interface MountConfigEditorProps {
  mount: MountConfig;
  initialTab?: MountConfigTab;
  onSaved: (updated: MountConfig) => void;
  /** 若由 Drawer 外层托管提交按钮，传入 formId */
  formId?: string;
  hideSubmitButton?: boolean;
  onBusyChange?: (busy: boolean) => void;
}

/** 单云盘完整策略与凭据编辑器（被右侧抽屉与「设置 → 单云盘调优」共享复用） */
export function MountConfigEditor({
  mount,
  initialTab = 'basic',
  onSaved,
  formId = 'mount-config-editor-form',
  hideSubmitButton = false,
  onBusyChange,
}: MountConfigEditorProps) {
  const { pushToast } = useToast();
  const [subTab, setSubTab] = useState<MountConfigTab>(initialTab);
  const [saving, setSaving] = useState(false);
  const [showExpert, setShowExpert] = useState(false);

  // 基础与凭证
  const [name, setName] = useState(mount.name);
  const [enabled, setEnabled] = useState(mount.enabled);
  const [metaTtlSecs, setMetaTtlSecs] = useState(mount.meta_ttl_secs);
  const [quarkRenewMode, setQuarkRenewMode] = useState<'cookie' | 'qr'>('cookie');
  const [quarkCookie, setQuarkCookie] = useState('');
  const [quarkRootFid, setQuarkRootFid] = useState('0');
  const [preferTranscode302, setPreferTranscode302] = useState(false);
  const [localRootDir, setLocalRootDir] = useState('');
  const [webdavEndpoint, setWebdavEndpoint] = useState('');

  // 读缓冲、缓存与路由
  const [cacheEnabled, setCacheEnabled] = useState(mount.cache_policy.enabled);
  const [routeMode, setRouteMode] = useState<RouteMode>(mount.middlewares.route_mode);
  const [chunkSizeBytes, setChunkSizeBytes] = useState(mount.cache_policy.chunk_size_bytes);
  const [maxMemBytes, setMaxMemBytes] = useState(mount.cache_policy.max_memory_bytes);
  const [maxDownloadThreads, setMaxDownloadThreads] = useState(
    mount.cache_policy.max_download_threads || 4,
  );
  const [readAheadChunks, setReadAheadChunks] = useState(mount.cache_policy.read_ahead_chunks);
  const [extMode, setExtMode] = useState<ExtensionFilterMode>(
    mount.cache_policy.extension_filter_mode,
  );
  const [extensions, setExtensions] = useState<string[]>(mount.cache_policy.extensions);
  const [minFileSizeBytes, setMinFileSizeBytes] = useState(
    mount.cache_policy.min_file_size_bytes || 0,
  );
  const [maxFileSizeBytes, setMaxFileSizeBytes] = useState(
    mount.cache_policy.max_file_size_bytes || 0,
  );
  const [minReadLenBytes, setMinReadLenBytes] = useState(
    mount.cache_policy.min_read_length_bytes || 256 * 1024,
  );
  const [defaultReadLenBytes, setDefaultReadLenBytes] = useState(
    mount.cache_policy.default_read_length_bytes || 1024 * 1024,
  );
  const [sessionGapBytes, setSessionGapBytes] = useState(
    mount.cache_policy.session_gap_bytes || 512 * 1024,
  );
  const [rateLimitEnabled, setRateLimitEnabled] = useState(mount.middlewares.rate_limit.enabled);
  const [maxQps, setMaxQps] = useState(mount.middlewares.rate_limit.max_qps);
  const [maxConcurrentReads, setMaxConcurrentReads] = useState(
    mount.middlewares.rate_limit.max_concurrent_reads,
  );

  // 网络与双代理分流
  const [apiProxyUrl, setApiProxyUrl] = useState('');
  const [apiProxyUser, setApiProxyUser] = useState('');
  const [apiProxyPass, setApiProxyPass] = useState('');
  const [dataProxyUrl, setDataProxyUrl] = useState('');
  const [dataProxyUser, setDataProxyUser] = useState('');
  const [dataProxyPass, setDataProxyPass] = useState('');
  const [forceIpv4, setForceIpv4] = useState(false);
  const [readTimeoutSecs, setReadTimeoutSecs] = useState(30);

  useEffect(() => {
    setSubTab(initialTab);
  }, [initialTab, mount.id]);

  useEffect(() => {
    setName(mount.name);
    setEnabled(mount.enabled);
    setMetaTtlSecs(mount.meta_ttl_secs);
    setQuarkCookie('');
    setQuarkRootFid(String(mount.config_json.root_fid ?? '0'));
    setPreferTranscode302(Boolean(mount.config_json.prefer_transcode_302));
    setLocalRootDir(String(mount.config_json.root_dir ?? ''));
    setWebdavEndpoint(String(mount.config_json.endpoint ?? ''));

    setCacheEnabled(mount.cache_policy.enabled);
    setRouteMode(mount.middlewares.route_mode);
    setChunkSizeBytes(mount.cache_policy.chunk_size_bytes || 4 * 1024 * 1024);
    setMaxMemBytes(mount.cache_policy.max_memory_bytes || 128 * 1024 * 1024);
    setMaxDownloadThreads(mount.cache_policy.max_download_threads || 4);
    setReadAheadChunks(mount.cache_policy.read_ahead_chunks ?? 3);
    setExtMode(mount.cache_policy.extension_filter_mode ?? 'disabled');
    setExtensions(mount.cache_policy.extensions ?? []);
    setMinFileSizeBytes(mount.cache_policy.min_file_size_bytes || 0);
    setMaxFileSizeBytes(mount.cache_policy.max_file_size_bytes || 0);
    setMinReadLenBytes(mount.cache_policy.min_read_length_bytes || 256 * 1024);
    setDefaultReadLenBytes(mount.cache_policy.default_read_length_bytes || 1024 * 1024);
    setSessionGapBytes(mount.cache_policy.session_gap_bytes || 512 * 1024);

    setRateLimitEnabled(mount.middlewares.rate_limit.enabled);
    setMaxQps(mount.middlewares.rate_limit.max_qps || 20);
    setMaxConcurrentReads(mount.middlewares.rate_limit.max_concurrent_reads || 16);

    const apiP = mount.config_json.api_proxy as ProxyConfig | undefined;
    const dataP = mount.config_json.data_proxy as ProxyConfig | undefined;
    setApiProxyUrl(apiP?.url ?? '');
    setApiProxyUser(apiP?.username ?? '');
    setApiProxyPass(apiP?.password ?? '');
    setDataProxyUrl(dataP?.url ?? '');
    setDataProxyUser(dataP?.username ?? '');
    setDataProxyPass(dataP?.password ?? '');
    setForceIpv4(Boolean(mount.config_json.force_ipv4));
    setReadTimeoutSecs(Number(mount.config_json.read_timeout_secs ?? 30));
  }, [mount]);

  const buildProxy = (url: string, user: string, pass: string): ProxyConfig | null => {
    const clean = url.trim();
    if (!clean) return null;
    return {
      url: clean,
      username: user.trim() ? user.trim() : null,
      password: pass.trim() ? pass.trim() : null,
    };
  };

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault();
    setSaving(true);
    onBusyChange?.(true);
    try {
      const nextConfig: Record<string, unknown> = {
        ...mount.config_json,
        force_ipv4: forceIpv4,
        read_timeout_secs: readTimeoutSecs,
        api_proxy: buildProxy(apiProxyUrl, apiProxyUser, apiProxyPass),
        data_proxy: buildProxy(dataProxyUrl, dataProxyUser, dataProxyPass),
      };

      if (mount.provider_type === 'quark') {
        if (quarkCookie.trim()) {
          nextConfig.cookie = quarkCookie.trim();
        }
        nextConfig.root_fid = quarkRootFid.trim() || '0';
        nextConfig.prefer_transcode_302 = preferTranscode302;
      } else if (mount.provider_type === 'local' && localRootDir.trim()) {
        nextConfig.root_dir = localRootDir.trim();
      } else if (mount.provider_type === 'webdav' && webdavEndpoint.trim()) {
        nextConfig.endpoint = webdavEndpoint.trim();
      }

      const updated = await apiClient.updateMount(mount.id, {
        name: name.trim() || mount.name,
        enabled,
        meta_ttl_secs: metaTtlSecs,
        config_json: nextConfig,
        middlewares: {
          ...mount.middlewares,
          route_mode: routeMode,
          rate_limit: {
            enabled: rateLimitEnabled,
            max_qps: maxQps,
            max_concurrent_reads: maxConcurrentReads,
          },
        },
        cache_policy: {
          ...mount.cache_policy,
          enabled: cacheEnabled,
          chunk_size_bytes: chunkSizeBytes,
          min_read_length_bytes: minReadLenBytes,
          default_read_length_bytes: defaultReadLenBytes,
          session_gap_bytes: sessionGapBytes,
          max_download_threads: maxDownloadThreads,
          read_ahead_chunks: readAheadChunks,
          max_memory_bytes: maxMemBytes,
          min_file_size_bytes: minFileSizeBytes,
          max_file_size_bytes: maxFileSizeBytes,
          extension_filter_mode: extMode,
          extensions,
        },
      });
      setQuarkCookie('');
      onSaved(updated);
      pushToast({
        kind: 'success',
        title: `已更新「${updated.name}」策略配置`,
        description: quarkCookie.trim() ? '新 Cookie 已热更新并自动重置异常状态' : '新参数已实时生效',
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '保存云盘配置失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setSaving(false);
      onBusyChange?.(false);
    }
  };

  const handlePickLocalDir = async () => {
    const picked = await apiClient.pickLocalPaths(true);
    if (picked.length > 0) setLocalRootDir(picked[0]);
  };

  const maskedCookieHint =
    typeof mount.config_json.cookie === 'string' && mount.config_json.cookie
      ? mount.config_json.cookie
      : '已保存';

  return (
    <form id={formId} onSubmit={(e) => void handleSave(e)} className="space-y-5">
      <SegmentedControl<MountConfigTab>
        value={subTab}
        onChange={setSubTab}
        fullWidth
        options={[
          { value: 'basic', label: '基础与凭证', icon: <KeyRound className="h-3.5 w-3.5" /> },
          {
            value: 'cache',
            label: '读缓冲与路由',
            icon: <SlidersHorizontal className="h-3.5 w-3.5" />,
          },
          { value: 'network', label: '双代理与网络', icon: <Globe className="h-3.5 w-3.5" /> },
        ]}
      />

      {/* ==================== Tab 1: 基础与凭证 ==================== */}
      {subTab === 'basic' && (
        <div className="space-y-4">
          <div className="rounded-xl border border-border-main bg-subtle/60 p-4">
            <ToggleSwitch
              checked={enabled}
              onChange={setEnabled}
              label="启用此存储源"
              description="关闭后将暂停该云盘的读写与挂载响应，但会保留配置、凭证与全部目录规则。"
            />
          </div>

          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <label className="space-y-1">
              <span className="text-xs font-medium text-ink-primary">显示名称</span>
              <input
                value={name}
                onChange={(e) => setName(e.target.value)}
                required
                className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 text-xs text-ink-primary outline-none focus:border-sky-400"
              />
            </label>
            <div className="space-y-1">
              <span className="text-xs font-medium text-ink-primary">虚拟挂载路径与类型</span>
              <div className="flex items-center gap-2 rounded-lg border border-border-main bg-subtle/50 px-3 py-2 text-xs text-ink-muted">
                <span className="rounded bg-sky-500/15 px-1.5 py-0.5 text-[11px] text-sky-400">
                  {mount.provider_type}
                </span>
                <span className="font-mono">{mount.mount_path}</span>
              </div>
            </div>
          </div>

          <PresetPillGroup
            label="默认目录刷新周期（元数据 TTL）"
            description="有效期内直接读取本地 SQLite 目录索引，减少网盘 API 请求；可在「文件空间」按单个目录单独覆盖。"
            value={metaTtlSecs}
            options={META_TTL_PRESETS}
            onChange={setMetaTtlSecs}
            customUnit="秒（0 = 永不过期）"
            min={0}
          />

          {mount.provider_type === 'quark' && (
            <div className="space-y-3 rounded-xl border border-sky-500/25 bg-sky-500/5 p-4">
              <div className="space-y-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div className="text-xs font-medium text-ink-primary">
                      更新夸克登录凭证（留空则保持当前凭证）
                    </div>
                    <div className="font-mono text-[11px] text-ink-muted">
                      当前：{maskedCookieHint}
                    </div>
                  </div>
                  <SegmentedControl<'cookie' | 'qr'>
                    size="xs"
                    value={quarkRenewMode}
                    onChange={setQuarkRenewMode}
                    options={[
                      { value: 'cookie', label: '粘贴 Cookie', icon: <KeyRound className="h-3 w-3" /> },
                      { value: 'qr', label: '扫码无损续期', icon: <QrCode className="h-3 w-3" /> },
                    ]}
                  />
                </div>

                {quarkRenewMode === 'qr' ? (
                  <QuarkQrLoginBox
                    compact
                    active={subTab === 'basic' && quarkRenewMode === 'qr'}
                    onSuccess={(res) => {
                      setQuarkCookie(res.cookie);
                      pushToast({
                        kind: 'success',
                        title: '已扫码获取最新夸克凭证',
                        description: '点击下方「保存更改」即可无损热更新并解除过期告警',
                      });
                    }}
                    onReset={() => setQuarkCookie('')}
                  />
                ) : (
                  <textarea
                    rows={3}
                    value={quarkCookie}
                    onChange={(e) => setQuarkCookie(e.target.value)}
                    placeholder="粘贴新的完整 Cookie（含 __pus / __puus），提交后自动无损热替换并重置异常状态…"
                    className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
                  />
                )}
              </div>

              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <label className="space-y-1">
                  <span className="text-xs font-medium text-ink-primary">夸克根目录 FID</span>
                  <input
                    value={quarkRootFid}
                    onChange={(e) => setQuarkRootFid(e.target.value)}
                    placeholder="0（默认全部网盘）"
                    className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-1.5 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
                  />
                  <span className="block text-[11px] text-ink-muted">
                    填 0 表示整个网盘，填入指定文件夹 FID 可仅挂载该子目录
                  </span>
                </label>
                <div className="flex items-center rounded-lg border border-border-main bg-subtle/60 px-3 py-2">
                  <ToggleSwitch
                    size="sm"
                    checked={preferTranscode302}
                    onChange={setPreferTranscode302}
                    label="优先转码 302 直链"
                    description="公网带宽受限时省流；原画推荐关闭防 412"
                  />
                </div>
              </div>
            </div>
          )}

          {mount.provider_type === 'local' && (
            <div className="space-y-1.5">
              <span className="text-xs font-medium text-ink-primary">映射的宿主机本地目录</span>
              <div className="flex gap-2">
                <input
                  value={localRootDir}
                  onChange={(e) => setLocalRootDir(e.target.value)}
                  className="flex-1 rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
                />
                {isTauriRuntime() && (
                  <button
                    type="button"
                    onClick={() => void handlePickLocalDir()}
                    className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs text-ink-primary hover:border-sky-400/60"
                  >
                    <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                    选择目录
                  </button>
                )}
              </div>
            </div>
          )}

          {mount.provider_type === 'webdav' && (
            <label className="block space-y-1">
              <span className="text-xs font-medium text-ink-primary">上游 WebDAV 地址</span>
              <input
                value={webdavEndpoint}
                onChange={(e) => setWebdavEndpoint(e.target.value)}
                className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
              />
            </label>
          )}
        </div>
      )}

      {/* ==================== Tab 2: 读缓冲与路由 ==================== */}
      {subTab === 'cache' && (
        <div className="space-y-5">
          <div className="rounded-xl border border-border-main bg-subtle/60 p-4">
            <ToggleSwitch
              checked={cacheEnabled}
              onChange={setCacheEnabled}
              label="启用分块内存与磁盘缓存"
              description="开启后视频播放与顺序读取会经过 L1 内存热块与 L2 磁盘分段缓存，大幅降低回源卡顿。"
            />
          </div>

          <div className="space-y-1.5">
            <div className="text-xs font-medium text-ink-primary">播放与下载路由策略</div>
            <div className="text-[11px] text-ink-muted">
              控制 HTTP `/stream/` 直链走本机缓存代理还是直接 302 跳转（夸克原画会自动保护不跳 302 防止 412）
            </div>
            <SegmentedControl<RouteMode>
              value={routeMode}
              onChange={setRouteMode}
              options={[
                { value: 'auto', label: '自动策略', badge: '推荐' },
                { value: 'proxy_only', label: '强制本机代理' },
                { value: 'prefer302', label: '优先 302 直连' },
              ]}
            />
          </div>

          <PresetPillGroup
            label="顺序流分块大小"
            description="大文件顺序播放或下载时单次向云端拉取的分块大小，4 MiB 兼顾起播速度与吞吐。"
            value={chunkSizeBytes}
            options={CHUNK_SIZE_PRESETS}
            onChange={setChunkSizeBytes}
            customUnit="MiB"
            unitFactor={1024 * 1024}
            min={1}
            max={32}
          />

          <PresetPillGroup
            label="单云盘独立内存热块池上限"
            description="每个云盘独享 L1 内存缓存池，多盘同时播放互不抢占驱逐。"
            value={maxMemBytes}
            options={MOUNT_READ_MEM_PRESETS}
            onChange={setMaxMemBytes}
            customUnit="MiB"
            unitFactor={1024 * 1024}
            min={16}
            max={2048}
          />

          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-2 rounded-xl border border-border-main bg-subtle/50 p-3.5">
              <div className="flex items-center justify-between text-xs">
                <span className="font-medium text-ink-primary">并行下载线程数</span>
                <span className="font-mono font-semibold text-sky-400">{maxDownloadThreads} 线程</span>
              </div>
              <input
                type="range"
                min={1}
                max={16}
                value={maxDownloadThreads}
                onChange={(e) => setMaxDownloadThreads(Number(e.target.value))}
                className="w-full accent-sky-400"
              />
              <div className="text-[11px] text-ink-muted">推荐 4 线程，过高可能触发网盘限速</div>
            </div>

            <div className="space-y-2 rounded-xl border border-border-main bg-subtle/50 p-3.5">
              <div className="flex items-center justify-between text-xs">
                <span className="font-medium text-ink-primary">顺序预读超前块数</span>
                <span className="font-mono font-semibold text-sky-400">{readAheadChunks} 块</span>
              </div>
              <input
                type="range"
                min={0}
                max={8}
                value={readAheadChunks}
                onChange={(e) => setReadAheadChunks(Number(e.target.value))}
                className="w-full accent-sky-400"
              />
              <div className="text-[11px] text-ink-muted">0 为关闭预读，3 块适合 4K 流畅播</div>
            </div>
          </div>

          <div className="space-y-3 rounded-xl border border-border-main bg-subtle/50 p-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <div className="text-xs font-medium text-ink-primary">缓存扩展名过滤规则</div>
                <div className="text-[11px] text-ink-muted">
                  决定哪些后缀的文件允许写入缓存（可按目录单独覆盖）
                </div>
              </div>
              <SegmentedControl<ExtensionFilterMode>
                size="xs"
                value={extMode}
                onChange={setExtMode}
                options={[
                  { value: 'disabled', label: '全部缓存' },
                  { value: 'include', label: '仅包含' },
                  { value: 'exclude', label: '排除' },
                ]}
              />
            </div>

            {extMode !== 'disabled' && (
              <TagChipsSelector
                selected={extensions}
                suggestions={CACHE_EXTENSION_SUGGESTIONS}
                onChange={setExtensions}
              />
            )}
          </div>

          {/* 专家调优折叠区 */}
          <div className="rounded-xl border border-border-main bg-subtle/40">
            <button
              type="button"
              onClick={() => setShowExpert((v) => !v)}
              className="flex w-full items-center justify-between px-4 py-3 text-left text-xs font-medium text-ink-secondary hover:text-ink-primary"
            >
              <span>展开高级调优（自适应探针读长、文件体积过滤、防风控限流）</span>
              {showExpert ? (
                <ChevronDown className="h-4 w-4 text-ink-muted" />
              ) : (
                <ChevronRight className="h-4 w-4 text-ink-muted" />
              )}
            </button>

            {showExpert && (
              <div className="space-y-4 border-t border-border-main p-4">
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <label className="space-y-1 text-xs">
                    <span className="font-medium text-ink-primary">仅缓存大于此体积的文件</span>
                    <select
                      value={minFileSizeBytes}
                      onChange={(e) => setMinFileSizeBytes(Number(e.target.value))}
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
                    <span className="font-medium text-ink-primary">不缓存超过此体积的文件</span>
                    <select
                      value={maxFileSizeBytes}
                      onChange={(e) => setMaxFileSizeBytes(Number(e.target.value))}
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

                <PresetPillGroup
                  label="探针态最小读长（防缩略图放大）"
                  description="访达快速预览或随机小读时使用的最小回源块，防止 64 KiB 读请求放大拉取 4 MiB。"
                  value={minReadLenBytes}
                  options={MIN_READ_LEN_PRESETS}
                  onChange={setMinReadLenBytes}
                  customUnit="KiB"
                  unitFactor={1024}
                  min={16}
                  max={4096}
                />

                <PresetPillGroup
                  label="预热态默认读长"
                  description="检测到顺序读取初期使用的过渡读长，随后自动攀升至顺序流分块大小。"
                  value={defaultReadLenBytes}
                  options={DEFAULT_READ_LEN_PRESETS}
                  onChange={setDefaultReadLenBytes}
                  customUnit="KiB"
                  unitFactor={1024}
                  min={64}
                  max={8192}
                />

                <PresetPillGroup
                  label="连续顺序会话间隙阈值"
                  description="两次读取偏移差小于此值即视为连续顺序播放，触发读长自适应攀升。"
                  value={sessionGapBytes}
                  options={SESSION_GAP_PRESETS}
                  onChange={setSessionGapBytes}
                  customUnit="KiB"
                  unitFactor={1024}
                  min={64}
                />

                <div className="space-y-3 rounded-lg border border-border-main bg-subtle/60 p-3.5">
                  <ToggleSwitch
                    size="sm"
                    checked={rateLimitEnabled}
                    onChange={setRateLimitEnabled}
                    label="启用防风控 QPS 与并发读保护"
                    description="防止批量刮削目录时过快触发网盘 429 限流。"
                  />
                  {rateLimitEnabled && (
                    <div className="space-y-2 pt-1">
                      <div className="flex flex-wrap gap-1.5">
                        {RATE_LIMIT_PRESETS.map((p) => {
                          const active = maxQps === p.qps && maxConcurrentReads === p.reads;
                          return (
                            <button
                              key={p.id}
                              type="button"
                              onClick={() => {
                                setMaxQps(p.qps);
                                setMaxConcurrentReads(p.reads);
                              }}
                              className={`rounded-lg border px-2.5 py-1 text-xs font-medium ${
                                active
                                  ? 'border-sky-400/70 bg-sky-500/18 text-sky-400'
                                  : 'border-border-main bg-surface text-ink-secondary hover:text-ink-primary'
                              }`}
                            >
                              {p.label}
                            </button>
                          );
                        })}
                      </div>
                      <div className="grid grid-cols-2 gap-2.5">
                        <label className="space-y-1 text-[11px] text-ink-muted">
                          <span>控制面 QPS 上限</span>
                          <input
                            type="number"
                            min={1}
                            max={200}
                            value={maxQps}
                            onChange={(e) => setMaxQps(Math.max(1, Number(e.target.value)))}
                            className="w-full rounded-lg border border-border-strong bg-surface px-2.5 py-1 text-xs tabular-nums text-ink-primary"
                          />
                        </label>
                        <label className="space-y-1 text-[11px] text-ink-muted">
                          <span>最大并发读流数</span>
                          <input
                            type="number"
                            min={1}
                            max={64}
                            value={maxConcurrentReads}
                            onChange={(e) =>
                              setMaxConcurrentReads(Math.max(1, Number(e.target.value)))
                            }
                            className="w-full rounded-lg border border-border-strong bg-surface px-2.5 py-1 text-xs tabular-nums text-ink-primary"
                          />
                        </label>
                      </div>
                    </div>
                  )}
                </div>
              </div>
            )}
          </div>
        </div>
      )}

      {/* ==================== Tab 3: 双代理与网络 ==================== */}
      {subTab === 'network' && (
        <div className="space-y-4">
          <div className="rounded-xl border border-border-main bg-subtle/60 p-4">
            <ToggleSwitch
              checked={forceIpv4}
              onChange={setForceIpv4}
              label="强制 IPv4 连接"
              description="规避部分运营商或校园网 IPv6 路由丢包导致的视频首帧缓慢与断流。"
            />
          </div>

          <PresetPillGroup
            label="上游单次读取超时时间"
            description="等待云端响应数据流的最长时间，超时将自动触发重试或熔断保护。"
            value={readTimeoutSecs}
            options={READ_TIMEOUT_PRESETS}
            onChange={setReadTimeoutSecs}
            customUnit="秒"
            min={5}
            max={300}
          />

          <div className="space-y-3 rounded-xl border border-border-main bg-subtle/50 p-4">
            <div>
              <div className="text-xs font-medium text-ink-primary">
                API 控制面代理（可选）
              </div>
              <div className="text-[11px] text-ink-muted">
                仅用于列目录、解析直链、上传鉴权请求；支持 http:// / https:// / socks5://
              </div>
            </div>
            <input
              value={apiProxyUrl}
              onChange={(e) => setApiProxyUrl(e.target.value)}
              placeholder="留空直连，例如 http://127.0.0.1:7890 或 socks5://127.0.0.1:7891"
              className="w-full rounded-lg border border-border-strong bg-surface px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
            />
            {apiProxyUrl.trim() && (
              <div className="grid grid-cols-2 gap-2.5">
                <input
                  value={apiProxyUser}
                  onChange={(e) => setApiProxyUser(e.target.value)}
                  placeholder="代理用户名（可选）"
                  className="rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs text-ink-primary outline-none"
                />
                <input
                  type="password"
                  value={apiProxyPass}
                  onChange={(e) => setApiProxyPass(e.target.value)}
                  placeholder="代理密码（留空或 *** 保持原密码）"
                  className="rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs text-ink-primary outline-none"
                />
              </div>
            )}
          </div>

          <div className="space-y-3 rounded-xl border border-border-main bg-subtle/50 p-4">
            <div>
              <div className="text-xs font-medium text-ink-primary">
                CDN 数据面代理（可选，留空即大流量直连）
              </div>
              <div className="text-[11px] text-ink-muted">
                与 API 代理彻底分离：仅配置 API 代理、此处留空即可实现列表走代理、视频大流量高速直连 CDN。
              </div>
            </div>
            <input
              value={dataProxyUrl}
              onChange={(e) => setDataProxyUrl(e.target.value)}
              placeholder="留空表示大流量数据直连 CDN"
              className="w-full rounded-lg border border-border-strong bg-surface px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
            />
            {dataProxyUrl.trim() && (
              <div className="grid grid-cols-2 gap-2.5">
                <input
                  value={dataProxyUser}
                  onChange={(e) => setDataProxyUser(e.target.value)}
                  placeholder="数据代理用户名（可选）"
                  className="rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs text-ink-primary outline-none"
                />
                <input
                  type="password"
                  value={dataProxyPass}
                  onChange={(e) => setDataProxyPass(e.target.value)}
                  placeholder="数据代理密码（可选）"
                  className="rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs text-ink-primary outline-none"
                />
              </div>
            )}
          </div>
        </div>
      )}

      {!hideSubmitButton && (
        <div className="flex justify-end pt-2">
          <button
            type="submit"
            disabled={saving}
            className="inline-flex items-center gap-1.5 rounded-lg bg-sky-500 px-4 py-2 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-50"
          >
            <Save className="h-3.5 w-3.5" />
            {saving ? '保存中…' : '保存云盘配置'}
          </button>
        </div>
      )}
    </form>
  );
}

interface MountConfigDrawerProps {
  mount: MountConfig | null;
  initialTab?: MountConfigTab;
  onClose: () => void;
  onSaved: (updated: MountConfig) => void;
}

export function MountConfigDrawer({
  mount,
  initialTab = 'basic',
  onClose,
  onSaved,
}: MountConfigDrawerProps) {
  const [busy, setBusy] = useState(false);

  return (
    <Drawer
      open={Boolean(mount)}
      title={mount ? `配置存储源 · ${mount.name}` : '配置存储源'}
      subtitle={mount ? `${mount.provider_type} · ${mount.mount_path}` : undefined}
      icon={<SlidersHorizontal className="h-5 w-5 text-sky-400" />}
      onClose={onClose}
      footer={
        <>
          <button
            type="button"
            disabled={busy}
            onClick={onClose}
            className="rounded-lg border border-border-strong bg-surface px-3.5 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated"
          >
            关闭
          </button>
          <button
            type="submit"
            form="drawer-mount-config-form"
            disabled={busy}
            className="inline-flex items-center gap-1.5 rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-50"
          >
            <Save className="h-3.5 w-3.5" />
            {busy ? '保存中…' : '保存并热生效'}
          </button>
        </>
      }
    >
      {mount && (
        <MountConfigEditor
          mount={mount}
          initialTab={initialTab}
          formId="drawer-mount-config-form"
          hideSubmitButton
          onBusyChange={setBusy}
          onSaved={(updated) => {
            onSaved(updated);
            onClose();
          }}
        />
      )}
    </Drawer>
  );
}
