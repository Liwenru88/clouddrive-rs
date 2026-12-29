# `clouddrive-rs` 零落盘上传体系与字节级实时进度规划设计文档

> 所属项目：`clouddrive-rs`  
> 文档定位：面向夸克网盘等对象存储协议约束（预上传需知总大小与全量 MD5/SHA1），设计一套 **全链路零临时磁盘写入**、**多入口无缝触发**、**字节级实时进度可观测** 的统一上传架构。  
> 涵盖四大核心能力：
> 1. **访达挂载盘纯内存直传 + 超限安全拒收与引导**（杜绝挂载盘写临时文件损耗 SSD，超限即拦截并引导改用软件/右键流式上传）；
> 2. **软件内原生拖放（文件/文件夹）+ 剪贴板粘贴（`Cmd+V`）+ 对话框选文件上传**（零拷贝获取真实源路径，任意大小 0 落盘边读边传）；
> 3. **访达（Finder）右键菜单「上传到 CloudDrive RS」**（基于 macOS 原生 Quick Action，免证书、免辅助功能权限、支持多选与文件夹、带本地防 CSRF 安全校验）；
> 4. **统一 64 KiB 字节级流式进度 + 实时速率（MB/s）+ ETA + 双端自动推送**（Tauri Event + WebSocket，无需手动刷新）。  
> 文档范围：仅规划与架构设计，待确认后按分期实施。

---

## 1. 背景、现状诊断与量化目标

### 1.1 为什么必须采用“双轨零落盘”设计？

在 macOS 上向云盘上传文件，存在两个底层约束不可绕过：
1. **操作系统挂载接口约束**：当用户通过访达向 macFUSE / NFSv3 挂载盘写入文件时，内核不会透露源文件路径，也不会在 `create` 阶段告知最终文件总大小，而是发送一系列 `write(offset, data)` 调用，直到 `release`（FUSE）或静默结束（NFS）才知道写入完成。
2. **夸克网盘上传协议约束**（见 `crates/providers/quark/src/upload.rs`）：发起第 1 个 OSS 分片 `PUT` 前，必须先向 `/file/upload/pre` 提交精确的 `size` 获取 `upload_id` 与绑定大小的 `x-oss-callback`，并向 `/file/update/hash` 提交完整文件的 MD5/SHA1 进行秒传与校验。

若为了大文件在挂载盘强行写本地临时盘，会带来双倍 SSD 写入损耗；而若无上限全部塞入内存，拖入数 GB 电影会直接导致进程 OOM。同时，通过全局鼠标/键盘钩子强行拦截访达拖拽或移动存在目录误判与“源文件被访达提前删除导致数据丢失”的严重隐患。

因此，本设计采用最清晰、零数据风险、零临时磁盘损耗的 **双轨零落盘架构**：
- **轨道 A（挂载盘写入 · 中小文件快车道）**：macFUSE / NFSv3 / WebDAV `PUT` 写入全程驻留内存配额池（默认单文件 ≤ 256 MiB、总池 ≤ 1 GiB，可配置），写完零拷贝直传 OSS，**全程 0 磁盘临时文件**；超出红线立即返回标准超大错误并弹出系统通知与前端引导，提醒用户通过软件或访达右键直传。
- **轨道 B（主动流式直传 · 大文件与批量主通道）**：通过**软件内原生拖放**、**剪贴板粘贴（`Cmd+V`）**、**选文件/文件夹按钮**与**访达右键「上传到 CloudDrive RS」**直接取得本机源路径，从原文件流式算哈希 + 4 MiB 分片直传，**无论 100 MB 还是 100 GB、单文件还是嵌套文件夹，全程 0 临时文件、内存固定仅占 ~4–8 MiB**。

### 1.2 现状代码缺口清单

| 编号 | 现有短板 | 涉及代码位置 | 影响 |
| :--- | :--- | :--- | :--- |
| **G1** | 挂载盘与 WebDAV 写入无条件落盘临时文件 | `crates/mount/src/staging.rs`、`crates/gateway/src/webdav.rs` | 即便保存几 KB 笔记也要写盘 + 读盘算哈希 + 再读盘上传；大文件还会产生数 GB 临时文件损耗 SSD |
| **G2** | `StorageProvider` 上传接口仅接受 `local_path: &Path` | `crates/vfs-core/src/provider.rs`、`crates/providers/quark/src/upload.rs` | 无法直接消费内存 `Bytes` 切片与预计算哈希，必须先落盘才能复用上传管线 |
| **G3** | 上传进度按整块 4 MiB 完成后上报，且无哈希进度/速率/ETA | `crates/providers/quark/src/upload.rs`、`crates/vfs-core/src/upload_queue.rs` | 慢速上传时进度条停顿数秒才跳动；大文件计算 MD5/SHA1 期间界面看似卡在 0%；缺少实时速度与剩余时间 |
| **G4** | 桌面端未转发事件、前端不会自动刷新，挂载上传无法取消 | `apps/desktop/src-tauri/src/lib.rs`、`apps/desktop/web/src/pages/TransfersCachePage.tsx`、`upload_queue.rs` | 必须手动点「刷新」才能看进度；侧边栏无活跃传输提醒；挂载盘写入任务无法在传输中心取消 |
| **G5** | 缺少原生拖放、剪贴板粘贴与访达右键直接上传入口 | `apps/desktop/web/src/pages/BrowserPage.tsx`、`apps/desktop/src-tauri/src/lib.rs` | 用户上传大文件或文件夹缺乏顺手、零落盘的直达入口 |

### 1.3 量化设计目标（SLO）

