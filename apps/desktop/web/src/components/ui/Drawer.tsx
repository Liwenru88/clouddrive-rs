import { useEffect } from 'react';
import { X } from 'lucide-react';

interface DrawerProps {
  open: boolean;
  title: string;
  subtitle?: string;
  icon?: React.ReactNode;
  widthClass?: string;
  onClose: () => void;
  footer?: React.ReactNode;
  children: React.ReactNode;
}

export function Drawer({
  open,
  title,
  subtitle,
  icon,
  widthClass = 'max-w-xl',
  onClose,
  footer,
  children,
}: DrawerProps) {
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onClose]);

  if (!open) return null;

  return (
    <div
      className="fixed inset-0 z-50 flex justify-end bg-black/55 backdrop-blur-[2px]"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        className={`flex h-full w-full flex-col border-l border-border-strong bg-surface shadow-2xl ${widthClass}`}
      >
        <div className="flex items-start justify-between gap-3 border-b border-border-main px-6 py-4">
          <div className="flex items-start gap-2.5">
            {icon && <div className="mt-0.5 shrink-0">{icon}</div>}
            <div>
              <h3 className="text-base font-semibold text-ink-primary">{title}</h3>
              {subtitle && <p className="mt-0.5 text-xs text-ink-muted">{subtitle}</p>}
            </div>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg p-1.5 text-ink-muted hover:bg-elevated hover:text-ink-primary"
            aria-label="关闭抽屉"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="flex-1 overflow-y-auto px-6 py-5">{children}</div>

        {footer && (
          <div className="flex items-center justify-end gap-2.5 border-t border-border-main bg-subtle/70 px-6 py-3.5">
            {footer}
          </div>
        )}
      </div>
    </div>
  );
}
