export interface SegmentOption<T extends string> {
  value: T;
  label: string;
  badge?: string;
  disabled?: boolean;
  icon?: React.ReactNode;
}

interface SegmentedControlProps<T extends string> {
  value: T;
  options: SegmentOption<T>[];
  onChange: (next: T) => void;
  size?: 'xs' | 'sm';
  fullWidth?: boolean;
}

export function SegmentedControl<T extends string>({
  value,
  options,
  onChange,
  size = 'sm',
  fullWidth = false,
}: SegmentedControlProps<T>) {
  const pad = size === 'xs' ? 'px-2.5 py-1 text-[11px]' : 'px-3 py-1.5 text-xs';

  return (
    <div
      className={`inline-flex items-center gap-0.5 rounded-lg border border-border-main bg-subtle p-0.5 ${
        fullWidth ? 'w-full' : ''
      }`}
    >
      {options.map((opt) => {
        const active = opt.value === value;
        return (
          <button
            key={opt.value}
            type="button"
            disabled={opt.disabled}
            onClick={() => onChange(opt.value)}
            className={`inline-flex items-center justify-center gap-1.5 rounded-md font-medium transition-all ${pad} ${
              fullWidth ? 'flex-1' : ''
            } ${
              active
                ? 'bg-sky-500/20 text-sky-400 shadow-xs ring-1 ring-sky-400/40'
                : 'text-ink-muted hover:text-ink-primary'
            } disabled:cursor-not-allowed disabled:opacity-40`}
          >
            {opt.icon}
            <span>{opt.label}</span>
            {opt.badge && (
              <span
                className={`rounded px-1 py-0.2 text-[10px] ${
                  active ? 'bg-sky-400/20 text-sky-300' : 'bg-elevated text-ink-muted'
                }`}
              >
                {opt.badge}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}
