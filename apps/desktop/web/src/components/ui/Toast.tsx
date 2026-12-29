import { createContext, useCallback, useContext, useState } from 'react';
import { AlertCircle, AlertTriangle, CheckCircle2, Info, X } from 'lucide-react';

export type ToastKind = 'success' | 'info' | 'warning' | 'error';

export interface ToastInput {
  kind?: ToastKind;
  title: string;
  description?: string;
  actionLabel?: string;
  onAction?: () => void;
  durationMs?: number;
}

interface ToastItem extends ToastInput {
  id: string;
  kind: ToastKind;
}

interface ToastContextValue {
  pushToast: (input: ToastInput) => void;
}

const ToastContext = createContext<ToastContextValue>({
  pushToast: () => {},
});

export function ToastProvider({ children }: { children: React.ReactNode }) {
  const [items, setItems] = useState<ToastItem[]>([]);

  const dismiss = useCallback((id: string) => {
    setItems((prev) => prev.filter((item) => item.id !== id));
  }, []);

  const pushToast = useCallback(
    (input: ToastInput) => {
      const id = `${Date.now()}-${Math.random().toString(36).slice(2, 7)}`;
      const item: ToastItem = {
        ...input,
        id,
        kind: input.kind ?? 'info',
      };
      setItems((prev) => [...prev.slice(-3), item]);
      const ttl = input.durationMs ?? (item.kind === 'error' ? 6000 : 3800);
      window.setTimeout(() => dismiss(id), ttl);
    },
    [dismiss],
  );

  return (
    <ToastContext.Provider value={{ pushToast }}>
      {children}
      <div className="pointer-events-none fixed top-4 right-5 z-[60] flex w-88 max-w-[calc(100vw-2rem)] flex-col gap-2">
        {items.map((item) => {
          const styleMap: Record<ToastKind, { border: string; icon: React.ReactNode }> = {
            success: {
              border: 'border-emerald-500/40',
              icon: <CheckCircle2 className="h-4 w-4 shrink-0 text-emerald-400" />,
            },
            info: {
              border: 'border-sky-500/40',
              icon: <Info className="h-4 w-4 shrink-0 text-sky-400" />,
            },
            warning: {
              border: 'border-amber-500/40',
              icon: <AlertTriangle className="h-4 w-4 shrink-0 text-amber-400" />,
            },
            error: {
              border: 'border-rose-500/45',
              icon: <AlertCircle className="h-4 w-4 shrink-0 text-rose-400" />,
            },
          };
          const meta = styleMap[item.kind];
          return (
            <div
              key={item.id}
              className={`pointer-events-auto flex items-start gap-2.5 rounded-xl border bg-surface/95 px-3.5 py-3 shadow-xl backdrop-blur-md ${meta.border}`}
            >
              <div className="mt-0.5">{meta.icon}</div>
              <div className="min-w-0 flex-1">
                <div className="text-xs font-medium text-ink-primary">{item.title}</div>
                {item.description && (
                  <div className="mt-0.5 text-[11px] leading-relaxed text-ink-muted">
                    {item.description}
                  </div>
                )}
                {item.actionLabel && item.onAction && (
                  <button
                    type="button"
                    onClick={() => {
                      item.onAction?.();
                      dismiss(item.id);
                    }}
                    className="mt-1.5 text-[11px] font-medium text-sky-400 hover:text-sky-300 hover:underline"
                  >
                    {item.actionLabel}
                  </button>
                )}
              </div>
              <button
                type="button"
                onClick={() => dismiss(item.id)}
                className="rounded p-0.5 text-ink-muted hover:bg-elevated hover:text-ink-primary"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            </div>
          );
        })}
      </div>
    </ToastContext.Provider>
  );
}

export function useToast() {
  return useContext(ToastContext);
}
