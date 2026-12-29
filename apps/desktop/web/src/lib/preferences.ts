import type { ThemeMode, UiPreferences } from './types';

const STORAGE_KEY = 'clouddrive_rs_ui_preferences_v1';

const DEFAULT_PREFERENCES: UiPreferences = {
  theme: 'dark',
  defaultDownloadDir: '',
  askDownloadDirEachTime: false,
};

export function loadPreferences(): UiPreferences {
  if (typeof window === 'undefined') return DEFAULT_PREFERENCES;
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return DEFAULT_PREFERENCES;
    const parsed = JSON.parse(raw) as Partial<UiPreferences>;
    return {
      theme:
        parsed.theme === 'light' || parsed.theme === 'dark' || parsed.theme === 'system'
          ? parsed.theme
          : 'dark',
      defaultDownloadDir:
        typeof parsed.defaultDownloadDir === 'string' ? parsed.defaultDownloadDir : '',
      askDownloadDirEachTime: Boolean(parsed.askDownloadDirEachTime),
    };
  } catch {
    return DEFAULT_PREFERENCES;
  }
}

export function savePreferences(next: UiPreferences): void {
  if (typeof window === 'undefined') return;
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    // 忽略隐私模式存储限制
  }
}

/** 将主题偏好应用至根节点 `data-theme`，并返回系统偏好变化清理函数 */
export function applyTheme(theme: ThemeMode): () => void {
  if (typeof window === 'undefined') return () => {};
  const root = document.documentElement;
  const media = window.matchMedia('(prefers-color-scheme: dark)');

  const resolveAndSet = () => {
    const effective = theme === 'system' ? (media.matches ? 'dark' : 'light') : theme;
    root.setAttribute('data-theme', effective);
  };

  resolveAndSet();
  if (theme !== 'system') return () => {};

  const listener = () => resolveAndSet();
  media.addEventListener('change', listener);
  return () => media.removeEventListener('change', listener);
}