| 指标维度 | 目标值 | 说明 |
| :--- | :--- | :--- |
| 本地临时文件磁盘写入量 | **0 字节**（所有轨道） | 挂载盘纯内存直传；软件内/右键上传直接流式读原文件 |
| 挂载盘内存安全红线 | 单文件默认 ≤ **256 MiB**，总池 ≤ **1 GiB** | 严格 RAII 配额控制，超限 0ms 释放并拒收，杜绝 OOM |
| 流式直传大文件内存峰值 | 单任务 ≤ **8 MiB** | 256 KiB 哈希缓冲 + 4 MiB 分片/64 KiB 流式发送 |
| 进度上报粒度与 UI 刷新延迟 | **64 KiB** 字节级采样，**150–200ms** 实时推送 | 平滑进度条 + EWMA 实时速率 + 动态 ETA，免手动刷新 |
| 取消上传中断延迟 | **≤ 300ms** | 取消令牌贯通 64 KiB 流式请求体与哈希循环，立即中断 TCP 连接 |
| 访达超限拦截用户体验 | 100% 返回标准系统错误 + **≤ 500ms** 弹出明确引导 | 系统通知 + 应用顶部引导条，支持一键定位目录上传 |

---

## 2. 总体架构与端到端数据流

### 2.1 全链路架构全景图

```mermaid
flowchart TB
    subgraph Entry["四类统一上传入口"]
        E1["轨道 A · 本地挂载写入\nmacFUSE / NFSv3 / WebDAV PUT"]
        E2["轨道 B1 · 软件内原生拖放\nTauri onDragDropEvent (文件/文件夹)"]
        E3["轨道 B2 · 剪贴板粘贴 & 选择器\nCmd+V (NSPasteboard) / NSOpenPanel"]
        E4["轨道 B3 · 访达右键菜单\nmacOS Quick Action (.workflow)"]
        E5["Web 无头降级\nHTTP 流式表单/拖放上传"]
    end

    subgraph Guard["内存暂存与路径接入层"]
        M1["MemoryStagingStore\n纯内存缓冲 + 顺序增量 MD5/SHA1 + RAII 配额池"]
        R1["超限拒收门禁\nEFBIG / NFS3ERR_FBIG / 413\n广播 UploadRejected 引导"]
        P1["PathIntakeScanner\n目录递归展开 + 忽略过滤 + 背压水位"]
        SEC["本地安全门禁\nX-CloudDrive-Token (0600) + 同源校验"]
    end

    subgraph Core["VFS 核心上传管线 (vfs-core)"]
        UP["UploadPayload\nMemory(Bytes + 可选哈希) | LocalFile(PathBuf)"]
        S1["Stage 1 · 预处理与秒传池\n(max_preprocess_tasks)\n流式 256KiB 算哈希 + 汇报 Hashing 进度"]
        S2["Stage 2 · 优先级网络上传池\n(max_process_tasks)\nMountWrite > Copy > ManualUpload > Backup"]
        LIVE["LiveTaskRegistry\n内存态实时进度 / EWMA 速率 / ETA / CancellationToken"]
        DB["SQLite transfer_tasks\n状态变更或 ≥2s 低频节流落盘"]
    end

    subgraph Driver["驱动层 (provider-quark 等)"]
        STREAM["64 KiB ProgressCountingStream\n显式 Content-Length + UploadThrottle 平滑限速"]
        OSS["阿里云 OSS 分片 PUT → Complete → /file/upload/finish"]
    end

    subgraph Push["双端实时事件推送与前端 UX"]
        BUS["VfsEngine Broadcast EventBus"]
        TAURI["Tauri Event (vfs-event)\n+ macOS 原生通知 + 窗口唤起"]
        WS["WebSocket /api/v1/events\n(断线自动重连)"]
        UI["React 全局状态 Store\n侧边栏速率徽标 / 全局拦截引导条 / 丝滑进度卡片 / 自动刷新目录"]
    end

    E1 --> M1
    M1 -->|"未超限"| UP
    M1 -->|"超过单文件或总池上限"| R1
    R1 --> BUS

    E2 --> P1
    E3 --> P1
    E4 --> SEC --> P1
    P1 --> UP
    E5 --> UP

    UP --> S1 -->|"秒传命中"| LIVE
    S1 -->|"未命中"| S2 --> STREAM --> OSS
    STREAM -->|"64KiB / 150ms 进度"| LIVE
    LIVE --> DB
    LIVE --> BUS
    BUS --> TAURI --> UI
    BUS --> WS --> UI
```

### 2.2 挂载盘超限拒收与引导时序

```mermaid
sequenceDiagram
    participant Finder as macOS 访达
    participant FUSE as macFUSE / NFSv3
    participant Stage as MemoryStagingStore
    participant Bus as VfsEngine EventBus
    participant Desktop as Tauri 桌面端 & UI

    Finder->>FUSE: create("movie_4k.mp4") + write(offset, chunk)
    FUSE->>Stage: write_at(ino, offset, data)
    Stage->>Stage: 校验 new_end > 256MiB 或 pool_used + delta > 1GiB
    Stage->>Stage: 立即释放已占内存、归还配额、标记 rejected
    Stage->>Bus: 广播 UploadRejected (5秒防抖去重)
    Stage-->>FUSE: Err(VfsError::PayloadTooLarge)
    FUSE-->>Finder: Errno::EFBIG / NFS3ERR_FBIG（访达立即停止写入）
    Bus->>Desktop: 推送 vfs-event (UploadRejected)
    Desktop->>Desktop: 弹出 macOS 原生通知 + 应用顶部引导条
    Note over Desktop: 引导用户：拖入应用窗口 / 访达右键「上传到 CloudDrive RS」
```

---

## 3. 核心模块详细设计

### 3.1 模块一：统一上传载荷抽象（`UploadPayload`）与驱动层零拷贝改造

#### 3.1.1 核心数据结构（`crates/vfs-core/src/provider.rs`）

