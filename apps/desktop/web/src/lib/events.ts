import { listen } from '@tauri-apps/api/event';
import { isTauriRuntime } from './api';
import type { VfsEvent } from './types';

/**
 * 统一双端实时事件订阅：
 * - Tauri 桌面端监听原生 `vfs-event`；
 * - 无头 Web 端连接 `/api/v1/events` WebSocket 并支持指数退避自动重连。
 */
export function subscribeVfsEvents(handler: (event: VfsEvent) => void): () => void {
  let disposed = false;

  if (isTauriRuntime()) {
    let unlistenFn: (() => void) | null = null;
    void listen<VfsEvent>('vfs-event', (ev) => {
      if (!disposed && ev.payload) {
        handler(ev.payload);
      }
    }).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlistenFn = fn;
      }
    });
    return () => {
      disposed = true;
      if (unlistenFn) unlistenFn();
    };
  }

  let ws: WebSocket | null = null;
  let retryTimer: number | null = null;
  let backoffMs = 1000;

  const connect = () => {
    if (disposed || typeof window === 'undefined') return;
    const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const url = `${proto}//${window.location.host}/api/v1/events`;
    try {
      ws = new WebSocket(url);
      ws.onopen = () => {
        backoffMs = 1000;
      };
      ws.onmessage = (msg) => {
        if (disposed) return;
        try {
          const parsed = JSON.parse(String(msg.data)) as VfsEvent;
          handler(parsed);
        } catch {
          // 忽略非法载荷
        }
      };
      ws.onclose = () => {
        if (disposed) return;
        retryTimer = window.setTimeout(connect, backoffMs);
        backoffMs = Math.min(backoffMs * 2, 5000);
      };
      ws.onerror = () => {
        ws?.close();
      };
    } catch {
      retryTimer = window.setTimeout(connect, backoffMs);
      backoffMs = Math.min(backoffMs * 2, 5000);
    }
  };

  connect();
  return () => {
    disposed = true;
    if (retryTimer !== null) window.clearTimeout(retryTimer);
    ws?.close();
  };
}
