import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import {
  ArrowRightLeft,
  ArrowUpDown,
  ChevronDown,
  ChevronRight,
  ClipboardPaste,
  Copy,
  Download,
  ExternalLink,
  FileArchive,
  FileAudio,
  FileCode2,
  File as FileIcon,
  FileImage,
  FileText,
  FileVideo,
  Flame,
  Folder,
  FolderPlus,
  FolderUp,
  HardDrive,
  MoreHorizontal,
  PanelLeftClose,
  PanelLeftOpen,
  Pencil,
  Plus,
  RefreshCw,
  Search,
  SlidersHorizontal,
  Trash2,
  Upload,
  X,
} from 'lucide-react';
import { apiClient, buildStreamUrl, formatBytes, isTauriRuntime } from '../lib/api';
import { subscribeVfsEvents } from '../lib/events';
import type {
  EffectiveFolderCacheRule,
  FolderTtlRule,
  MountConfig,
  OsMountSession,
  UiPreferences,
  VfsNode,
} from '../lib/types';
import { CopyBetweenModal } from '../components/business/CopyBetweenModal';
import { FolderPolicyDrawer } from '../components/business/FolderPolicyDrawer';
import { PrefetchModal } from '../components/business/PrefetchModal';
import { ConfirmDialog, PromptDialog } from '../components/ui/Modal';
import { useToast } from '../components/ui/Toast';

interface BrowserPageProps {
  mounts: MountConfig[];
  preferences: UiPreferences;
  initialTarget?: { mountId: string; path: string } | null;
  onClearInitialTarget?: () => void;
  onSwitchToTransfers: () => void;
  onSwitchToMounts: () => void;
  onSwitchToWarmup?: () => void;
}

type SortKey = 'name' | 'size' | 'time';
type ResizeColumnKey = 'name' | 'size' | 'time';

interface FileTableColWidths {
  /** null 表示自适应占满剩余宽度；手动拉宽超出容器时为显式像素值 */
  name: number | null;
  size: number;
  time: number;
  actions: number;
}

const COL_WIDTHS_STORAGE_KEY = 'clouddrive.browser.colWidths.v1';
const CHECKBOX_COL_WIDTH = 40;
const DEFAULT_COL_WIDTHS: FileTableColWidths = {
  name: null,
  size: 92,
  time: 158,
  actions: 216,
};

function clampWidth(val: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, Math.round(val)));
}

function loadSavedColWidths(): FileTableColWidths {
  try {
    const raw = window.localStorage.getItem(COL_WIDTHS_STORAGE_KEY);
    if (!raw) return DEFAULT_COL_WIDTHS;
    const parsed = JSON.parse(raw) as Partial<FileTableColWidths>;
    return {
      name:
        typeof parsed.name === 'number' && Number.isFinite(parsed.name)
          ? clampWidth(parsed.name, 140, 960)
          : null,
      size:
        typeof parsed.size === 'number' && Number.isFinite(parsed.size)
          ? clampWidth(parsed.size, 68, 280)
          : DEFAULT_COL_WIDTHS.size,
      time:
        typeof parsed.time === 'number' && Number.isFinite(parsed.time)
          ? clampWidth(parsed.time, 116, 280)
          : DEFAULT_COL_WIDTHS.time,
      actions:
        typeof parsed.actions === 'number' && Number.isFinite(parsed.actions)
          ? clampWidth(parsed.actions, 160, 340)
          : DEFAULT_COL_WIDTHS.actions,
    };
  } catch {
    return DEFAULT_COL_WIDTHS;
  }
}

function renderNodeIcon(node: VfsNode) {
  if (node.kind === 'directory') {
    return <Folder className="h-4 w-4 shrink-0 text-amber-400" />;
  }
  const ext = node.name.includes('.') ? (node.name.split('.').pop()?.toLowerCase() ?? '') : '';
  if (['mp4', 'mkv', 'mov', 'avi', 'ts', 'm2ts', 'webm', 'flv', 'rmvb'].includes(ext)) {
    return <FileVideo className="h-4 w-4 shrink-0 text-sky-400" />;
  }
  if (['mp3', 'flac', 'wav', 'aac', 'm4a', 'ogg'].includes(ext)) {
    return <FileAudio className="h-4 w-4 shrink-0 text-violet-400" />;
  }
  if (['jpg', 'jpeg', 'png', 'webp', 'gif', 'heic', 'svg', 'bmp'].includes(ext)) {
    return <FileImage className="h-4 w-4 shrink-0 text-emerald-400" />;
  }
  if (['zip', 'rar', '7z', 'tar', 'gz', 'bz2', 'xz', 'dmg', 'iso'].includes(ext)) {
    return <FileArchive className="h-4 w-4 shrink-0 text-fuchsia-400" />;
  }
  if (['rs', 'ts', 'tsx', 'js', 'py', 'json', 'toml', 'yaml', 'yml', 'sh', 'sql'].includes(ext)) {
    return <FileCode2 className="h-4 w-4 shrink-0 text-cyan-400" />;
  }
  if (['md', 'txt', 'pdf', 'doc', 'docx', 'xls', 'xlsx', 'ppt', 'pptx'].includes(ext)) {
    return <FileText className="h-4 w-4 shrink-0 text-slate-300" />;
  }
  return <FileIcon className="h-4 w-4 shrink-0 text-ink-muted" />;
}