```rust
/// 预计算或流式计算得到的完整文件摘要
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    pub size: u64,
    pub md5_hex: String,
    pub sha1_hex: String,
}

/// 内存配额 RAII 守卫：Drop 时原子归还所占用的内存上传池配额，防止取消或异常造成配额泄漏
pub struct MemoryPoolGuard {
    pool_used: Arc<AtomicU64>,
    reserved_bytes: u64,
}

/// 统一上传数据载荷
pub enum UploadPayload {
    /// 纯内存零拷贝载荷（来自挂载盘写入或 Web 小文件流）
    Memory {
        data: Bytes,
        /// 若写入阶段为严格顺序写，可直接复用增量算出的 MD5/SHA1，免去二次扫描
        precomputed_hash: Option<FileHashes>,
        /// 绑定到上传生命周期结束自动归还全局内存配额
        _guard: Option<MemoryPoolGuard>,
    },
    /// 本地原文件流式载荷（来自原生拖放 / 剪贴板粘贴 / 访达右键 / 本地文件选择）
    LocalFile(PathBuf),
}
```

#### 3.1.2 细粒度上传进度与取消上下文

将原来仅传递 `u64` 的 `mpsc::Sender<u64>` 升级为结构化上报与控制句柄（兼容平滑限速、阶段切换与毫秒级取消）：

```rust
#[derive(Debug, Clone)]
pub struct UploadProgressUpdate {
    pub stage: TransferStage,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub part_index: Option<u32>,
    pub part_total: Option<u32>,
}

/// 贯穿单次上传全生命周期的上下文（进度上报 + 限速器 + 暂停/取消令牌）
#[derive(Clone)]
pub struct UploadContext {
    pub progress_tx: mpsc::Sender<UploadProgressUpdate>,
    pub throttle: Arc<BandwidthThrottle>,
    pub paused: Arc<AtomicBool>,
    pub cancelled: Arc<AtomicBool>,
}
```

#### 3.1.3 `StorageProvider` Trait 演进与兼容原则

在 `crates/vfs-core/src/provider.rs` 中新增两个面向 `UploadPayload` 的方法，并保留旧签名兼容已有调用方与测试：
- `try_rapid_upload_payload(&self, parent_id: &str, file_name: &str, payload: &UploadPayload, ctx: &UploadContext) -> VfsResult<Option<VfsNode>>`
- `upload_payload(&self, parent_id: &str, file_name: &str, payload: UploadPayload, ctx: UploadContext) -> VfsResult<VfsNode>`
- **中间件链完整透传**：`SourceAvailabilityLayer`、`RateLimitLayer`、`RoutePolicyLayer`、`CryptoLayer`、`EventHookLayer` 同步透传新方法。
- **各驱动实现策略**：
  - **`QuarkProvider`**：
    - `UploadPayload::Memory`：若已带 `precomputed_hash` 直接跳过哈希计算；未带则单次遍历 `Bytes` 计算；OSS 分片时直接调用 `data.slice(start..end)` **零拷贝切分**，不分配额外分片缓冲区。
    - `UploadPayload::LocalFile`：使用 256 KiB 缓冲流式计算 MD5/SHA1 并同步汇报 `TransferStage::Hashing` 进度；上传分片时按 `part_size` 流式读取并包装为 64 KiB `ProgressCountingStream` 发送。
  - **`LocalProvider`**：`Memory` 直接一次 `write_all(&data)` 落到目标本地目录并回报进度；`LocalFile` 维持 256 KiB 流式拷贝并尊重 `ctx.cancelled`。
  - **`WebDavProvider`**：保留返回 `VfsError::Unsupported`。

---

### 3.2 模块二：访达挂载盘纯内存暂存 + 超限拒绝与强引导

#### 3.2.1 新增配置项（`SystemPerformanceSettings`）

在 `crates/vfs-core/src/model.rs` 中增加两项可热更新配置（带 `#[serde(default)]` 向后兼容旧数据库）：

| 字段名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `mount_upload_max_file_bytes` | `256 * 1024 * 1024`（256 MiB） | 挂载盘单文件纯内存写入上限；超过即拒收并提示改用软件/右键上传 |
| `mount_upload_memory_pool_bytes` | `1024 * 1024 * 1024`（1 GiB） | 所有并发挂载写入共享的总内存缓冲池上限；触顶时拒收新写入以保护宿主机内存 |

#### 3.2.2 `MemoryStagingStore`（重构 `crates/mount/src/staging.rs`）

彻底移除 `staging/<uuid>.tmp` 临时文件逻辑，改为全内存配额管理：

1. **内存账本 `MemoryPoolQuota`**：
   - 使用原子 CAS 循环（`compare_exchange`）从 `pool_used: Arc<AtomicU64>` 申请/释放字节增量，并发写入时绝对不会突破 `mount_upload_memory_pool_bytes` 硬顶。
   - 每个 `StagedEntry` 记录当前已预约配额 `reserved_bytes`，写入增长时动态追加预约；丢弃或超限时立即原子归还；提交上传时将 `reserved_bytes` 封装为 `MemoryPoolGuard` 转移给 `UploadPayload::Memory`，直到云盘上传结束/取消后才真正释放配额（防止内存被快速重复灌满）。
2. **顺序写增量哈希**：
   - `StagedEntry` 内部维护 `buf: Vec<u8>`、`is_sequential: bool`、`md5: Md5`、`sha1: Sha1`；
   - 若 `offset == buf.len() as u64`（正常顺序追加），直接 `buf.extend_from_slice(data)` 并同步 `md5.update(data)` / `sha1.update(data)`；
   - 若发生随机偏移写、覆盖写或 `truncate`，置 `is_sequential = false`，提交时由内存完整扫描算一次哈希。
