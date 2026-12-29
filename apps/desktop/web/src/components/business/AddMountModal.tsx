import { useState } from 'react';
import { Cloud, FolderOpen, Globe, HardDrive, KeyRound, QrCode, Sparkles } from 'lucide-react';
import { apiClient, isTauriRuntime } from '../../lib/api';
import { META_TTL_PRESETS } from '../../lib/presets';
import type { MountConfig } from '../../lib/types';
import { Modal } from '../ui/Modal';
import { PresetPillGroup } from '../ui/PresetPillGroup';
import { SegmentedControl } from '../ui/SegmentedControl';
import { ToggleSwitch } from '../ui/ToggleSwitch';
import { useToast } from '../ui/Toast';
import { QuarkQrLoginBox, type QuarkQrLoginSuccess } from './QuarkQrLoginBox';

type ProviderKind = 'quark' | 'local' | 'webdav';
type QuarkAuthMode = 'qr' | 'cookie';

interface AddMountModalProps {
  open: boolean;
  onClose: () => void;
  onCreated: (created: MountConfig) => void;
}

export function AddMountModal({ open, onClose, onCreated }: AddMountModalProps) {
  const { pushToast } = useToast();
  const [providerType, setProviderType] = useState<ProviderKind>('quark');
  const [name, setName] = useState('夸克网盘');
  const [mountPath, setMountPath] = useState('/quark');
  const [metaTtl, setMetaTtl] = useState(300);

  // 夸克专属
  const [quarkAuthMode, setQuarkAuthMode] = useState<QuarkAuthMode>('qr');
  const [quarkCookie, setQuarkCookie] = useState('');
  const [rootFid, setRootFid] = useState('0');
  const [preferTranscode302, setPreferTranscode302] = useState(false);

  // 本地目录
  const [localDir, setLocalDir] = useState('');

  // WebDAV
  const [webdavEndpoint, setWebdavEndpoint] = useState('http://127.0.0.1:5244/dav');

  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const selectProvider = (next: ProviderKind) => {
    setProviderType(next);
    setError(null);
    if (next === 'quark') {
      setName('夸克网盘');
      setMountPath('/quark');
      setMetaTtl(300);
    } else if (next === 'local') {
      setName('本地影视目录');
      setMountPath('/local-media');
      setMetaTtl(60);
    } else {
      setName('WebDAV 网盘');
      setMountPath('/webdav');
      setMetaTtl(300);
    }
  };

  const handlePickLocalFolder = async () => {
    const picked = await apiClient.pickLocalPaths(true);
    if (picked.length > 0) {
      setLocalDir(picked[0]);
      const baseName = picked[0].split('/').filter(Boolean).pop();
      if (baseName) {
        setName(baseName);
      }
    }
  };

  const handleQrSuccess = (res: QuarkQrLoginSuccess) => {
    setQuarkCookie(res.cookie);
    setError(null);
    if (res.nickname && (name.trim() === '' || name.trim() === '夸克网盘')) {
      setName(`夸克网盘 (${res.nickname})`);
    }
    pushToast({
      kind: 'success',
      title: res.nickname ? `夸克扫码成功：${res.nickname}` : '夸克扫码登录成功',
      description: '已自动填入完整登录凭证，点击「确认添加存储源」即可完成接入',
    });
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError(null);
    if (providerType === 'quark' && !quarkCookie.trim()) {
      setError(
        quarkAuthMode === 'qr'
          ? '请先使用手机夸克 App 扫描二维码并确认登录'
          : '请输入夸克网盘完整 Cookie',
      );
      return;
    }
    setSubmitting(true);

    let config_json: Record<string, unknown>;
    if (providerType === 'quark') {
      config_json = {
        cookie: quarkCookie.trim(),
        root_fid: rootFid.trim() || '0',
        prefer_transcode_302: preferTranscode302,
      };
    } else if (providerType === 'local') {
      config_json = { root_dir: localDir.trim() };
    } else {
      config_json = { endpoint: webdavEndpoint.trim(), base_path: '/' };
    }

    try {
      const created = await apiClient.createMount({
        name: name.trim(),
        mount_path: mountPath.trim(),
        provider_type: providerType,
        config_json,
        meta_ttl_secs: metaTtl,
      });
      setQuarkCookie('');
      pushToast({
        kind: 'success',
        title: `已添加存储源「${created.name}」`,
        description: `虚拟路径 ${created.mount_path}，现在可将其挂载为本机磁盘`,
      });
      onCreated(created);
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      open={open}
      title="添加云盘 / 存储源"
      subtitle="先连接存储源，随后可直接在文件空间浏览或一键挂载为本机真实磁盘"
      icon={<Cloud className="h-5 w-5 text-sky-400" />}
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
            form="add-mount-modal-form"
            disabled={submitting || (providerType === 'quark' && !quarkCookie.trim())}
            className="rounded-lg bg-sky-500 px-4 py-1.5 text-xs font-medium text-slate-950 hover:bg-sky-400 disabled:opacity-40"
          >
            {submitting
              ? '正在连接…'
              : providerType === 'quark' && quarkAuthMode === 'qr' && !quarkCookie.trim()
                ? '等待扫码确认…'
                : '确认添加存储源'}
          </button>
        </>
      }
    >
      <form id="add-mount-modal-form" onSubmit={(e) => void handleSubmit(e)} className="space-y-4">
        {/* 驱动卡片三选一 */}
        <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
          {[
            {
              id: 'quark' as const,
              title: '夸克网盘原生',
              badge: '主力推荐',
              badgeClass: 'bg-sky-500/20 text-sky-400',
              desc: 'Cookie 自动续期、防 412 原画代理、秒传与 64 KiB 流式上传',
              icon: <Sparkles className="h-4 w-4 text-sky-400" />,
            },
            {
              id: 'local' as const,
              title: '本机目录源',
              badge: '完整读写',
              badgeClass: 'bg-emerald-500/20 text-emerald-400',
              desc: '映射宿主机任意目录，用于跨云中转、联调与统一 WebDAV 共享',
              icon: <HardDrive className="h-4 w-4 text-emerald-400" />,
            },
            {
              id: 'webdav' as const,
              title: 'WebDAV 桥接',
              badge: '开发中预览',
              badgeClass: 'bg-amber-500/20 text-amber-400',
              desc: '桥接外部 OpenList / WebDAV（当前后端仅支持配置与测活）',
              icon: <Globe className="h-4 w-4 text-amber-400" />,
            },
          ].map((item) => {
            const active = providerType === item.id;
            return (
              <button
                key={item.id}
                type="button"
                onClick={() => selectProvider(item.id)}
                className={`rounded-xl border p-3 text-left transition-all ${
                  active
                    ? 'border-sky-400/70 bg-sky-500/12 ring-1 ring-sky-400/30'
                    : 'border-border-main bg-subtle/60 hover:border-border-strong'
                }`}
              >
                <div className="flex items-center justify-between gap-1">
                  <span className="inline-flex items-center gap-1.5 text-xs font-semibold text-ink-primary">
                    {item.icon}
                    {item.title}
                  </span>
                  <span className={`rounded px-1.5 py-0.5 text-[10px] ${item.badgeClass}`}>
                    {item.badge}
                  </span>
                </div>
                <p className="mt-1.5 text-[11px] leading-relaxed text-ink-muted">{item.desc}</p>
              </button>
            );
          })}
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
          <label className="space-y-1">
            <span className="text-xs font-medium text-ink-primary">虚拟挂载根路径</span>
            <input
              value={mountPath}
              onChange={(e) => setMountPath(e.target.value)}
              placeholder="/quark"
              required
              className="w-full rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
            />
          </label>
        </div>

        {providerType === 'quark' && (
          <div className="space-y-3 rounded-xl border border-border-main bg-subtle/50 p-3.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="text-xs font-medium text-ink-primary">登录授权方式</span>
              <SegmentedControl<QuarkAuthMode>
                size="xs"
                value={quarkAuthMode}
                onChange={(mode) => {
                  setQuarkAuthMode(mode);
                  setError(null);
                }}
                options={[
                  {
                    value: 'qr',
                    label: '手机扫码登录（推荐）',
                    icon: <QrCode className="h-3.5 w-3.5" />,
                  },
                  {
                    value: 'cookie',
                    label: '手动粘贴 Cookie',
                    icon: <KeyRound className="h-3.5 w-3.5" />,
                  },
                ]}
              />
            </div>

            {quarkAuthMode === 'qr' ? (
              <QuarkQrLoginBox
                active={open && providerType === 'quark' && quarkAuthMode === 'qr'}
                onSuccess={handleQrSuccess}
                onReset={() => setQuarkCookie('')}
              />
            ) : (
              <label className="block space-y-1">
                <span className="text-xs font-medium text-ink-primary">
                  夸克 pan.quark.cn 完整 Cookie（含 __pus / __puus）
                </span>
                <textarea
                  rows={3}
                  value={quarkCookie}
                  onChange={(e) => setQuarkCookie(e.target.value)}
                  placeholder="__pus=...; __puus=...; ..."
                  required
                  className="w-full rounded-lg border border-border-strong bg-surface px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
                />
                <span className="block text-[11px] text-ink-muted">
                  凭证仅保存在本机 SQLite 并由后端自动续期，所有对外接口均脱敏展示。
                </span>
              </label>
            )}

            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <label className="space-y-1">
                <span className="text-xs font-medium text-ink-primary">根目录 FID（默认 0 全部）</span>
                <input
                  value={rootFid}
                  onChange={(e) => setRootFid(e.target.value)}
                  className="w-full rounded-lg border border-border-strong bg-surface px-3 py-1.5 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
                />
              </label>
              <div className="flex items-center">
                <ToggleSwitch
                  size="sm"
                  checked={preferTranscode302}
                  onChange={setPreferTranscode302}
                  label="优先转码 302"
                  description="公网受限时省流，原画默认关闭"
                />
              </div>
            </div>
          </div>
        )}

        {providerType === 'local' && (
          <div className="space-y-1.5">
            <span className="text-xs font-medium text-ink-primary">宿主机本地目录</span>
            <div className="flex gap-2">
              <input
                value={localDir}
                onChange={(e) => setLocalDir(e.target.value)}
                placeholder="/Users/yourname/Movies"
                required
                className="flex-1 rounded-lg border border-border-strong bg-subtle px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
              />
              {isTauriRuntime() && (
                <button
                  type="button"
                  onClick={() => void handlePickLocalFolder()}
                  className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-elevated px-3 py-2 text-xs text-ink-primary hover:border-sky-400/60"
                >
                  <FolderOpen className="h-3.5 w-3.5 text-sky-400" />
                  浏览选择
                </button>
              )}
            </div>
          </div>
        )}

        {providerType === 'webdav' && (
          <div className="space-y-2 rounded-xl border border-amber-500/30 bg-amber-500/5 p-3.5">
            <div className="text-[11px] text-amber-300">
              提示：上游 WebDAV 驱动当前为预览骨架（完整 PROPFIND/Range 实现在后续迭代），暂仅支持添加与连通性配置。
            </div>
            <label className="block space-y-1">
              <span className="text-xs font-medium text-ink-primary">上游 WebDAV Endpoint</span>
              <input
                value={webdavEndpoint}
                onChange={(e) => setWebdavEndpoint(e.target.value)}
                required
                className="w-full rounded-lg border border-border-strong bg-surface px-3 py-2 font-mono text-xs text-ink-primary outline-none focus:border-sky-400"
              />
            </label>
          </div>
        )}

        <PresetPillGroup
          label="默认目录刷新周期（元数据 TTL）"
          description="有效期内直接读本地索引，减少高频列目录请求。"
          value={metaTtl}
          options={META_TTL_PRESETS}
          onChange={setMetaTtl}
          customUnit="秒"
          min={5}
        />

        {error && (
          <div className="rounded-lg border border-rose-500/40 bg-rose-950/35 px-3 py-2 text-xs text-rose-300">
            {error}
          </div>
        )}
      </form>
    </Modal>
  );
}
