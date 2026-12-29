import { useState } from 'react';
import type { PresetOption } from '../../lib/presets';

interface PresetPillGroupProps {
  label?: string;
  description?: string;
  value: number;
  options: PresetOption<number>[];
  onChange: (value: number) => void;
  /** 是否允许展开自定义输入框 */
  allowCustom?: boolean;
  /** 自定义输入的显示单位与换算倍率（例如单位 "MiB" 对应 unitFactor = 1024 * 1024） */
  customUnit?: string;
  unitFactor?: number;
  min?: number;
  max?: number;
  step?: number;
}

export function PresetPillGroup({
  label,
  description,
  value,
  options,
  onChange,
  allowCustom = true,
  customUnit = '',
  unitFactor = 1,
  min = 0,
  max,
  step = 1,
}: PresetPillGroupProps) {
  const isPresetMatch = options.some((o) => o.value === value);
  const [customExpanded, setCustomExpanded] = useState(!isPresetMatch);

  const showCustom = allowCustom && (customExpanded || !isPresetMatch);
  const displayValue =
    unitFactor > 1 ? Math.round((value / unitFactor) * 100) / 100 : value;

  return (
    <div className="space-y-2">
      {(label || description) && (
        <div>
          {label && <div className="text-xs font-medium text-ink-primary">{label}</div>}
          {description && (
            <div className="mt-0.5 text-[11px] leading-relaxed text-ink-muted">{description}</div>
          )}
        </div>
      )}

      <div className="flex flex-wrap items-center gap-1.5">
        {options.map((opt) => {
          const active = opt.value === value && !customExpanded;
          return (
            <button
              key={opt.value}
              type="button"
              onClick={() => {
                setCustomExpanded(false);
                onChange(opt.value);
              }}
              className={`inline-flex items-center gap-1 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-all ${
                active
                  ? 'border-sky-400/70 bg-sky-500/18 text-sky-400 shadow-xs'
                  : 'border-border-main bg-subtle text-ink-secondary hover:border-border-strong hover:text-ink-primary'
              }`}
            >
              <span>{opt.label}</span>
              {opt.recommended && (
                <span
                  className={`rounded px-1 text-[10px] ${
                    active ? 'bg-sky-400/25 text-sky-300' : 'bg-elevated text-ink-muted'
                  }`}
                >
                  推荐
                </span>
              )}
            </button>
          );
        })}

        {allowCustom && (
          <button
            type="button"
            onClick={() => setCustomExpanded((prev) => !prev)}
            className={`rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-all ${
              showCustom
                ? 'border-sky-400/70 bg-sky-500/18 text-sky-400'
                : 'border-dashed border-border-strong bg-subtle/60 text-ink-muted hover:text-ink-primary'
            }`}
          >
            自定义
          </button>
        )}
      </div>

      {showCustom && (
        <div className="flex items-center gap-2 pt-0.5">
          <input
            type="number"
            min={min}
            max={max}
            step={step}
            value={displayValue}
            onChange={(e) => {
              const raw = Number(e.target.value);
              if (Number.isFinite(raw)) {
                const clamped = Math.max(min, max != null ? Math.min(max, raw) : raw);
                onChange(Math.round(clamped * unitFactor));
              }
            }}
            className="w-36 rounded-lg border border-border-strong bg-subtle px-2.5 py-1.5 text-xs tabular-nums text-ink-primary outline-none focus:border-sky-400"
          />
          {customUnit && <span className="text-xs text-ink-muted">{customUnit}</span>}
        </div>
      )}
    </div>
  );
}