3. **超限拒收完整状态机（防脏残留、防通知风暴）**：
   - 新增 `VfsError::PayloadTooLarge { file_name: String, observed_bytes: u64, limit_bytes: u64, reason: String }`：
     - **macFUSE** (`crates/mount/src/fuse.rs`) → `Errno::EFBIG`
     - **NFSv3** (`crates/mount/src/nfs.rs`) → `nfsstat3::NFS3ERR_FBIG`
     - **WebDAV PUT** (`crates/gateway/src/webdav.rs`) → `FsError::TooLarge`（HTTP 413）
   - 触发超限时执行原子 4 步：
     1. 立即清空 `entry.buf` 并原子归还 `entry.reserved_bytes`；
     2. 将该 `ino` 标记为 `rejected = true`（阻止后续防抖定时器和 `release`/`flush` 误提交半截数据），后续若访达继续发来残余 `write` 分片，直接快速返回 `PayloadTooLarge`；当访达清理该失败文件调用 `unlink` 或宽限期（5 秒）到期时从 `entries` 和 `inodes` 中彻底移除；
     3. 经 `(mount_id, virtual_path)` 5 秒去重器后，向 `VfsEngine::events` 广播 `VfsEvent::UploadRejected`；
     4. 返回 `Err(VfsError::PayloadTooLarge { ... })`。
4. **macOS 隐藏垃圾文件兼容**：
   - 对 `._*` / `.DS_Store`（`discard_on_commit = true`）同样纯内存接收（通常 4 KiB），保持 10 秒保留宽限期防止访达 `ESTALE`，到期静默释放内存并归还配额，不产生任何磁盘写入。
5. **WebDAV `PUT` 同步改造（`crates/gateway/src/webdav.rs`）**：
   - `VfsDavWriteFile` 同步改为内存缓冲 + 检查相同内存阈值；未超限直接以 `UploadPayload::Memory` 提交，超限释放内存、广播 `UploadRejected` 并返回 `FsError::TooLarge`。

#### 3.2.3 超限后的桌面端与前端强引导

- **macOS 系统通知**（桌面端后台监听 `VfsEvent::UploadRejected`）：
  - 调用 macOS 原生通知展示：
    - 标题：`文件超过挂载盘内存直传上限`
    - 内容：`「{file_name}」超过 {limit_mb} MiB 限制，已拦截避免写盘。请拖入 CloudDrive RS 窗口或使用访达右键「上传到 CloudDrive RS」流式上传。`
- **前端全局引导横幅**（`App.tsx` 顶部）：
  - 实时弹出高对比度提示卡片，展示被拦截文件名、目标云盘与目录，提供两个快捷按钮：
    - **「打开目标目录并拖入上传」**：一键切到「文件浏览器」并自动选中对应 `mount_id` 和 `parent_path`；
    - **「选择该文件流式上传」**：直接弹出系统原生文件选择器，选中后零落盘流式上传到该目录。

---

### 3.3 模块三：软件内原生拖放 + 剪贴板粘贴 + 递归目录流式上传

#### 3.3.1 后端统一批量/递归路径接入引擎

新增 `VfsEngine::enqueue_upload_paths(mount_id, parent_virtual_path, local_paths: Vec<PathBuf>) -> VfsResult<BatchUploadSummary>`：

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchUploadSummary {
    pub accepted_files: usize,
    pub created_dirs: usize,
    pub skipped_items: usize,
    pub task_ids: Vec<String>,
}
```

- **路径校验与规范化**：检查每个源路径存在且可读；拒绝符号链接循环（记录已访问 canonical 路径集合防止死循环）。
- **单文件**：直接封装 `UploadPayload::LocalFile(path)` 推入 `UploadQueue::enqueue_upload_payload`，**不拷贝文件、零临时磁盘占用**。
- **目录递归展开**：
  - 后台异步遍历目录树（避免上万文件阻塞 HTTP/IPC 返回，首批元数据校验后即可返回任务摘要或按批次流式入队）；
  - 自动跳过 `.DS_Store`、`._*` 以及 `SystemPerformanceSettings.upload_ignored_extensions` 中的临时后缀；
  - 按目录层级调用 `create_dir`（若云端已存在同名目录则直接复用其 `node_id`，不报错）；
  - 若源目录为空目录，也会在云盘创建对应空文件夹；
  - 遵守 `queue_high_water`（默认 2000）与 `queue_low_water`（默认 500）背压暂停/恢复机制，防止扫描超大工程目录撑爆内存队列。

#### 3.3.2 软件内原生拖放（Tauri v2）

- 在 `apps/desktop/src-tauri/tauri.conf.json` 主窗口中显式声明 `"dragDropEnabled": true`（Tauri v2 默认开启，显式声明更清晰）。
- 在前端 `BrowserPage.tsx`（并支持全局拖入自动切换）通过 `@tauri-apps/api/webview` 的 `getCurrentWebview().onDragDropEvent(...)` 监听：
  - `enter` / `over`：显示全区域蓝色虚线拖放浮层，明确提示 `松开即可流式上传到「{mountName}:{currentPath}」（零落盘直传，支持文件与文件夹）`；
  - `drop`：直接取 `event.payload.paths` 调用 Tauri 命令 `upload_local_paths(mountId, currentPath, paths)`；
  - `leave`：收起浮层。
- **Web 无头模式（纯浏览器）降级兼容**：
  - 非 Tauri 环境监听 HTML5 `dragover`/`drop` 与 `<input type="file" multiple>`，走新增的 `POST /api/v1/transfers/upload-stream?mount_id=...&parent_path=...&file_name=...` 接口（单文件 ≤ `mount_upload_max_file_bytes` 直接读入内存 `UploadPayload::Memory` 直传，超限返回 413 提示使用桌面端或指定本机路径接口）。

#### 3.3.3 剪贴板粘贴上传（`Cmd+V` & 工具栏按钮）

- 新增 Tauri 命令 `read_clipboard_file_paths() -> Result<Vec<String>, String>`：
  - **macOS 实现**：调用 `/usr/bin/osascript -l JavaScript` 读取 `$.NSPasteboard.generalPasteboard.readObjectsForClassesOptions([$.NSURL], ...)`，提取全部 `file://` URL 并返回解码后的本地绝对路径列表（支持访达中一次 `Cmd+C` 复制的多个文件与文件夹，耗时 ~50ms，**零新增 Rust 依赖、零“辅助功能”系统权限弹窗**）。
  - 若剪贴板中当前是普通文本而非文件 URL，返回空数组 `[]`，不干扰正常文本粘贴。
