interface ToggleSwitchProps {
  checked: boolean;
  onChange: (checked: boolean) => void;
  disabled?: boolean;
  size?: 'sm' | 'md';
  label?: string;
  description?: string;
}

export function ToggleSwitch({
  checked,
  onChange,
  disabled = false,
  size = 'md',
  label,
  description,
}: ToggleSwitchProps) {
  const trackClass = size === 'sm' ? 'h-5 w-9' : 'h-6 w-11';
  const thumbClass = size === 'sm' ? 'h-3.5 w-3.5' : 'h-4.5 w-4.5';
  const translateClass = checked
    ? size === 'sm'
      ? 'translate-x-4.5'
      : 'translate-x-5.5'
    : 'translate-x-0.5';

  const switchBtn = (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={`relative inline-flex shrink-0 cursor-pointer items-center rounded-full transition-colors duration-150 focus:outline-none disabled:cursor-not-allowed disabled:opacity-40 ${trackClass} ${
        checked ? 'bg-sky-500' : 'bg-slate-600/70'
      }`}
    >
      <span
        className={`inline-block transform rounded-full bg-white shadow-sm transition-transform duration-150 ${thumbClass} ${translateClass}`}
      />
    </button>
  );

  if (!label && !description) return switchBtn;

  return (
    <div className="flex items-start justify-between gap-4">
      <div className="min-w-0">
        {label && <div className="text-xs font-medium text-ink-primary">{label}</div>}
        {description && (
          <div className="mt-0.5 text-[11px] leading-relaxed text-ink-muted">{description}</div>
        )}
      </div>
      {switchBtn}
    </div>
  );
}
