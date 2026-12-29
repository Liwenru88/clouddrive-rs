import { useState } from 'react';
import { Check, Plus, X } from 'lucide-react';

interface TagChipsSelectorProps {
  label?: string;
  description?: string;
  selected: string[];
  suggestions: string[];
  prefixDot?: boolean;
  onChange: (next: string[]) => void;
}

export function TagChipsSelector({
  label,
  description,
  selected,
  suggestions,
  prefixDot = true,
  onChange,
}: TagChipsSelectorProps) {
  const [adding, setAdding] = useState(false);
  const [draft, setDraft] = useState('');

  const normalizedSelected = selected.map((s) => s.trim().toLowerCase().replace(/^\./, '')).filter(Boolean);
  const selectedSet = new Set(normalizedSelected);
  const customOnly = normalizedSelected.filter((s) => !suggestions.includes(s));

  const toggle = (item: string) => {
    if (selectedSet.has(item)) {
      onChange(normalizedSelected.filter((x) => x !== item));
    } else {
      onChange([...normalizedSelected, item]);
    }
  };

  const commitDraft = () => {
    const tokens = draft
      .split(/[,，\s]+/)
      .map((s) => s.trim().toLowerCase().replace(/^\./, ''))
      .filter(Boolean);
    if (tokens.length > 0) {
      const merged = Array.from(new Set([...normalizedSelected, ...tokens]));
      onChange(merged);
    }
    setDraft('');
    setAdding(false);
  };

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
        {suggestions.map((item) => {
          const active = selectedSet.has(item);
          return (
            <button
              key={item}
              type="button"
              onClick={() => toggle(item)}
              className={`inline-flex items-center gap-1 rounded-full border px-2.5 py-1 text-xs font-medium transition-all ${
                active
                  ? 'border-sky-400/60 bg-sky-500/18 text-sky-400'
                  : 'border-border-main bg-subtle text-ink-muted hover:border-border-strong hover:text-ink-primary'
              }`}
            >
              {active && <Check className="h-3 w-3" />}
              <span>
                {prefixDot ? '.' : ''}
                {item}
              </span>
            </button>
          );
        })}

        {customOnly.map((item) => (
          <span
            key={item}
            className="inline-flex items-center gap-1 rounded-full border border-sky-400/60 bg-sky-500/18 px-2.5 py-1 text-xs font-medium text-sky-400"
          >
            <span>
              {prefixDot ? '.' : ''}
              {item}
            </span>
            <button
              type="button"
              onClick={() => toggle(item)}
              className="rounded-full p-0.5 hover:bg-sky-500/30"
              aria-label={`移除 ${item}`}
            >
              <X className="h-2.5 w-2.5" />
            </button>
          </span>
        ))}

        {adding ? (
          <span className="inline-flex items-center gap-1 rounded-full border border-sky-400/60 bg-subtle px-2 py-0.5">
            <input
              autoFocus
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  commitDraft();
                } else if (e.key === 'Escape') {
                  setDraft('');
                  setAdding(false);
                }
              }}
              onBlur={commitDraft}
              placeholder="如 rmvb"
              className="w-20 bg-transparent text-xs text-ink-primary outline-none"
            />
          </span>
        ) : (
          <button
            type="button"
            onClick={() => setAdding(true)}
            className="inline-flex items-center gap-1 rounded-full border border-dashed border-border-strong bg-subtle/60 px-2.5 py-1 text-xs text-ink-muted hover:text-ink-primary"
          >
            <Plus className="h-3 w-3" />
            自定义
          </button>
        )}
      </div>
    </div>
  );
}