- **前端交互**：
  - 在「文件浏览器」页面监听 `keydown`（`Meta+V` / `Ctrl+V`），当 `document.activeElement` 不是 `INPUT` / `TEXTAREA` / `SELECT` 且未处于编辑态时触发；
  - 同时在工具栏提供显式的 **「粘贴上传」**、**「上传文件」**、**「上传文件夹」** 三个按钮（文件/文件夹选择器采用官方 `tauri-plugin-dialog`，原生 macOS `NSOpenPanel` 体验）；
  - 读到路径后直接调用 `upload_local_paths` 入队，并弹出反馈提示「已将剪贴板中的 N 个项目加入零落盘上传队列」。

---

### 3.4 模块四：访达右键菜单上传（macOS 原生 Quick Action）

#### 3.4.1 技术选型：为什么用 `~/Library/Services/*.workflow`？

| 对比维度 | macOS Quick Action (`.workflow`) | FinderSync Extension (`.appex`) |
| :--- | :--- | :--- |
| 开发者签名与沙箱要求 | **零签名要求**，开发版与发布版立即可用 | 必须 Apple Developer 证书签名 + App Sandbox 打包 |
| 系统权限弹窗 | **无**（macOS 原生把选中路径交给工作流） | 需在系统扩展中手动开启 |
| 支持多选文件与文件夹 | **原生支持**（路径作为 `"$@"` 传入） | 支持 |
| 安装与卸载成本 | 应用内一键生成/删除目录 + `pbs -update` 立即生效 | 随 `.app` 捆绑安装 |
| 绑定全局快捷键 | 原生支持在「系统设置 → 键盘快捷键 → 服务」绑定 | 不支持 |

#### 3.4.2 工作流包结构与一键安装管理

安装路径：`~/Library/Services/上传到 CloudDrive RS.workflow`
- `Contents/Info.plist`：声明 `NSServices`，`NSSendFileTypes = ["public.item"]`（同时支持文件和文件夹），菜单显示名 `上传到 CloudDrive RS`。
- `Contents/document.wflow`：内嵌轻量 `Run Shell Script`（`/bin/zsh`，`Pass input: as arguments`）：
  1. 从 `<data_dir>/local_token` 读取本机防 CSRF 密钥，从 `<data_dir>/runtime_endpoint` 读取当前实际监听地址（默认 `http://127.0.0.1:19798`）；
  2. 通过 Python3/jq 将 `"$@"` 安全序列化为 JSON 数组（完美支持含空格、中文、引号、换行的文件名）；
  3. 携带请求头 `X-CloudDrive-Token` POST 至 `http://127.0.0.1:19798/api/v1/integrations/finder-intake`；
  4. 若服务未启动或返回错误，立即调用 `osascript -e 'display notification ...'` 提示用户「CloudDrive RS 未运行，请先启动应用」或显示具体错误原因。
- 安装或卸载后自动执行 `/System/Library/CoreServices/pbs -update`，**访达右键「快速操作」菜单即时刷新生效，无需重启电脑或访达**。

#### 3.4.3 右键触发的两种目标模式（在「设置」中可切换）

在 `SystemPerformanceSettings` 中新增配置：
- `finder_upload_mode`: `"direct"`（默认直接上传） | `"ask_window"`（唤起窗口选目录）
- `finder_default_mount_id`: `Option<String>`（默认目标云盘 ID，空则取首个已启用挂载点）
- `finder_default_dir`: `String`（默认目标目录，如 `"/"` 或 `"/收件箱"`）

工作行为：
- **`direct` 模式（零打扰，默认）**：后端收到路径后立即校验默认挂载点并调用 `enqueue_upload_paths`，立刻返回已入队数量，同时发一条 macOS 系统通知「已开始流式上传 N 个项目到 夸克网盘:/」。
- **`ask_window` 模式（精准选目录）**：后端广播 `VfsEvent::ExternalUploadRequested { local_paths }`，桌面端收到后自动拉起并聚焦主窗口，前端弹出「确认上传目标」弹窗（展示已选项目清单 + 云盘与目录选择器，一键确认开传）。

#### 3.4.4 本地接口安全防线（防恶意网页 CSRF）

由于本机 HTTP 网关监听 `127.0.0.1:19798`，任何涉及读取本机任意路径的接口（`/api/v1/transfers/upload-local`、`/api/v1/transfers/upload-paths`、`/api/v1/integrations/finder-intake`）都存在跨站请求伪造（CSRF）风险——恶意网页若诱导浏览器向 `127.0.0.1:19798` 发请求，可能将本机敏感文件上传到云盘。

安全防护设计：
1. 应用启动时在 `<data_dir>/local_token` 自动生成 32 字节随机十六进制密钥，文件权限严格设为 **`0600`**（仅当前操作系统用户可读）；
2. HTTP 网关收紧 CORS 策略，**禁止非同源外部网页跨域调用本地敏感写接口**；
3. 对所有接受 `local_path` / `local_paths` 的 HTTP REST 接口强制校验 `X-CloudDrive-Token`（Tauri 桌面端走内部 IPC 不经 HTTP，Quick Action 脚本直接读取 `0600` 的 `local_token` 携带）；
4. 同步写入 `<data_dir>/runtime_endpoint`（仅记录实际监听端口），保证端口变更时右键菜单依然精准连通。

---

### 3.5 模块五：统一 64 KiB 字节级流式进度与双端自动推送体系

#### 3.5.1 扩展任务模型（兼容 SQLite 现有 Schema）

在 `crates/vfs-core/src/model.rs` 中新增：

