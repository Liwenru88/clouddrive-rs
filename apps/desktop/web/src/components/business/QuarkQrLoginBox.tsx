import { useCallback, useEffect, useRef, useState } from 'react';
import { CheckCircle2, Loader2, QrCode, RefreshCw, ShieldCheck, Smartphone } from 'lucide-react';
import { apiClient } from '../../lib/api';
import type { QuarkQrSessionReply, QuarkQrStatus } from '../../lib/types';

export interface QuarkQrLoginSuccess {
  cookie: string;
  nickname: string | null;
  hasPuus: boolean;
}

interface QuarkQrLoginBoxProps {
  /** 仅在组件实际可见并处于扫码标签页时才创建会话并轮询 */
  active: boolean;
  /** 扫码成功拿到完整 Cookie 后的回调 */
  onSuccess: (result: QuarkQrLoginSuccess) => void;
  /** 重新扫码时清空旧结果 */
  onReset?: () => void;
  /** 紧凑模式（用于右侧抽屉续期场景） */
  compact?: boolean;
}

export function QuarkQrLoginBox({
  active,
  onSuccess,
  onReset,
  compact = false,
}: QuarkQrLoginBoxProps) {
  const [session, setSession] = useState<QuarkQrSessionReply | null>(null);
  const [status, setStatus] = useState<QuarkQrStatus | 'loading'>('loading');
  const [message, setMessage] = useState('正在向夸克官方获取登录二维码…');
  const [remainingSecs, setRemainingSecs] = useState(0);
  const [confirmedInfo, setConfirmedInfo] = useState<QuarkQrLoginSuccess | null>(null);

  const onSuccessRef = useRef(onSuccess);
  const onResetRef = useRef(onReset);
  onSuccessRef.current = onSuccess;
  onResetRef.current = onReset;

  const startFreshSession = useCallback(async () => {
    setConfirmedInfo(null);
    onResetRef.current?.();
    setStatus('loading');
    setMessage('正在向夸克官方获取登录二维码…');
    try {
      const next = await apiClient.startQuarkQrLogin();
      setSession(next);
      setRemainingSecs(next.expires_in_secs);
      setStatus('waiting');
      setMessage('请打开手机夸克 App「扫一扫」扫描二维码并确认登录');
    } catch (err) {
      setSession(null);
      setStatus('failed');
      setMessage(err instanceof Error ? err.message : '获取二维码失败，请检查网络后重试');
    }
  }, []);

  // 激活时自动生成二维码；切换隐藏时暂停轮询
  useEffect(() => {
    if (!active) return;
    if (confirmedInfo) return;
    void startFreshSession();
  }, [active, confirmedInfo, startFreshSession]);

  // 每 2 秒轮询扫码确认状态
  useEffect(() => {
    if (!active || !session || status !== 'waiting') return;
    let cancelled = false;

    const timer = window.setInterval(() => {
      void apiClient
        .pollQuarkQrLogin(session.session_id)
        .then((res) => {
          if (cancelled) return;
          setMessage(res.message);
          if (res.status === 'confirmed' && res.cookie) {
            const payload: QuarkQrLoginSuccess = {
              cookie: res.cookie,
              nickname: res.nickname ?? null,
              hasPuus: res.has_puus,
            };
            setStatus('confirmed');
            setConfirmedInfo(payload);
            onSuccessRef.current(payload);
          } else if (res.status === 'expired' || res.status === 'failed') {
            setStatus(res.status);
          }
        })
        .catch((err) => {
          if (cancelled) return;
          setStatus('failed');
          setMessage(err instanceof Error ? err.message : '轮询扫码状态失败，请刷新重试');
        });
    }, 2000);

    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [active, session, status]);

  // 倒计时展示
  useEffect(() => {
    if (!active || status !== 'waiting') return;
    const timer = window.setInterval(() => {
      setRemainingSecs((prev) => {
        if (prev <= 1) {
          setStatus('expired');
          setMessage('二维码已过期，请点击刷新重新获取');
          return 0;
        }
        return prev - 1;
      });
    }, 1000);
    return () => window.clearInterval(timer);
  }, [active, status]);

  if (status === 'confirmed' && confirmedInfo) {
    return (
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-emerald-500/40 bg-emerald-500/10 p-4">
        <div className="flex items-start gap-2.5">
          <CheckCircle2 className="mt-0.5 h-5 w-5 shrink-0 text-emerald-400" />
          <div className="space-y-1">
            <div className="text-xs font-semibold text-ink-primary">
              扫码登录成功
              {confirmedInfo.nickname ? ` · 账号「${confirmedInfo.nickname}」` : ''}
            </div>
            <div className="flex flex-wrap items-center gap-2 text-[11px] text-ink-secondary">
              <span className="inline-flex items-center gap-1 text-emerald-400">
                <ShieldCheck className="h-3.5 w-3.5" />
                {confirmedInfo.hasPuus
                  ? '已自动获取完整凭证（含 __pus 与 __puus）'
                  : '已获取基础登录凭证，后端将自动续期 __puus'}
              </span>
            </div>
          </div>
        </div>
        <button
          type="button"
          onClick={() => void startFreshSession()}
          className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-surface px-2.5 py-1.5 text-[11px] font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary"
        >
          <RefreshCw className="h-3 w-3" />
          换号重扫
        </button>
      </div>
    );
  }

  const qrDataUrl = session
    ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(session.qr_svg)}`
    : null;
  const qrSizeClass = compact ? 'h-36 w-36' : 'h-44 w-44';

  return (
    <div
      className={`flex flex-col items-center gap-4 rounded-xl border border-border-main bg-surface/80 p-4 sm:flex-row ${
        compact ? 'sm:gap-4' : 'sm:gap-5'
      }`}
    >
      {/* 二维码画布区（白底高对比静区，深浅主题均可秒扫） */}
      <div
        className={`relative flex shrink-0 items-center justify-center overflow-hidden rounded-xl border border-border-strong bg-white p-2 shadow-xs ${qrSizeClass}`}
      >
        {status === 'loading' && (
          <div className="flex flex-col items-center gap-2 text-slate-500">
            <Loader2 className="h-6 w-6 animate-spin text-sky-500" />
            <span className="text-[11px]">生成中…</span>
          </div>
        )}

        {qrDataUrl && status !== 'loading' && (
          <img
            src={qrDataUrl}
            alt="夸克网盘扫码登录二维码"
            className={`h-full w-full object-contain ${
              status === 'expired' || status === 'failed' ? 'opacity-20 blur-[1px]' : ''
            }`}
          />
        )}

        {(status === 'expired' || status === 'failed') && (
          <button
            type="button"
            onClick={() => void startFreshSession()}
            className="absolute inset-0 flex flex-col items-center justify-center gap-1.5 bg-slate-950/65 px-2 text-center text-xs font-semibold text-white transition-colors hover:bg-slate-950/75"
          >
            <RefreshCw className="h-5 w-5 text-sky-400" />
            <span>{status === 'expired' ? '二维码已过期' : '加载失败'}</span>
            <span className="rounded bg-sky-500 px-2 py-0.5 text-[10px] text-slate-950">
              点击刷新
            </span>
          </button>
        )}
      </div>

      {/* 右侧引导说明与状态 */}
      <div className="min-w-0 flex-1 space-y-2.5 text-center sm:text-left">
        <div className="flex flex-wrap items-center justify-center gap-2 sm:justify-start">
          <span className="inline-flex items-center gap-1.5 text-xs font-semibold text-ink-primary">
            <Smartphone className="h-4 w-4 text-sky-400" />
            使用手机「夸克 App」扫码登录
          </span>
          {status === 'waiting' && remainingSecs > 0 && (
            <span className="rounded-full bg-sky-500/15 px-2 py-0.5 font-mono text-[10px] tabular-nums text-sky-400">
              有效 {remainingSecs}s
            </span>
          )}
        </div>

        <p
          className={`text-[11px] leading-relaxed ${
            status === 'failed'
              ? 'text-rose-400'
              : status === 'expired'
                ? 'text-amber-400'
                : 'text-ink-secondary'
          }`}
        >
          {message}
        </p>

        <ol className="space-y-1 text-[11px] text-ink-muted">
          <li>1. 打开手机夸克 App，点击搜索框右侧「扫一扫」图标</li>
          <li>2. 对准左侧二维码，并在手机端点击「确认登录」</li>
          <li>3. 确认后自动获取凭证并保存在本机 SQLite，无需手动抓包</li>
        </ol>

        <div className="flex flex-wrap items-center justify-center gap-2 pt-0.5 sm:justify-start">
          <button
            type="button"
            disabled={status === 'loading'}
            onClick={() => void startFreshSession()}
            className="inline-flex items-center gap-1 rounded-lg border border-border-strong bg-subtle px-2.5 py-1 text-[11px] font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
          >
            <QrCode className="h-3 w-3 text-sky-400" />
            刷新二维码
          </button>
        </div>
      </div>
    </div>
  );
}