export function BrowserPage({
  mounts,
  preferences,
  initialTarget,
  onClearInitialTarget,
  onSwitchToTransfers,
  onSwitchToMounts,
  onSwitchToWarmup,
}: BrowserPageProps) {
  const { pushToast } = useToast();
  const enabledMounts = useMemo(() => mounts.filter((m) => m.enabled), [mounts]);

  const [selectedMountId, setSelectedMountId] = useState<string>('');
  const [httpEndpoint, setHttpEndpoint] = useState('http://127.0.0.1:19798');
  const [osMounts, setOsMounts] = useState<OsMountSession[]>([]);
  const [currentPath, setCurrentPath] = useState('/');
  const [nodes, setNodes] = useState<VfsNode[]>([]);
  const [rootDirs, setRootDirs] = useState<Record<string, VfsNode[]>>({});
  const [treeOpen, setTreeOpen] = useState(true);

  const [loading, setLoading] = useState(false);
  const [dragHover, setDragHover] = useState(false);
  const [searchQuery, setSearchQuery] = useState('');
  const [sortBy, setSortBy] = useState<SortKey>('name');
  const [sortAsc, setSortAsc] = useState(true);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [colWidths, setColWidths] = useState<FileTableColWidths>(() => loadSavedColWidths());
  const [resizingCol, setResizingCol] = useState<ResizeColumnKey | null>(null);

  // 顶部上传下拉菜单 & 文件上下文菜单
  const [uploadMenuOpen, setUploadMenuOpen] = useState(false);
  const [contextMenu, setContextMenu] = useState<{
    node: VfsNode;
    x: number;
    y: number;
  } | null>(null);

  // 当前目录生效规则摘要
  const [effectiveCacheRule, setEffectiveCacheRule] = useState<EffectiveFolderCacheRule | null>(
    null,
  );
  const [effectiveTtlRule, setEffectiveTtlRule] = useState<FolderTtlRule | null>(null);

  // 弹窗与抽屉状态
  const [policyDrawerOpen, setPolicyDrawerOpen] = useState(false);
  const [mkdirModalOpen, setMkdirModalOpen] = useState(false);
  const [renameTarget, setRenameTarget] = useState<VfsNode | null>(null);
  const [deleteTargets, setDeleteTargets] = useState<VfsNode[] | null>(null);
  const [prefetchTarget, setPrefetchTarget] = useState<VfsNode | null>(null);
  const [copyTarget, setCopyTarget] = useState<VfsNode | null>(null);
  const [webDownloadTarget, setWebDownloadTarget] = useState<VfsNode | null>(null);
  const [modalBusy, setModalBusy] = useState(false);

  const webFileInputRef = useRef<HTMLInputElement | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const tableWrapperRef = useRef<HTMLDivElement | null>(null);
  const nameThRef = useRef<HTMLTableCellElement | null>(null);
  const resizeCleanupRef = useRef<(() => void) | null>(null);
  const activeMountRef = useRef(selectedMountId);
  const activePathRef = useRef(currentPath);
  activeMountRef.current = selectedMountId;
  activePathRef.current = currentPath;

  useEffect(() => {
    try {
      window.localStorage.setItem(COL_WIDTHS_STORAGE_KEY, JSON.stringify(colWidths));
    } catch {
      // 忽略存储配额错误
    }
  }, [colWidths]);

  useEffect(() => {
    return () => {
      resizeCleanupRef.current?.();
    };
  }, []);

  const handleResetColumnWidths = useCallback(() => {
    setColWidths(DEFAULT_COL_WIDTHS);
    pushToast({ kind: 'info', title: '已恢复列表默认自适应列宽' });
  }, [pushToast]);

  const handleStartColumnResize = useCallback(
    (col: ResizeColumnKey, e: React.MouseEvent<HTMLDivElement>) => {
      e.preventDefault();
      e.stopPropagation();

      resizeCleanupRef.current?.();

      const startX = e.clientX;
      const startWidths = { ...colWidths };
      const measuredName = Math.round(nameThRef.current?.getBoundingClientRect().width ?? 260);
      const wrapperWidth = Math.max(
        660,
        Math.round(tableWrapperRef.current?.clientWidth ?? 660),
      );
      const autoNameWidth = Math.max(
        140,
        wrapperWidth -
          CHECKBOX_COL_WIDTH -
          startWidths.size -
          startWidths.time -
          startWidths.actions,
      );

      setResizingCol(col);
      const prevCursor = document.body.style.cursor;
      const prevUserSelect = document.body.style.userSelect;
      document.body.style.cursor = 'col-resize';
      document.body.style.userSelect = 'none';

      const onMouseMove = (moveEv: MouseEvent) => {
        const dx = moveEv.clientX - startX;
        if (col === 'name') {
          // 拖动「名称 | 大小」分割线：在超宽态先平滑缩回自适应宽度，再 1:1 转移宽度至大小列
          if (startWidths.name != null) {
            const candidateName = clampWidth(startWidths.name + dx, 140, 960);
            if (candidateName > autoNameWidth) {
              setColWidths((prev) => ({ ...prev, name: candidateName }));
            } else {
              const overflowLeft = autoNameWidth - candidateName;
              const maxGrowSize = Math.min(280 - startWidths.size, Math.max(0, autoNameWidth - 140));
              setColWidths((prev) => ({
                ...prev,
                name: null,
                size: clampWidth(startWidths.size + Math.min(overflowLeft, maxGrowSize), 68, 280),
              }));
            }
          } else if (dx < 0) {
            const maxGrowSize = Math.min(280 - startWidths.size, Math.max(0, measuredName - 140));
            const applied = Math.min(-dx, maxGrowSize);
            setColWidths((prev) => ({
              ...prev,
              name: null,
              size: clampWidth(startWidths.size + applied, 68, 280),
            }));
          } else {
            const shrinkableSize = Math.max(0, startWidths.size - 68);
            if (dx <= shrinkableSize) {
              setColWidths((prev) => ({
                ...prev,
                name: null,
                size: clampWidth(startWidths.size - dx, 68, 280),
              }));
            } else {
              const extraDx = dx - shrinkableSize;
              setColWidths((prev) => ({
                ...prev,
                size: 68,
                name: clampWidth(measuredName + shrinkableSize + extraDx, 140, 960),
              }));
            }
          }
        } else if (col === 'size') {
          // 拖动「大小 | 修改时间」分割线：在大小与修改时间之间 1:1 转移像素
          const minDx = 68 - startWidths.size;
          const maxDx = Math.min(280 - startWidths.size, startWidths.time - 116);
          const applied = Math.max(minDx, Math.min(maxDx, dx));
          setColWidths((prev) => ({
            ...prev,
            size: clampWidth(startWidths.size + applied, 68, 280),
            time: clampWidth(startWidths.time - applied, 116, 280),
          }));
        } else {
          // 拖动「修改时间 | 快捷操作」分割线：在修改时间与快捷操作之间 1:1 转移像素
          const minDx = 116 - startWidths.time;
          const maxDx = Math.min(280 - startWidths.time, startWidths.actions - 160);
          const applied = Math.max(minDx, Math.min(maxDx, dx));
          setColWidths((prev) => ({
            ...prev,
            time: clampWidth(startWidths.time + applied, 116, 280),
            actions: clampWidth(startWidths.actions - applied, 160, 340),
          }));
        }
      };

      const cleanup = () => {
        window.removeEventListener('mousemove', onMouseMove);
        window.removeEventListener('mouseup', cleanup);
        document.body.style.cursor = prevCursor;
        document.body.style.userSelect = prevUserSelect;
        setResizingCol(null);
        resizeCleanupRef.current = null;
      };

      resizeCleanupRef.current = cleanup;
      window.addEventListener('mousemove', onMouseMove);
      window.addEventListener('mouseup', cleanup);
    },
    [colWidths],
  );

  const refreshDirPolicies = useCallback(async (mountId: string, path: string) => {
    if (!mountId) return;
    try {
      const [eff, ttlList] = await Promise.all([
        apiClient.getEffectiveFolderCacheRule(mountId, path),
        apiClient.listFolderTtlRules(mountId),
      ]);
      setEffectiveCacheRule(eff);
      // 沿最长前缀匹配生效 TTL 规则
      const matchedTtl =
        ttlList
          .filter((r) => path === r.folder_path || path.startsWith(r.folder_path === '/' ? '/' : `${r.folder_path}/`))
          .sort((a, b) => b.folder_path.length - a.folder_path.length)[0] ?? null;
      setEffectiveTtlRule(matchedTtl);
    } catch {
      setEffectiveCacheRule(null);
      setEffectiveTtlRule(null);
    }
  }, []);

  const loadDir = useCallback(
    async (mountId: string, path: string, refresh = false) => {
      if (!mountId) return;
      setLoading(true);
      setSelectedIds(new Set());
      setContextMenu(null);
      try {
        const list = await apiClient.listDir(mountId, path, refresh);
        setNodes(list);
        setCurrentPath(path);
        if (path === '/') {
          setRootDirs((prev) => ({
            ...prev,
            [mountId]: list
              .filter((n) => n.kind === 'directory')
              .sort((a, b) => a.name.localeCompare(b.name, 'zh-CN')),
          }));
        }
        void refreshDirPolicies(mountId, path);
      } catch (err) {
        pushToast({
          kind: 'error',
          title: '加载目录失败',
          description: err instanceof Error ? err.message : String(err),
        });
      } finally {
        setLoading(false);
      }
    },
    [pushToast, refreshDirPolicies],
  );

  // 初始化状态与网关地址
  useEffect(() => {
    void Promise.all([apiClient.getStatus(), apiClient.listOsMounts()])
      .then(([status, osList]) => {
        setHttpEndpoint(status.http_endpoint);
        setOsMounts(osList);
      })
      .catch(() => {});
  }, []);

  // 处理外部跳转目标或默认选中首个启用云盘
  useEffect(() => {
    if (initialTarget) {
      setSelectedMountId(initialTarget.mountId);
      void loadDir(initialTarget.mountId, initialTarget.path || '/');
      onClearInitialTarget?.();
      return;
    }
    if (!selectedMountId && enabledMounts.length > 0) {
      const firstId = enabledMounts[0].id;
      setSelectedMountId(firstId);
      void loadDir(firstId, '/');
    }
  }, [initialTarget, enabledMounts, selectedMountId, loadDir, onClearInitialTarget]);

  const enqueuePaths = useCallback(
    async (paths: string[], sourceLabel: string) => {
      const mountId = activeMountRef.current;
      const targetPath = activePathRef.current || '/';
      if (!mountId || paths.length === 0) return;
      try {
        const summary = await apiClient.uploadLocalPaths(mountId, targetPath, paths);
        pushToast({
          kind: 'success',
          title: `${sourceLabel}已加入零落盘流式上传`,
          description: `${summary.accepted_files} 个文件 / ${summary.created_dirs} 个目录 → ${targetPath}`,
          actionLabel: '查看实时进度',
          onAction: onSwitchToTransfers,
        });
        if (summary.created_dirs > 0) {
          void loadDir(mountId, targetPath, true);
        }
      } catch (err) {
        pushToast({
          kind: 'error',
          title: '加入上传队列失败',
          description: err instanceof Error ? err.message : String(err),
        });
      }
    },
    [loadDir, onSwitchToTransfers, pushToast],
  );

  // Tauri v2 原生拖放
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let unlisten: (() => void) | null = null;
    let disposed = false;

    void getCurrentWebview()
      .onDragDropEvent((event) => {
        if (disposed) return;
        const payload = event.payload;
        if (payload.type === 'enter' || payload.type === 'over') {
          setDragHover(true);
        } else if (payload.type === 'leave') {
          setDragHover(false);
        } else if (payload.type === 'drop') {
          setDragHover(false);
          if (payload.paths.length > 0) {
            void enqueuePaths(payload.paths, '原生拖放');
          }
        }
      })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      });

    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [enqueuePaths]);

  const handlePasteFromClipboard = useCallback(async () => {
    if (!isTauriRuntime()) {
      pushToast({
        kind: 'info',
        title: 'Web 模式请直接拖入或点击上传文件',
        description: '读取本机剪贴板文件路径仅在桌面端支持',
      });
      return;
    }
    try {
      const paths = await apiClient.readClipboardFilePaths();
      if (paths.length === 0) {
        pushToast({
          kind: 'warning',
          title: '剪贴板中未检测到本机文件',
          description: '请先在访达选中文件或文件夹按 ⌘C 复制，再回来按 ⌘V',
        });
        return;
      }
      await enqueuePaths(paths, '剪贴板粘贴');
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '读取剪贴板失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  }, [enqueuePaths, pushToast]);

  // 监听快捷键：⌘V 粘贴上传、⌘F 聚焦搜索、点击空白关闭浮层菜单
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'f') {
        e.preventDefault();
        searchInputRef.current?.focus();
        return;
      }
      if (!(e.metaKey || e.ctrlKey) || e.key.toLowerCase() !== 'v') return;
      const el = document.activeElement;
      if (
        el &&
        (el.tagName === 'INPUT' ||
          el.tagName === 'TEXTAREA' ||
          el.tagName === 'SELECT' ||
          (el as HTMLElement).isContentEditable)
      ) {
        return;
      }
      if (!isTauriRuntime()) return;
      e.preventDefault();
      void handlePasteFromClipboard();
    };
    const onClickOutside = () => {
      setContextMenu(null);
      setUploadMenuOpen(false);
    };
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('click', onClickOutside);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('click', onClickOutside);
    };
  }, [handlePasteFromClipboard]);

  // 订阅后端事件自动刷新当前目录
  useEffect(() => {
    let timer: number | null = null;
    const unsub = subscribeVfsEvents((ev) => {
      const mountId = activeMountRef.current;
      if (!mountId) return;
      const shouldRefresh =
        (ev.type === 'file_mutated' && ev.mount_id === mountId) ||
        (ev.type === 'transfer_updated' &&
          ev.task.mount_id === mountId &&
          ev.task.status === 'completed');
      if (shouldRefresh) {
        if (timer !== null) window.clearTimeout(timer);
        timer = window.setTimeout(() => {
          void loadDir(activeMountRef.current, activePathRef.current, false);
        }, 350);
      }
    });
    return () => {
      if (timer !== null) window.clearTimeout(timer);
      unsub();
    };
  }, [loadDir]);

  const joinChildPath = (name: string) =>
    currentPath === '/' ? `/${name}` : `${currentPath.replace(/\/$/, '')}/${name}`;

  const handlePickUpload = async (foldersOnly: boolean) => {
    setUploadMenuOpen(false);
    if (!selectedMountId) return;
    if (isTauriRuntime()) {
      try {
        const picked = await apiClient.pickLocalPaths(foldersOnly);
        if (picked.length > 0) {
          await enqueuePaths(picked, foldersOnly ? '选择文件夹' : '选择文件');
        }
      } catch (err) {
        pushToast({
          kind: 'error',
          title: '打开系统选择器失败',
          description: err instanceof Error ? err.message : String(err),
        });
      }
    } else {
      webFileInputRef.current?.click();
    }
  };

  const handleWebFilesUpload = async (files: FileList | null) => {
    if (!files || files.length === 0 || !selectedMountId) return;
    let okCount = 0;
    try {
      for (const file of Array.from(files)) {
        await apiClient.uploadStreamFile(selectedMountId, currentPath, file);
        okCount += 1;
      }
      pushToast({
        kind: 'success',
        title: `已加入 ${okCount} 个浏览器流式上传任务`,
        description: `目标路径：${currentPath}`,
        actionLabel: '查看传输',
        onAction: onSwitchToTransfers,
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '浏览器上传失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const resolveDownloadDir = async (): Promise<string | null> => {
    if (!isTauriRuntime()) return null;
    if (!preferences.askDownloadDirEachTime && preferences.defaultDownloadDir.trim()) {
      return preferences.defaultDownloadDir.trim();
    }
    const picked = await apiClient.pickLocalPaths(true);
    if (picked.length === 0) return null;
    return picked[0];
  };

  const handleParallelDownload = async (targetNodes: VfsNode[]) => {
    const fileNodes = targetNodes.filter((n) => n.kind === 'file');
    if (fileNodes.length === 0 || !selectedMountId) return;

    if (!isTauriRuntime()) {
      setWebDownloadTarget(fileNodes[0]);
      return;
    }

    try {
      const destDir = await resolveDownloadDir();
      if (!destDir) return;
      const cleanDir = destDir.replace(/\/$/, '');
      for (const n of fileNodes) {
        await apiClient.downloadLocalFile(
          selectedMountId,
          joinChildPath(n.name),
          `${cleanDir}/${n.name}`,
        );
      }
      pushToast({
        kind: 'success',
        title: `已开始多线程并行下载 ${fileNodes.length} 个文件`,
        description: `保存至 ${cleanDir}`,
        actionLabel: '查看实时速率',
        onAction: onSwitchToTransfers,
      });
      setSelectedIds(new Set());
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '启动并行下载失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const handleCopyStream = async (node: VfsNode) => {
    const full = buildStreamUrl(httpEndpoint, selectedMountId, joinChildPath(node.name));
    await navigator.clipboard.writeText(full);
    pushToast({
      kind: 'success',
      title: '已复制流式播放直链',
      description: '可直接粘贴至 IINA / MPV / Infuse / VLC 播放',
    });
  };

  const handleCreateFolderSubmit = async (folderName: string) => {
    if (!selectedMountId) return;
    setModalBusy(true);
    try {
      await apiClient.createDir(selectedMountId, joinChildPath(folderName));
      setMkdirModalOpen(false);
      pushToast({ kind: 'success', title: `已创建目录「${folderName}」` });
      await loadDir(selectedMountId, currentPath, true);
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '创建目录失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setModalBusy(false);
    }
  };

  const handleRenameSubmit = async (newName: string) => {
    if (!selectedMountId || !renameTarget) return;
    if (newName === renameTarget.name) {
      setRenameTarget(null);
      return;
    }
    setModalBusy(true);
    try {
      await apiClient.renameNode(selectedMountId, joinChildPath(renameTarget.name), newName);
      setRenameTarget(null);
      pushToast({ kind: 'success', title: `已重命名为「${newName}」` });
      await loadDir(selectedMountId, currentPath, true);
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '重命名失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setModalBusy(false);
    }
  };

  const handleDeleteConfirmed = async () => {
    if (!selectedMountId || !deleteTargets || deleteTargets.length === 0) return;
    setModalBusy(true);
    try {
      for (const n of deleteTargets) {
        await apiClient.deleteNode(selectedMountId, joinChildPath(n.name));
      }
      pushToast({
        kind: 'success',
        title: `已删除 ${deleteTargets.length} 个项目`,
      });
      setDeleteTargets(null);
      setSelectedIds(new Set());
      await loadDir(selectedMountId, currentPath, true);
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '删除失败',
        description: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setModalBusy(false);
    }
  };

  // 查找当前云盘对应的活跃本地挂载路径，支持一键「访达打开」
  const matchedLocalSession = useMemo(() => {
    return (
      osMounts.find((s) => s.status === 'mounted' && s.source_mount_id === selectedMountId) ??
      osMounts.find((s) => s.status === 'mounted' && !s.source_mount_id) ??
      null
    );
  }, [osMounts, selectedMountId]);

  const handleOpenCurrentInFinder = async () => {
    if (!matchedLocalSession) return;
    const selectedMount = mounts.find((m) => m.id === selectedMountId);
    const base = matchedLocalSession.local_dir.replace(/\/$/, '');
    const mountSub =
      !matchedLocalSession.source_mount_id && selectedMount
        ? selectedMount.mount_path
        : '';
    const sub = currentPath === '/' ? '' : currentPath;
    await apiClient.openInFinder(`${base}${mountSub}${sub}`);
  };

  const handleQuickWarmupDir = async (dirPath: string) => {
    if (!selectedMountId) return;
    try {
      await apiClient.startWarmup({
        mount_id: selectedMountId,
        folder_path: dirPath,
        mode: 'media_hot',
        pin_meta_ttl_zero: true,
      });
      pushToast({
        kind: 'success',
        title: `已启动影视目录预热：${dirPath}`,
        description:
          '后台将自动预热目录树、海报/字幕与视频首尾至 L2-Hot 媒体热区（观影时自动让路）',
        actionLabel: onSwitchToWarmup ? '查看预热进度' : undefined,
        onAction: onSwitchToWarmup,
      });
    } catch (err) {
      pushToast({
        kind: 'error',
        title: '启动影视目录预热失败',
        description: err instanceof Error ? err.message : String(err),
      });
    }
  };

  // 搜索过滤与排序
  const displayedNodes = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    const filtered = q ? nodes.filter((n) => n.name.toLowerCase().includes(q)) : nodes;
    const dirFactor = sortAsc ? 1 : -1;
    return [...filtered].sort((a, b) => {
      if (a.kind !== b.kind) return a.kind === 'directory' ? -1 : 1;
      if (sortBy === 'size') return (a.size - b.size) * dirFactor;
      if (sortBy === 'time') {
        const ta = a.modified_at ? Date.parse(a.modified_at) : 0;
        const tb = b.modified_at ? Date.parse(b.modified_at) : 0;
        return (ta - tb) * dirFactor;
      }
      return a.name.localeCompare(b.name, 'zh-CN') * dirFactor;
    });
  }, [nodes, searchQuery, sortBy, sortAsc]);

  const selectedNodes = useMemo(
    () => displayedNodes.filter((n) => selectedIds.has(n.id)),
    [displayedNodes, selectedIds],
  );

  const selectedMount = mounts.find((m) => m.id === selectedMountId) ?? null;
  const segments = currentPath.split('/').filter(Boolean);
  const hasCustomPolicy = Boolean(effectiveCacheRule || effectiveTtlRule);

  const ruleSummaryText = useMemo(() => {
    const parts: string[] = [];
    if (effectiveCacheRule) {
      const r = effectiveCacheRule.rule;
      if (!r.enabled) {
        parts.push('磁盘缓存：已禁用');
      } else if (r.extension_filter_mode === 'include' && r.extensions.length > 0) {
        parts.push(`仅缓存 ${r.extensions.join('/')}`);
      } else if (r.extension_filter_mode === 'exclude' && r.extensions.length > 0) {
        parts.push(`排除缓存 ${r.extensions.join('/')}`);
      } else {
        parts.push('全文件启用磁盘缓存');
      }
    }
    if (effectiveTtlRule) {
      parts.push(
        effectiveTtlRule.dir_cache_ttl_secs === 0
          ? '元数据永不过期 (手动刷新)'
          : `元数据 TTL ${effectiveTtlRule.dir_cache_ttl_secs}s`,
      );
    }
    parts.push('支持直接拖入任意大小文件/文件夹 0 落盘流式上传');
    return parts.join(' · ');
  }, [effectiveCacheRule, effectiveTtlRule]);

  const toggleSort = (key: SortKey) => {
    if (sortBy === key) {
      setSortAsc((v) => !v);
    } else {
      setSortBy(key);
      setSortAsc(key === 'name');
    }
  };

  const toggleSelectAll = () => {
    if (selectedIds.size === displayedNodes.length && displayedNodes.length > 0) {
      setSelectedIds(new Set());
    } else {
      setSelectedIds(new Set(displayedNodes.map((n) => n.id)));
    }
  };

  return (
    <div
      className="relative flex h-[calc(100vh-5.5rem)] min-h-[540px] gap-4"
      onDragOver={(e) => {
        if (!isTauriRuntime()) {
          e.preventDefault();
          setDragHover(true);
        }
      }}
      onDragLeave={() => {
        if (!isTauriRuntime()) setDragHover(false);
      }}
      onDrop={(e) => {
        if (!isTauriRuntime()) {
          e.preventDefault();
          setDragHover(false);
          void handleWebFilesUpload(e.dataTransfer.files);
        }
      }}
    >
      <input
        ref={webFileInputRef}
        type="file"
        multiple
        className="hidden"
        onChange={(e) => {
          void handleWebFilesUpload(e.target.files);
          e.target.value = '';
        }}
      />

      {/* 全屏原生拖放遮罩 */}
      {dragHover && (
        <div className="pointer-events-none fixed inset-0 z-50 flex items-center justify-center bg-sky-950/75 backdrop-blur-xs">
          <div className="flex flex-col items-center gap-3 rounded-2xl border-2 border-dashed border-sky-400 bg-surface/95 px-12 py-10 text-center shadow-2xl">
            <Upload className="h-12 w-12 text-sky-400" />
            <div className="text-lg font-semibold text-ink-primary">
              松开即可零落盘流式上传到「{selectedMount?.name ?? '云盘'}:{currentPath}」
            </div>
            <div className="text-xs text-ink-secondary">
              {isTauriRuntime()
                ? 'Tauri 原生路径直读：支持任意大小文件与嵌套文件夹，0 临时写盘，64 KiB 实时进度'
                : '浏览器内存流式上传模式（大文件推荐使用桌面端拖放）'}
            </div>
          </div>
        </div>
      )}

      {/* ==================== 左侧存储源与目录树栏 ==================== */}
      {treeOpen && (
        <aside className="hidden w-52 shrink-0 flex-col overflow-hidden rounded-2xl border border-border-main bg-surface lg:flex">
          <div className="flex items-center justify-between border-b border-border-main px-3.5 py-3">
            <span className="text-xs font-semibold text-ink-primary">存储源与目录</span>
            <div className="flex items-center gap-1">
              <button
                type="button"
                onClick={onSwitchToMounts}
                title="管理存储源"
                className="rounded p-1 text-ink-muted hover:bg-elevated hover:text-ink-primary"
              >
                <Plus className="h-3.5 w-3.5" />
              </button>
              <button
                type="button"
                onClick={() => setTreeOpen(false)}
                title="收起目录树"
                className="rounded p-1 text-ink-muted hover:bg-elevated hover:text-ink-primary"
              >
                <PanelLeftClose className="h-3.5 w-3.5" />
              </button>
            </div>
          </div>

          <div className="flex-1 space-y-1 overflow-y-auto p-2">
            {enabledMounts.length === 0 ? (
              <div className="px-2 py-6 text-center text-xs text-ink-muted">
                暂无启用云盘
                <button
                  type="button"
                  onClick={onSwitchToMounts}
                  className="mt-2 block w-full rounded-lg bg-sky-500/15 py-1.5 text-sky-400 hover:bg-sky-500/25"
                >
                  去添加云盘
                </button>
              </div>
            ) : (
              enabledMounts.map((m) => {
                const isSelected = m.id === selectedMountId;
                const subs = rootDirs[m.id] ?? [];
                return (
                  <div key={m.id} className="space-y-0.5">
                    <button
                      type="button"
                      onClick={() => {
                        setSelectedMountId(m.id);
                        void loadDir(m.id, '/');
                      }}
                      className={`flex w-full items-center gap-2 rounded-lg px-2.5 py-2 text-left text-xs font-medium transition-colors ${
                        isSelected && currentPath === '/'
                          ? 'bg-sky-500/18 text-sky-400'
                          : isSelected
                            ? 'bg-elevated/70 text-ink-primary'
                            : 'text-ink-secondary hover:bg-elevated/60 hover:text-ink-primary'
                      }`}
                    >
                      <HardDrive className="h-3.5 w-3.5 shrink-0 text-sky-400" />
                      <span className="truncate">{m.name}</span>
                    </button>

                    {isSelected && subs.length > 0 && (
                      <div className="ml-3 space-y-0.5 border-l border-border-main pl-2">
                        {subs.slice(0, 18).map((dir) => {
                          const dirPath = `/${dir.name}`;
                          const activeDir =
                            currentPath === dirPath || currentPath.startsWith(`${dirPath}/`);
                          return (
                            <button
                              key={dir.id}
                              type="button"
                              onClick={() => void loadDir(m.id, dirPath)}
                              className={`flex w-full items-center gap-1.5 rounded-md px-2 py-1.5 text-left text-xs transition-colors ${
                                activeDir
                                  ? 'bg-sky-500/15 font-medium text-sky-400'
                                  : 'text-ink-muted hover:bg-elevated/60 hover:text-ink-primary'
                              }`}
                            >
                              <Folder className="h-3.5 w-3.5 shrink-0 text-amber-400/90" />
                              <span className="truncate">{dir.name}</span>
                            </button>
                          );
                        })}
                      </div>
                    )}
                  </div>
                );
              })
            )}
          </div>
        </aside>
      )}

      {/* ==================== 主文件工作区 ==================== */}
      <div className="flex min-w-0 flex-1 flex-col space-y-3">
        {/* 顶行 1：展开树按钮 + 面包屑 + 搜索框 */}
        <div className="flex flex-wrap items-center justify-between gap-2.5">
          <div className="flex min-w-0 flex-1 items-center gap-1.5 overflow-x-auto">
            {!treeOpen && (
              <button
                type="button"
                onClick={() => setTreeOpen(true)}
                title="展开目录树"
                className="hidden rounded-lg border border-border-main bg-surface p-1.5 text-ink-muted hover:text-ink-primary lg:inline-flex"
              >
                <PanelLeftOpen className="h-4 w-4" />
              </button>
            )}

            {/* 小屏下拉选盘 */}
            <select
              value={selectedMountId}
              onChange={(e) => {
                setSelectedMountId(e.target.value);
                void loadDir(e.target.value, '/');
              }}
              className="rounded-lg border border-border-strong bg-surface px-2.5 py-1.5 text-xs font-medium text-ink-primary lg:hidden"
            >
              {enabledMounts.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.name}
                </option>
              ))}
            </select>

            <nav className="flex items-center gap-1 text-sm font-medium">
              <button
                type="button"
                onClick={() => void loadDir(selectedMountId, '/')}
                className="shrink-0 rounded-md px-2 py-1 text-sky-400 hover:bg-surface"
              >
                {selectedMount?.name ?? '未选择云盘'}
              </button>
              {segments.map((seg, idx) => {
                const target = `/${segments.slice(0, idx + 1).join('/')}`;
                const isLast = idx === segments.length - 1;
                return (
                  <span key={target} className="inline-flex shrink-0 items-center gap-1">
                    <ChevronRight className="h-3.5 w-3.5 text-ink-muted" />
                    <button
                      type="button"
                      onClick={() => void loadDir(selectedMountId, target)}
                      className={`rounded-md px-2 py-1 hover:bg-surface ${
                        isLast ? 'text-ink-primary' : 'text-ink-secondary'
                      }`}
                    >
                      {seg}
                    </button>
                  </span>
                );
              })}
            </nav>
          </div>

          <div className="relative w-56 shrink-0">
            <Search className="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-ink-muted" />
            <input
              ref={searchInputRef}
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              placeholder="搜索当前目录… (⌘F)"
              className="w-full rounded-lg border border-border-strong bg-surface py-1.5 pr-7 pl-8 text-xs text-ink-primary outline-none focus:border-sky-400"
            />
            {searchQuery && (
              <button
                type="button"
                onClick={() => setSearchQuery('')}
                className="absolute top-1/2 right-2 -translate-y-1/2 text-ink-muted hover:text-ink-primary"
              >
                <X className="h-3 w-3" />
              </button>
            )}
          </div>
        </div>

        {/* 顶行 2：智能工具栏 */}
        <div className="flex flex-wrap items-center gap-2">
          {/* 组合上传按钮 */}
          <div className="relative inline-flex" onClick={(e) => e.stopPropagation()}>
            <button
              type="button"
              disabled={!selectedMountId}
              onClick={() => void handlePickUpload(false)}
              className="inline-flex items-center gap-1.5 rounded-l-lg bg-sky-500 px-3 py-1.5 text-xs font-semibold text-slate-950 hover:bg-sky-400 disabled:opacity-40"
            >
              <Upload className="h-3.5 w-3.5" />
              上传文件
            </button>
            {isTauriRuntime() && (
              <button
                type="button"
                disabled={!selectedMountId}
                onClick={() => setUploadMenuOpen((v) => !v)}
                className="inline-flex items-center rounded-r-lg border-l border-slate-950/20 bg-sky-500 px-2 py-1.5 text-slate-950 hover:bg-sky-400 disabled:opacity-40"
                aria-label="更多上传方式"
              >
                <ChevronDown className="h-3.5 w-3.5" />
              </button>
            )}

            {uploadMenuOpen && (
              <div className="absolute top-full left-0 z-30 mt-1.5 w-44 rounded-xl border border-border-strong bg-surface p-1 shadow-xl">
                <button
                  type="button"
                  onClick={() => void handlePickUpload(false)}
                  className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-ink-primary hover:bg-elevated"
                >
                  <Upload className="h-3.5 w-3.5 text-sky-400" />
                  上传本地文件…
                </button>
                <button
                  type="button"
                  onClick={() => void handlePickUpload(true)}
                  className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-ink-primary hover:bg-elevated"
                >
                  <FolderUp className="h-3.5 w-3.5 text-emerald-400" />
                  上传文件夹 (递归)…
                </button>
              </div>
            )}
          </div>

          {isTauriRuntime() && (
            <button
              type="button"
              disabled={!selectedMountId}
              onClick={() => void handlePasteFromClipboard()}
              className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
            >
              <ClipboardPaste className="h-3.5 w-3.5" />
              ⌘V 粘贴
            </button>
          )}

          <button
            type="button"
            disabled={!selectedMountId}
            onClick={() => setMkdirModalOpen(true)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
          >
            <FolderPlus className="h-3.5 w-3.5" />
            新建目录
          </button>

          <button
            type="button"
            disabled={!selectedMountId}
            onClick={() => setPolicyDrawerOpen(true)}
            className="relative inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
          >
            <SlidersHorizontal className="h-3.5 w-3.5 text-amber-400" />
            目录策略
            {hasCustomPolicy && (
              <span className="h-2 w-2 rounded-full bg-amber-400" title="已配置自定义目录策略" />
            )}
          </button>

          <button
            type="button"
            disabled={!selectedMountId}
            onClick={() => void handleQuickWarmupDir(currentPath)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-amber-500/35 bg-amber-500/10 px-3 py-1.5 text-xs font-medium text-amber-400 hover:bg-amber-500/20 disabled:opacity-40"
            title="扫描当前目录及子目录，将海报/字幕/视频首尾持久化至 L2-Hot 媒体热区"
          >
            <Flame className="h-3.5 w-3.5" />
            影视预热本目录
          </button>

          <button
            type="button"
            disabled={!selectedMountId || loading}
            onClick={() => void loadDir(selectedMountId, currentPath, true)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary disabled:opacity-40"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} />
            穿透刷新
          </button>

          {isTauriRuntime() && matchedLocalSession && (
            <button
              type="button"
              onClick={() => void handleOpenCurrentInFinder()}
              className="ml-auto inline-flex items-center gap-1.5 rounded-lg border border-border-strong bg-surface px-3 py-1.5 text-xs font-medium text-ink-secondary hover:bg-elevated hover:text-ink-primary"
            >
              <ExternalLink className="h-3.5 w-3.5 text-sky-400" />
              访达打开
            </button>
          )}
        </div>

        {/* 当前目录生效规则轻量信息条 */}
        <div className="flex items-center justify-between gap-2 rounded-xl border border-border-main bg-surface/70 px-3.5 py-2 text-[11px] text-ink-muted">
          <span className="truncate">{ruleSummaryText}</span>
          <button
            type="button"
            disabled={!selectedMountId}
            onClick={() => setPolicyDrawerOpen(true)}
            className="shrink-0 text-sky-400 hover:underline disabled:opacity-40"
          >
            调整规则
          </button>
        </div>

        {/* 文件表格（名称列自适应占满剩余空间，所有表头分割线支持拖动调整与双击复位） */}
        <div
          ref={tableWrapperRef}
          className="flex-1 overflow-auto rounded-2xl border border-border-main bg-surface"
        >
          <table
            className="w-full min-w-[660px] table-fixed text-left text-xs"
            style={
              colWidths.name != null
                ? {
                    width:
                      CHECKBOX_COL_WIDTH +
                      colWidths.name +
                      colWidths.size +
                      colWidths.time +
                      colWidths.actions,
                  }
                : undefined
            }
          >
            <thead className="sticky top-0 z-10 border-b border-border-main bg-subtle/95 text-[11px] text-ink-muted backdrop-blur-xs">
              <tr>
                <th
                  style={{ width: CHECKBOX_COL_WIDTH }}
                  className="px-3.5 py-2.5 whitespace-nowrap select-none"
                >
                  <input
                    type="checkbox"
                    checked={
                      displayedNodes.length > 0 && selectedIds.size === displayedNodes.length
                    }
                    onChange={toggleSelectAll}
                    className="rounded border-border-strong accent-sky-500"
                  />
                </th>
                <th
                  ref={nameThRef}
                  style={colWidths.name != null ? { width: colWidths.name } : undefined}
                  className="relative px-2 py-2.5 whitespace-nowrap select-none"
                >
                  <button
                    type="button"
                    onClick={() => toggleSort('name')}
                    className="inline-flex items-center gap-1 whitespace-nowrap hover:text-ink-primary"
                  >
                    名称
                    <ArrowUpDown className="h-3 w-3 shrink-0 opacity-60" />
                  </button>
                  <div
                    role="separator"
                    aria-orientation="vertical"
                    title="拖动调整列宽 · 双击恢复自适应"
                    onMouseDown={(e) => handleStartColumnResize('name', e)}
                    onDoubleClick={handleResetColumnWidths}
                    className="group/resizer absolute top-0 right-0 z-20 flex h-full w-2.5 cursor-col-resize items-center justify-center"
                  >
                    <span
                      className={`h-4 w-0.5 rounded-full transition-colors ${
                        resizingCol === 'name'
                          ? 'bg-sky-400'
                          : 'bg-border-strong/70 group-hover/resizer:bg-sky-400'
                      }`}
                    />
                  </div>
                </th>
                <th
                  style={{ width: colWidths.size }}
                  className="relative px-3 py-2.5 whitespace-nowrap select-none"
                >
                  <button
                    type="button"
                    onClick={() => toggleSort('size')}
                    className="inline-flex items-center gap-1 whitespace-nowrap hover:text-ink-primary"
                  >
                    大小
                    <ArrowUpDown className="h-3 w-3 shrink-0 opacity-60" />
                  </button>
                  <div
                    role="separator"
                    aria-orientation="vertical"
                    title="拖动调整列宽 · 双击恢复自适应"
                    onMouseDown={(e) => handleStartColumnResize('size', e)}
                    onDoubleClick={handleResetColumnWidths}
                    className="group/resizer absolute top-0 right-0 z-20 flex h-full w-2.5 cursor-col-resize items-center justify-center"
                  >
                    <span
                      className={`h-4 w-0.5 rounded-full transition-colors ${
                        resizingCol === 'size'
                          ? 'bg-sky-400'
                          : 'bg-border-strong/70 group-hover/resizer:bg-sky-400'
                      }`}
                    />
                  </div>
                </th>
                <th
                  style={{ width: colWidths.time }}
                  className="relative px-3 py-2.5 whitespace-nowrap select-none"
                >
                  <button
                    type="button"
                    onClick={() => toggleSort('time')}
                    className="inline-flex items-center gap-1 whitespace-nowrap hover:text-ink-primary"
                  >
                    修改时间
                    <ArrowUpDown className="h-3 w-3 shrink-0 opacity-60" />
                  </button>
                  <div
                    role="separator"
                    aria-orientation="vertical"
                    title="拖动调整列宽 · 双击恢复自适应"
                    onMouseDown={(e) => handleStartColumnResize('time', e)}
                    onDoubleClick={handleResetColumnWidths}
                    className="group/resizer absolute top-0 right-0 z-20 flex h-full w-2.5 cursor-col-resize items-center justify-center"
                  >
                    <span
                      className={`h-4 w-0.5 rounded-full transition-colors ${
                        resizingCol === 'time'
                          ? 'bg-sky-400'
                          : 'bg-border-strong/70 group-hover/resizer:bg-sky-400'
                      }`}
                    />
                  </div>
                </th>
                <th
                  style={{ width: colWidths.actions }}
                  className="px-3.5 py-2.5 text-right whitespace-nowrap select-none"
                >
                  快捷操作
                </th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border-main">
              {displayedNodes.length === 0 ? (
                <tr>
                  <td colSpan={5} className="px-4 py-16 text-center text-ink-muted">
                    {loading
                      ? '正在加载云盘目录…'
                      : searchQuery
                        ? `未找到包含「${searchQuery}」的项目`
                        : '当前目录为空（直接将本地文件或文件夹拖入窗口，即可 0 落盘流式上传）'}
                  </td>
                </tr>
              ) : (
                displayedNodes.map((node) => {
                  const checked = selectedIds.has(node.id);
                  return (
                    <tr
                      key={node.id}
                      onContextMenu={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        setContextMenu({
                          node,
                          x: Math.min(e.clientX, window.innerWidth - 220),
                          y: Math.min(e.clientY, window.innerHeight - 260),
                        });
                      }}
                      className={`group transition-colors ${
                        checked ? 'bg-sky-500/10' : 'hover:bg-elevated/55'
                      }`}
                    >
                      <td className="px-3.5 py-2.5">
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={() => {
                            setSelectedIds((prev) => {
                              const next = new Set(prev);
                              if (next.has(node.id)) next.delete(node.id);
                              else next.add(node.id);
                              return next;
                            });
                          }}
                          className="rounded border-border-strong accent-sky-500"
                        />
                      </td>
                      <td className="overflow-hidden px-2 py-2.5">
                        {node.kind === 'directory' ? (
                          <button
                            type="button"
                            title={node.name}
                            onClick={() => void loadDir(selectedMountId, joinChildPath(node.name))}
                            className="flex w-full min-w-0 items-center gap-2 text-left font-medium text-ink-primary hover:text-sky-400"
                          >
                            {renderNodeIcon(node)}
                            <span className="truncate">{node.name}</span>
                          </button>
                        ) : (
                          <div
                            title={node.name}
                            className="flex w-full min-w-0 items-center gap-2 text-ink-primary"
                          >
                            {renderNodeIcon(node)}
                            <span className="truncate">{node.name}</span>
                          </div>
                        )}
                      </td>
                      <td className="truncate px-3 py-2.5 font-mono whitespace-nowrap tabular-nums text-ink-muted">
                        {node.kind === 'directory' ? '—' : formatBytes(node.size)}
                      </td>
                      <td className="truncate px-3 py-2.5 font-mono text-[11px] whitespace-nowrap tabular-nums text-ink-muted">
                        {node.modified_at
                          ? new Date(node.modified_at).toLocaleString('zh-CN', {
                              hour12: false,
                            })
                          : '—'}
                      </td>
                      <td className="overflow-hidden px-3.5 py-2.5 text-right whitespace-nowrap">
                        <div className="inline-flex items-center gap-1 opacity-85 transition-opacity group-hover:opacity-100">
                          {node.kind === 'file' ? (
                            <>
                              <button
                                type="button"
                                onClick={() => void handleParallelDownload([node])}
                                className="rounded-md border border-border-strong bg-subtle px-2 py-1 text-[11px] text-ink-secondary hover:border-sky-400/60 hover:text-sky-400"
                                title="多线程并行下载"
                              >
                                并行下载
                              </button>
                              <button
                                type="button"
                                onClick={() => setPrefetchTarget(node)}
                                className="rounded-md border border-border-strong bg-subtle px-2 py-1 text-[11px] text-ink-secondary hover:border-amber-400/60 hover:text-amber-400"
                                title="预热缓存秒开播放"
                              >
                                预热
                              </button>
                              <button
                                type="button"
                                onClick={() => void handleCopyStream(node)}
                                className="rounded-md border border-border-strong bg-subtle px-2 py-1 text-[11px] text-ink-secondary hover:text-ink-primary"
                                title="复制流式播放直链"
                              >
                                直链
                              </button>
                            </>
                          ) : (
                            <>
                              <button
                                type="button"
                                onClick={() => void handleQuickWarmupDir(joinChildPath(node.name))}
                                className="inline-flex items-center gap-1 rounded-md border border-amber-500/35 bg-amber-500/10 px-2 py-1 text-[11px] text-amber-400 hover:bg-amber-500/20"
                                title="将目录树、海报/字幕与视频首尾写入 L2-Hot 媒体热区（Infuse 加速）"
                              >
                                <Flame className="h-3 w-3" />
                                影视预热
                              </button>
                              <button
                                type="button"
                                onClick={() => setRenameTarget(node)}
                                className="rounded-md border border-border-strong bg-subtle px-2 py-1 text-[11px] text-ink-secondary hover:text-ink-primary"
                              >
                                重命名
                              </button>
                            </>
                          )}
                          <button
                            type="button"
                            onClick={(e) => {
                              e.stopPropagation();
                              const rect = e.currentTarget.getBoundingClientRect();
                              setContextMenu({
                                node,
                                x: Math.min(rect.right - 196, window.innerWidth - 210),
                                y: Math.min(rect.bottom + 6, window.innerHeight - 250),
                              });
                            }}
                            className="rounded-md border border-border-strong bg-subtle p-1 text-ink-muted hover:text-ink-primary"
                            title="更多操作"
                          >
                            <MoreHorizontal className="h-3.5 w-3.5" />
                          </button>
                        </div>
                      </td>
                    </tr>
                  );
                })
              )}
            </tbody>
          </table>
        </div>

        {/* 多选批量操作浮动条 */}
        {selectedNodes.length > 0 && (
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-sky-500/40 bg-surface px-4 py-2.5 shadow-lg">
            <span className="text-xs font-medium text-ink-primary">
              已选中 <span className="text-sky-400">{selectedNodes.length}</span> 个项目
            </span>
            <div className="flex items-center gap-2">
              {selectedNodes.some((n) => n.kind === 'file') && (
                <button
                  type="button"
                  onClick={() => void handleParallelDownload(selectedNodes)}
                  className="inline-flex items-center gap-1 rounded-lg bg-sky-500 px-3 py-1 text-xs font-medium text-slate-950 hover:bg-sky-400"
                >
                  <Download className="h-3.5 w-3.5" />
                  批量并行下载
                </button>
              )}
              <button
                type="button"
                onClick={() => setDeleteTargets(selectedNodes)}
                className="inline-flex items-center gap-1 rounded-lg border border-rose-500/40 bg-rose-500/10 px-3 py-1 text-xs font-medium text-rose-400 hover:bg-rose-500/20"
              >
                <Trash2 className="h-3.5 w-3.5" />
                批量删除
              </button>
              <button
                type="button"
                onClick={() => setSelectedIds(new Set())}
                className="rounded-lg border border-border-strong px-2.5 py-1 text-xs text-ink-muted hover:text-ink-primary"
              >
                取消选择
              </button>
            </div>
          </div>
        )}
      </div>

      {/* 右键 / 更多全能上下文菜单 */}
      {contextMenu && (
        <div
          style={{ left: contextMenu.x, top: contextMenu.y }}
          onClick={(e) => e.stopPropagation()}
          className="fixed z-50 w-52 rounded-xl border border-border-strong bg-surface p-1.5 shadow-2xl"
        >
          {contextMenu.node.kind === 'file' && (
            <>
              <button
                type="button"
                onClick={() => {
                  const target = contextMenu.node;
                  setContextMenu(null);
                  void handleParallelDownload([target]);
                }}
                className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-ink-primary hover:bg-elevated"
              >
                <Download className="h-3.5 w-3.5 text-sky-400" />
                多线程并行下载…
              </button>
              <button
                type="button"
                onClick={() => {
                  const target = contextMenu.node;
                  setContextMenu(null);
                  void handleCopyStream(target);
                }}
                className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-ink-primary hover:bg-elevated"
              >
                <Copy className="h-3.5 w-3.5 text-ink-secondary" />
                复制流式播放直链
              </button>
              <button
                type="button"
                onClick={() => {
                  const target = contextMenu.node;
                  setContextMenu(null);
                  setPrefetchTarget(target);
                }}
                className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-ink-primary hover:bg-elevated"
              >
                <Flame className="h-3.5 w-3.5 text-amber-400" />
                一键预热缓存（首尾段）
              </button>
              <button
                type="button"
                onClick={() => {
                  const target = contextMenu.node;
                  setContextMenu(null);
                  setCopyTarget(target);
                }}
                className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-ink-primary hover:bg-elevated"
              >
                <ArrowRightLeft className="h-3.5 w-3.5 text-emerald-400" />
                跨云复制到…
              </button>
              <div className="my-1 border-t border-border-main" />
            </>
          )}

          {contextMenu.node.kind === 'directory' && (
            <>
              <button
                type="button"
                onClick={() => {
                  const target = contextMenu.node;
                  setContextMenu(null);
                  void handleQuickWarmupDir(joinChildPath(target.name));
                }}
                className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-amber-400 hover:bg-amber-500/15"
              >
                <Flame className="h-3.5 w-3.5" />
                一键预热影视目录（Infuse）
              </button>
              <div className="my-1 border-t border-border-main" />
            </>
          )}

          <button
            type="button"
            onClick={() => {
              const target = contextMenu.node;
              setContextMenu(null);
              setRenameTarget(target);
            }}
            className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-ink-primary hover:bg-elevated"
          >
            <Pencil className="h-3.5 w-3.5 text-ink-secondary" />
            重命名
          </button>

          <button
            type="button"
            onClick={() => {
              const target = contextMenu.node;
              setContextMenu(null);
              setDeleteTargets([target]);
            }}
            className="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-left text-xs text-rose-400 hover:bg-rose-500/15"
          >
            <Trash2 className="h-3.5 w-3.5" />
            删除
          </button>
        </div>
      )}

      {/* ==================== 统一弹窗与抽屉 ==================== */}
      <FolderPolicyDrawer
        open={policyDrawerOpen}
        mountId={selectedMountId}
        mountName={selectedMount?.name ?? '当前云盘'}
        folderPath={currentPath}
        onClose={() => setPolicyDrawerOpen(false)}
        onChanged={() => void refreshDirPolicies(selectedMountId, currentPath)}
      />

      <PromptDialog
        open={mkdirModalOpen}
        title="新建文件夹"
        subtitle={`将在 ${selectedMount?.name ?? '云盘'}:${currentPath} 下创建`}
        label="文件夹名称"
        placeholder="例如：4K 收藏"
        confirmLabel="立即创建"
        busy={modalBusy}
        onSubmit={handleCreateFolderSubmit}
        onClose={() => setMkdirModalOpen(false)}
      />

      <PromptDialog
        open={Boolean(renameTarget)}
        title="重命名项目"
        subtitle={renameTarget ? `原名称：${renameTarget.name}` : undefined}
        label="新名称"
        initialValue={renameTarget?.name ?? ''}
        confirmLabel="确认重命名"
        busy={modalBusy}
        onSubmit={handleRenameSubmit}
        onClose={() => setRenameTarget(null)}
      />

      <PromptDialog
        open={Boolean(webDownloadTarget)}
        title="并行下载到服务器本地路径"
        subtitle="无头 Web 模式：请输入服务端保存绝对路径（支持多线程断点续传）"
        label="本地目标完整路径"
        initialValue={webDownloadTarget ? `/tmp/${webDownloadTarget.name}` : ''}
        confirmLabel="开始并行下载"
        busy={modalBusy}
        onSubmit={async (dest) => {
          if (!webDownloadTarget || !selectedMountId) return;
          setModalBusy(true);
          try {
            await apiClient.downloadLocalFile(
              selectedMountId,
              joinChildPath(webDownloadTarget.name),
              dest,
            );
            setWebDownloadTarget(null);
            pushToast({
              kind: 'success',
              title: '已加入多线程并行下载队列',
              description: dest,
              actionLabel: '查看传输',
              onAction: onSwitchToTransfers,
            });
          } catch (err) {
            pushToast({
              kind: 'error',
              title: '启动下载失败',
              description: err instanceof Error ? err.message : String(err),
            });
          } finally {
            setModalBusy(false);
          }
        }}
        onClose={() => setWebDownloadTarget(null)}
      />

      <ConfirmDialog
        open={Boolean(deleteTargets && deleteTargets.length > 0)}
        title={
          deleteTargets && deleteTargets.length > 1
            ? `确认删除选中的 ${deleteTargets.length} 个项目？`
            : `确认删除「${deleteTargets?.[0]?.name ?? ''}」？`
        }
        description="此操作将直接作用于云盘或映射存储源，请确认后再继续。"
        confirmLabel="确认删除"
        danger
        busy={modalBusy}
        onConfirm={handleDeleteConfirmed}
        onClose={() => setDeleteTargets(null)}
      />

      <PrefetchModal
        open={Boolean(prefetchTarget)}
        mountId={selectedMountId}
        virtualPath={prefetchTarget ? joinChildPath(prefetchTarget.name) : '/'}
        node={prefetchTarget}
        onClose={() => setPrefetchTarget(null)}
      />

      <CopyBetweenModal
        open={Boolean(copyTarget)}
        mounts={mounts}
        srcMountId={selectedMountId}
        srcVirtualPath={copyTarget ? joinChildPath(copyTarget.name) : '/'}
        node={copyTarget}
        onClose={() => setCopyTarget(null)}
        onCopied={() => void loadDir(selectedMountId, currentPath, true)}
      />
    </div>
  );
}