```rust
/// 传输精细阶段
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransferStage {
    #[default]
    Queued,      // 排队等待槽位
    Hashing,     // 正在流式计算 MD5 / SHA1
    RapidCheck,  // 云端秒传预检中
    Uploading,   // 分片上传中
    Completing,  // 合并分片并通知云盘入库
    Downloading, // 多线程下载中
    Spooling,    // 跨云中转拉取中
    Completed,   // 已完成
    Failed,      // 失败
    Cancelled,   // 已取消
}

/// 传输数据来源介质（用于 UI 直观标注是否零落盘）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransferSourceMode {
    Memory,      // 挂载盘/Web 内存直传（0 落盘）
    #[default]
    LocalStream, // 本地原文件流式直传（0 落盘）
    DiskSpool,   // 跨云复制中转
}
```

`TransferTask` 扩展实时运行态字段（均带 `#[serde(default)]`）：
- `stage: TransferStage`
- `source_mode: TransferSourceMode`
- `speed_bps: u64`（EWMA 实时速率，单位 Byte/s）
- `eta_secs: Option<u64>`（动态剩余秒数估算）
- `part_index: Option<u32>`、`part_total: Option<u32>`（分片进度，如 `3/12`）
- `rapid_uploaded: bool`（是否命中秒传）

> **数据库零破坏策略**：SQLite `transfer_tasks` 表保持兼容（不强迫全量重建表），高频变化的 `speed_bps`、`eta_secs`、`stage`、`part_index` 维护在 `UploadQueue` 内存 `live_tasks` 快照表中；仅在任务状态/阶段切换或间隔 ≥ 2 秒时节流写回 `transfer_tasks`（`done_bytes` / `status` / `error`），既避免高频写 SQLite 引发 WAL 锁竞争，又能保留历史记录。

#### 3.5.2 夸克 64 KiB 流式上传体（`ProgressCountingStream`）

在 `crates/providers/quark/src/upload.rs` 中，把每个 OSS 分片的上传方式从“整块 `body(chunk)`”改为流式子块发送：

1. **分片数据源统一抽象**：
   - `Memory(Bytes)`：直接零拷贝切出当前分片 `part_bytes = data.slice(offset..offset + part_len)`；
   - `LocalFile`：读取当前分片长度（`part_len`，通常 4 MiB）或按 64 KiB 切片产出流；
2. **显式声明 `Content-Length`（关键协议约束）**：
   - 阿里云 OSS `UploadPart` **要求请求头必须携带精确 `Content-Length: {part_len}`**，否则 `reqwest::Body::wrap_stream` 默认会使用 `Transfer-Encoding: chunked` 导致 OSS 返回 `411 Length Required` 或签名校验失败；
   - 因此必须在 `HeaderMap` 中显式插入 `CONTENT_LENGTH = part_len`。
3. **64 KiB 子块流内部闭环**：
   - 每次 `poll` / `async_stream` 产出最多 `64 KiB` 的 `Bytes`：
     1. 检查 `ctx.cancelled`：若已取消，立即 yield `Err(io::Error::new(Interrupted, "upload cancelled"))` 立刻中断底层 TCP 连接；
     2. 检查 `ctx.paused`：若已暂停，异步休眠等待恢复（同时响应取消）；
     3. 调用 `ctx.throttle.consume(sub_len).await`：实现 **64 KiB 级平滑上传限速**（消除原先 4 MiB 突刺限速抖动）；
     4. 累加 `uploaded_bytes`，若距上次推送 ≥ **150ms** 或累计增量 ≥ **256 KiB** 或到达分片末尾，发送 `UploadProgressUpdate`；
4. **Stage 1 哈希阶段同步报进度**：
   - 对大文件（如 10 GB 视频）在 `hash_file_md5_sha1` 256 KiB 循环中同样检查 `ctx.cancelled` 并每 150ms 推送一次 `TransferStage::Hashing` + 已扫描字节数，用户从第 0.2 秒起就能看到“计算哈希 12% → 58% → 100%”，彻底消除大文件起传假死感。
   - **避免重复算哈希**：Stage 1 计算得到的 `(md5_hex, sha1_hex)` 及预上传未命中结果直接透传给 Stage 2（或缓存于本次任务上下文），**杜绝 Stage 1 算一遍 MD5/SHA1、Stage 2 又重算一遍**（现有代码存在此重复计算，本次一并消除，大文件直接省一半本地读盘时间！）。

#### 3.5.3 EWMA 实时速率与 ETA 算法（`UploadQueue`）

在 `crates/vfs-core/src/upload_queue.rs` 中，为每个活跃任务维护 `SpeedEstimator`：
- 采样窗口：`dt >= 200ms` 时计算瞬时速率 $v_{\text{inst}} = \frac{\Delta \text{bytes}}{\Delta t}$；
- 指数加权移动平均平滑：
  $$v_{\text{ewma}} = \begin{cases} v_{\text{inst}} & \text{首次有效采样} \\ 0.3 \cdot v_{\text{inst}} + 0.7 \cdot v_{\text{ewma}} & \text{后续采样} \end{cases}$$
- 预计剩余时间：当 $v_{\text{ewma}} > 0$ 且 `total_bytes > done_bytes` 时，$\text{eta\_secs} = \lceil \frac{\text{total\_bytes} - \text{done\_bytes}}{v_{\text{ewma}}} \rceil$；暂停或排队时置 `speed_bps = 0`、`eta_secs = None`。
- 统一将 `run_upload_tracked`（挂载写入）与 `enqueue_upload_payload`（手动/拖放/右键上传）全部接入 `controls` 与 `live_tasks`，使所有传输任务均支持统一的实时进度展示、暂停、恢复与取消。

#### 3.5.4 双端事件推送与前端实时体验

1. **桌面端事件桥接（`apps/desktop/src-tauri/src/lib.rs`）**：
   - 在 `setup()` 中起一条后台监听协程订阅 `engine.subscribe_events()`：
     - 所有 `VfsEvent` 统一调用 `app_handle.emit("vfs-event", &event)` 推送至前端 WebView；
     - 遇到 `VfsEvent::UploadRejected` 时额外触发 macOS 原生系统通知；
     - 遇到 `VfsEvent::ExternalUploadRequested` 时自动 `show()` + `unminimize()` + `set_focus()` 唤起主窗口。
2. **Web 端事件桥接（`apps/desktop/web/src/lib/events.ts`）**：
   - 封装统一订阅器 `subscribeVfsEvents(handler)`：
     - Tauri 环境使用 `@tauri-apps/api/event` 的 `listen<VfsEvent>('vfs-event', ...)`；
     - 纯浏览器无头模式自动连接 `ws(s)://<host>/api/v1/events`（带 1s → 2s → 5s 指数退避断线重连）。
3. **前端全局 UX 升级**：
   - **`App.tsx`**：
     - 顶层持有活跃传输列表与拦截引导横幅状态；
     - 侧边栏「传输与缓存」展示实时活跃任务数徽标与汇总速率（如 `↑ 24.6 MB/s`）；
     - 顶部渲染 `UploadRejected` 引导提示条与 `ExternalUploadRequested` 目标目录确认弹窗。
   - **`TransfersCachePage.tsx`**：
     - 自动实时更新进度条、百分比、已传/总字节、实时速率（`MB/s`）、预计剩余时间（`剩余 01:12`）、阶段中文标签（`计算哈希` / `⚡ 秒传校验` / `上传中 (分片 4/12)` / `合并入库` / `⚡ 极速秒传`）、介质徽标（`内存直传 · 0落盘` / `原文件流式 · 0落盘`）；
     - 支持一键暂停/恢复/取消（对挂载盘内存直传任务同样生效）。
   - **`BrowserPage.tsx`**：
     - 工具栏新增「上传文件」「上传文件夹」「粘贴上传 (`Cmd+V`)」按钮；
     - 全页面支持 Tauri 原生拖放覆盖层；
     - 监听 `VfsEvent::FileMutated`，当前目录有文件上传完成后自动局部刷新列表。
   - **`SettingsPage.tsx`**：
     - 全局设置区新增：挂载盘内存单文件上限（MiB）、挂载盘总内存缓冲池上限（MiB）；
     - 新增「访达右键集成」卡片：显示 Quick Action 安装状态、一键安装/卸载按钮、默认目标云盘/目录配置、以及「直接静默上传 / 弹窗确认目录」切换开关。

---

## 4. 新增与变更接口清单

### 4.1 REST API（`crates/gateway/src/api.rs`）

| 方法与路径 | 安全要求 | 用途 |
| :--- | :--- | :--- |
| `POST /api/v1/transfers/upload-paths` | 需 `X-CloudDrive-Token` + 同源 | 批量提交本机文件/文件夹路径进行零落盘流式上传 |
| `POST /api/v1/transfers/upload-stream` | 同源 | Web 无头模式单文件流式内存直传（超单文件上限返回 413） |
| `GET /api/v1/integrations/finder-quick-action` | 同源 | 查询 macOS 访达 Quick Action 安装状态与默认目标 |
| `POST /api/v1/integrations/finder-quick-action/install` | 同源 | 一键安装/更新 `~/Library/Services/上传到 CloudDrive RS.workflow` 并刷新 `pbs` |
| `DELETE /api/v1/integrations/finder-quick-action` | 同源 | 一键卸载访达 Quick Action 并刷新 `pbs` |
| `POST /api/v1/integrations/finder-intake` | 需 `X-CloudDrive-Token` | 访达右键菜单专用接收入口（按设置走默认目录直传或唤起窗口选目录） |

### 4.2 Tauri IPC 命令（`apps/desktop/src-tauri/src/lib.rs`）

- `upload_local_paths(mount_id: String, parent_path: String, local_paths: Vec<String>) -> BatchUploadSummary`
- `read_clipboard_file_paths() -> Vec<String>`
- `get_finder_quick_action_status() -> FinderQuickActionStatus`
- `install_finder_quick_action() -> FinderQuickActionStatus`
- `uninstall_finder_quick_action() -> FinderQuickActionStatus`

### 4.3 事件模型扩展（`VfsEvent`）

- 现有 `TransferUpdated { task: TransferTask }`（携带全新 `stage` / `source_mode` / `speed_bps` / `eta_secs` / `part_index` / `part_total` / `rapid_uploaded`）
- 新增 `UploadRejected { mount_id, parent_path, file_name, observed_bytes, limit_bytes, reason }`
- 新增 `ExternalUploadRequested { local_paths: Vec<String> }`

---

## 5. 涉及改动文件矩阵

| 模块 | 文件路径 | 核心改动 |
| :--- | :--- | :--- |
| 核心模型与错误 | `crates/vfs-core/src/error.rs`、`model.rs`、`provider.rs`、`lib.rs` | `PayloadTooLarge`、`UploadPayload`、`MemoryPoolGuard`、`FileHashes`、`UploadContext`、`TransferStage`、`TransferSourceMode`、新配置项与事件 |
| 中间件与引擎 | `crates/vfs-core/src/middleware.rs`、`upload_queue.rs`、`engine.rs` | 透传 `upload_payload`；消除 Stage 1/2 重复算哈希；`live_tasks` + EWMA 速率/ETA + SQLite 节流；目录递归入队 `enqueue_upload_paths` |
| 存储驱动 | `crates/providers/quark/src/upload.rs`、`lib.rs`、`crates/providers/local/src/lib.rs` | 64 KiB `ProgressCountingStream` + 显式 `Content-Length`；内存零拷贝切片上传；哈希阶段实时进度；复用预计算哈希；取消立即断流 |
| 挂载暂存与协议 | `crates/mount/src/staging.rs`、`fuse.rs`、`nfs.rs`、`crates/gateway/src/webdav.rs` | 改造为纯内存 `MemoryStagingStore` + 顺序写增量哈希 + 双红线拒收（`EFBIG` / `NFS3ERR_FBIG` / 413）+ 5 秒去重广播 `UploadRejected` |
| 网关与右键集成 | `crates/gateway/src/api.rs`、`crates/gateway/src/lib.rs`、新增 `finder_action.rs` | 新增上传/集成路由、`0600` `local_token` 防 CSRF、macOS `.workflow` 生成/卸载与 `pbs -update` |
| 桌面端壳层 | `apps/desktop/src-tauri/Cargo.toml`、`tauri.conf.json`、`capabilities/default.json`、`src/lib.rs` | 接入 `tauri-plugin-dialog`；转发 `VfsEvent` 至前端；macOS 通知与窗口唤起；剪贴板路径读取与新 IPC 命令 |
| 前端界面 | `apps/desktop/web/src/lib/{types.ts,api.ts,events.ts}`、`App.tsx`、`BrowserPage.tsx`、`TransfersCachePage.tsx`、`SettingsPage.tsx` | 全局实时事件订阅、侧边栏速率徽标、超限引导条、原生拖放/粘贴/选文件、丝滑进度卡片、访达右键一键安装与阈值设置 |

---

## 6. 分阶段实施路线图与验证计划

### 6.1 分期实施顺序（可一次性全量交付，也可分期验收）

1. **Phase 1（核心引擎、64 KiB 字节级进度与内存直传底座）**
   - 完成 `UploadPayload`、`UploadContext`、`TransferStage` / `SpeedEstimator`、`QuarkProvider` 64 KiB 流式上传体（显式 `Content-Length` + 复用 Stage 1 哈希 + 毫秒级取消）与 `LocalProvider` 适配。
2. **Phase 2（挂载盘纯内存暂存 + 超限拦截引导）**
   - 完成 `MemoryStagingStore`（RAII 配额 + 顺序增量哈希 + 双红线拒收 `EFBIG` / `NFS3ERR_FBIG` / 413 + 5 秒去重 `UploadRejected`）与 WebDAV 内存直传改造。
3. **Phase 3（软件内原生拖放、剪贴板粘贴、递归目录上传与访达右键集成）**
   - 完成 `enqueue_upload_paths`、`local_token` 防 CSRF、macOS Quick Action `.workflow` 一键安装/卸载、Tauri `read_clipboard_file_paths` 与 `tauri-plugin-dialog`。
4. **Phase 4（双端实时事件推送、前端全套交互升级与全量实机验证）**
   - 完成 Tauri Event + WebSocket 统一订阅、全局进度/引导条、文件浏览器拖放/粘贴/按钮、传输中心丝滑进度与设置页集成开关。

### 6.2 风险与缓解措施

| 风险点 | 影响 | 缓解策略 |
| :--- | :--- | :--- |
| 阿里云 OSS 拒收 chunked 编码导致分片 PUT 失败 | 上传报 411/403 | 对 `Body::wrap_stream` 强制显式设置 `Content-Length: part_len`，并用 mock OSS 服务器在单测中强制断言 `Content-Length` 存在且值精确 |
| 高频 64 KiB 进度回调频繁写 SQLite 导致卡顿或锁冲突 | 上传吞吐下降或数据库忙 | 内存 `live_tasks` + EventBus 按 150ms 节流推送；SQLite 仅在阶段/状态变化或间隔 ≥ 2s 落盘 |
| 挂载写入任务异常或取消导致内存池配额永久扣死 | 后续所有挂载写入被误判超限 | 使用 RAII `MemoryPoolGuard` 绑定到 `UploadPayload::Memory` 与 `StagedEntry`，任何路径 Drop 必精确归还原子计数 |
| 恶意网页利用 `127.0.0.1:19798` 发起 CSRF 盗传本地文件 | 本地隐私泄露风险 | 本地路径接口强制校验 `0600` 权限随机 `X-CloudDrive-Token` + 禁止跨域 Origin |
| 访达对超大文件拦截后连续重试多次 `write` 弹出通知风暴 | 用户体验差 | `MemoryStagingStore` 对 `(mount_id, virtual_path)` 置 `rejected` 并按 5 秒去重广播 `UploadRejected` |

### 6.3 验收标准与测试清单

- **单元测试（`cargo test --workspace`）**：
  1. `MemoryStagingStore`：顺序写纯内存直传（0 临时文件 + 预计算哈希准确 + 上传完配额归零）；单文件超限与总池超限均准确返回 `PayloadTooLarge`、释放内存并仅广播一次 `UploadRejected`；
  2. `QuarkProvider`：64 KiB 流式上传体携带精确 `Content-Length`、单分片内触发多次递进进度回调、取消令牌在分片中途立即中断上传、Stage 1 哈希复用不重复读取文件；
  3. `UploadQueue`：目录递归展开跳过隐藏垃圾与忽略后缀、实时速率与 ETA 计算、挂载写入与手动上传均支持取消；
  4. `Gateway`：无 `X-CloudDrive-Token` 访问 `/api/v1/transfers/upload-paths` 返回 `401/403`，携带正确 Token 放行；Quick Action `.workflow` 生成的 `Info.plist` / `document.wflow` 合法可执行。
- **实机验证（macOS）**：
  1. **macFUSE 挂载盘实测**：写入小文件（如 5 MiB）全程无 `<data_dir>/staging` 文件创建并秒传/直传成功；写入超限文件（如 300 MiB）访达立即中止、无残余文件、macOS 通知与前端引导条弹出；
  2. **软件内拖放 + 剪贴板粘贴实测**：大文件/文件夹拖入窗口或 `Cmd+V` 粘贴，传输中心无需手动刷新即可看到实时进度条、`MB/s`、ETA、阶段切换及 `原文件流式 · 0落盘` 标签；
  3. **访达右键菜单实测**：一键安装后在访达右键「快速操作 → 上传到 CloudDrive RS」，验证多选文件与文件夹正常触发流式上传并实时反馈进度。
