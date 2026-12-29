<div align="center">

<img src="apps/desktop/src-tauri/icons/icon.png" width="112" height="112" alt="SkyDock Logo" />

# SkyDock

**高性能个人云盘本地磁盘挂载、物理双池流式缓存与零落盘传输套件**

基于 **Rust 核心引擎 + Tauri v2 微内核桌面端 + 无头单二进制守护进程** 构建，专为 macOS 桌面体验与 Infuse / Apple TV 4K 影视库加速深度打磨。

[![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Tauri](https://img.shields.io/badge/Tauri-v2-24C8DB?logo=tauri&logoColor=white)](https://v2.tauri.app/)
[![React](https://img.shields.io/badge/React-19-61DAFB?logo=react&logoColor=black)](https://react.dev/)
[![Platform](https://img.shields.io/badge/macOS-Desktop%20%7C%20Linux%20Daemon-000000?logo=apple&logoColor=white)](#快速开始)
[![License: MIT](https://img.shields.io/badge/License-MIT-22c55e.svg)](LICENSE)

[核心特性](#核心特性) · [界面与运行形态](#界面与运行形态) · [挂载方案对比](#本地挂载与共享方案对比) · [双池缓存架构](#核心架构与物理双池缓存) · [快速开始](#快速开始) · [设计文档](#深度设计文档)

</div>

---

## 为什么做 SkyDock？

日常把个人云盘（尤其是夸克网盘）当作本地磁盘和 4K 影音库使用时，往往会遇到四个顽固痛点：

- **直接看云盘 4K 原盘容易卡顿、拖拽慢**：传统简单代理缺乏分块对齐、请求去重与自适应预读，拖动进度条或播放器频繁探针极易触发限流。
- **Infuse / 播放器扫库慢、易风控、看完电影海报缓存被冲掉**：海量小文件（海报 / NFO / 字幕）和 4K 正片共用一个缓存池，看几部电影就把热数据全部挤出；每次扫库重复请求网盘 API。
- **传统桌面端常驻后台吃内存**：为了维持后台挂载与同步，常驻 WebView / Electron 往往吃掉数百 MB 内存。
- **上传大文件先写临时盘、反复落盘伤 SSD**：传统客户端挂载写入大文件时反复在本地落地副本，且进度不透明。

**SkyDock** 从底层 Rust 虚拟文件系统（VFS）出发，将 **本地多协议磁盘挂载、物理双池隔离缓存、零落盘流式直传与纯后台微内核** 融为一体，让云盘真正像一块原生高速本地盘一样安静、顺滑地运行。

---

## 核心特性

### 1. 多方案本地磁盘挂载与局域网共享
- **NFSv3 免驱动挂载**：内置用户态 NFSv3 服务（`nfsserve`），macOS 开箱即挂，**无需安装任何内核扩展或第三方驱动**。
- **macFUSE 原生本地磁盘**：原生支持自定义卷显示名、状态句柄复用及 `allow_other` 选项，挂载后可直接通过 macOS 系统 **SMB 文件共享** 输出给局域网电视与播放器。
- **局域网只读 NFSv3 共享网关**：支持 2049 端口热启停，将云盘以只读 NFSv3 暴露给局域网内的 Apple TV / Infuse / Linux 设备，零中转开销。
- **WebDAV 网关 & 本地挂载**：内置稳定 ETag（`fid + size + mtime`）、目录 `PROPFIND` 单飞合并与流式句柄复用，同时支持直接挂载为本机目录。
- **macOS 访达防噪保护**：默认自动拦截 `.DS_Store`、`._*`、`.Spotlight-V100` 等系统垃圾文件，杜绝无谓云端写入与报错。

### 2. 物理双池分层缓存与 Infuse 影视库加速
- **`L1` 内存与元数据双层加速**：`moka` 内存缓存 + SQLite WAL 持久化元数据，重启无需重新扫描云盘目录；支持按目录设置 `TTL = 0`（永不按时间过期），配合单盘独立 L1 内存块池与 `Singleflight` 并发去重。
- **`L2-Hot` 媒体热区持久池（`hot/`）**：独立物理目录与配额，永久保护海报 / NFO / 字幕小文件以及 4K 视频首部 4 MiB + 尾部 2 MiB 起播索引，**绝不会被 4K 正片流或空闲过期清理挤出**。
- **`L2-Stream` 正片滑动池（`stream/`）**：自适应读长三态攀升（`256 KiB → 1 MiB → 4 MiB`），客户端中断或空闲 2 秒立即切断上游回源；支持 `LRU / 最大优先 / 最小优先` 淘汰、按扩展名/文件大小过滤、**自定义磁盘缓存目录热切换**以及“仅清正片、完整保留热区”。
- **`LibraryWarmer` 影视库后台预热引擎**：支持按目录配置手动或定时（6 小时 / 每天 / 每周）增量预热；内置夸克原生 **30 `fid` 批量解链**（API 请求减少 95%+）；检测到前台活跃观影流时自动让路暂停（`YieldedForPlayback`），零带宽干扰。

### 3. 自动缓存清理与远端删除自愈
- **全自动运维护栏**：调小磁盘配额或将正片池设为 `0` 时即时生效并释放磁盘空间；启动自动清扫孤儿 `.chunk`（严禁触碰用户非 `.chunk` 文件）与崩溃遗留 `spool/copy_*.tmp`；支持可配置的正片池空闲天数自动过期（不碰 `L2-Hot`）与终态传输历史定期裁剪。
- **远端删除差异收敛**：目录刷新时精准比对快照，自动清理云端已删除或被覆盖文件的元数据与磁盘分块，同时安全保护**同目录重命名**与**跨目录移动**，绝不误删有效缓存。
- **被动 404 / `NotFound` 即时自愈**：CDN 返回 404 时先强制重刷直链校验，确认云端文件缺失后立即自愈清理该节点的 `L1 / L2` 缓存与元数据，并同步推送状态更新。

### 4. 零落盘流式上传与 macOS 访达深度集成
- **全链路 0 本地临时落盘**：软件内原生拖放、文件选择与 `⌘V` 剪贴板粘贴均直接从源文件流式读取计算秒传哈希并直传云端 OSS，无需二次拷贝落盘。
- **挂载盘内存优先直传 + 红线拦截**：在访达挂载盘中直接写入文件时优先走可控内存缓冲池；超大文件触发可配置的防写盘红线并友好引导改用软件/右键零落盘直传。
- **macOS 访达右键快捷操作**：一键安装系统 Quick Action（`上传到 SkyDock`），支持“静默直传默认目录”或“唤起窗口选择目标目录”两种模式。
- **统一字节级实时进度**：无论任何来源的上传/下载/跨云复制任务，均接入 `64 KiB` 级实时进度、速率（MB/s）、剩余时间与实时事件推送。

### 5. 纯后台微内核与菜单栏实时网速
- **关闭窗口即销毁 WebView**：主窗口关闭后立即释放前端渲染进程，后台仅保留 **1 个轻量 Rust 核心进程（空闲 ~20–35 MB）** 持续守护所有本地磁盘、缓存池与传输任务，内存直降 ~85%。
- **原生菜单栏控制与实时速率**：采用 macOS 单色 Template 图标自适应明暗壁纸；支持**独立开关顶部菜单栏实时上行 / 下行网速显示**；支持菜单栏一键启停挂载盘与控制传输。
- **可选彻底隐身单进程 & 开机自启**：可一键隐藏菜单栏图标进入零视觉打扰的纯后台隐身态，需要操作时直接打开 SkyDock 应用即可瞬时唤起窗口；内置 `LaunchAgent` 开机自启管理。

### 6. 夸克网盘原生驱动 & 统一开放网关
- **夸克手机扫码登录**：无需手动抓包提取 Cookie，内置扫码登录流程与 `__puus` Cookie 自动续期保活（同时保留手动更新 Cookie 入口）。
- **多协议统一输出**：内置 `REST API`、WebSocket 实时事件流、WebDAV（`/dav/`）、HTTP Range 流式代理（`/stream/`）以及强类型 `gRPC` 接口（`proto/vfs.proto`）。

---

## 界面与运行形态

### 桌面端工作台概览（浅色 macOS 原生风格）
> 集成在线云盘与本地磁盘状态、分块缓存命中率、实时上下行吞吐曲线、物理双池磁盘缓存可视化以及零落盘流式上传进度。

![SkyDock 桌面端工作台概览](docs/assets/skydock-hero-showcase.png)

### 纯后台微内核模式与菜单栏实时网速
> 窗口用完即焚、零 WebView 常驻；顶部菜单栏按需显示实时上下行速率并快速操控挂载盘，亦可一键彻底隐身。

![SkyDock 纯后台微内核与菜单栏形态](docs/assets/skydock-microkernel-menubar.jpg)

---

## 本地挂载与共享方案对比

SkyDock 提供多种本地挂载与局域网输出方式，可按宿主机环境与播放设备自由组合：

| 方案 | 驱动 / 依赖 | 读写能力 | Infuse / Apple TV / SMB 适配 | 推荐场景 |
| :--- | :--- | :--- | :--- | :--- |
| **NFSv3 本地挂载** | **免驱动**（内置 `nfsserve`） | 只读 / 可读写 | 本机访达与本地播放器直接访问 | **macOS 首选零配置本地目录挂载** |
| **macFUSE 本地磁盘** | 需安装 [macFUSE](https://osxfuse.github.io/) | 只读 / 可读写 | 原生磁盘卷名 + `allow_other` 支持系统 **SMB 共享** | 需要自定义卷标、系统 SMB 共享给局域网电视 / 盒子 |
| **局域网只读 NFSv3** | **免驱动**（内置 2049 端口） | 只读保护 | **Apple TV / Infuse / Kodi 局域网直连** | 家庭局域网多端直接扫库看 4K，无需本机再开 SMB |
| **WebDAV 网关 / 挂载** | **免驱动**（`/dav/`） | 完整 WebDAV | **Infuse / VidHub 原生接入**（稳定 ETag + 目录单飞） | 跨设备播放器直连、系统 `⌘K` 连接或本机 `mount_webdav` |

---

## 核心架构与物理双池缓存

![SkyDock 物理双池分层缓存与 Infuse 影视库加速全景架构](docs/assets/skydock-cache-architecture.png)

### 分层架构数据流

```mermaid
flowchart LR
    subgraph Clients["客户端与访问入口"]
        Finder["macOS 访达 / SMB 共享"]
        Infuse["Infuse / Apple TV / VidHub"]
        DesktopUI["SkyDock 桌面窗口 (按需唤起)"]
    end

    subgraph Access["协议网关与本地挂载层 (gateway / mount)"]
        Mount["NFSv3 / macFUSE / 局域网只读 NFSv3"]
        WebDAV["WebDAV 网关 (/dav/) & HTTP 流式代理"]
        API["REST API / WebSocket / gRPC / 访达右键"]
    end

    subgraph Core["VFS 核心引擎 (vfs-core)"]
        Meta["双层 MetaCache (Moka L1 + SQLite WAL)"]
        L1["单盘独立 L1 内存块池 + Singleflight 去重"]
        Hot["L2-Hot 媒体热区持久池 (hot/)"]
        Stream["L2-Stream 正片滑动池 (stream/)"]
        Warmer["LibraryWarmer 预热 & 远端删除自愈"]
        Upload["零落盘流式上传队列 (64 KiB 进度)"]
    end

    subgraph Providers["存储驱动插件层 (providers/*)"]
        Quark["夸克网盘原生驱动 (扫码 / 30 批量解链 / 秒传)"]
        Local["本地目录驱动"]
        WebDAVUp["WebDAV / OpenList 桥接 (骨架)"]
    end

    Finder --> Mount
    Infuse --> WebDAV
    Infuse --> Mount
    DesktopUI --> API

    Mount --> Core
    WebDAV --> Core
    API --> Core

    L1 --> Hot
    L1 --> Stream
    Meta -. "差异收敛 / 404 自愈" .-> Hot
    Meta -. "差异收敛 / 404 自愈" .-> Stream
    Warmer --> Meta
    Warmer --> Hot

    Core --> Quark
    Core --> Local
    Core --> WebDAVUp
```

---

## 快速开始

### 环境准备

- **Rust**：最新稳定版（Edition 2021），需安装 `cargo`
- **Node.js & pnpm**：Node.js ≥ 20 与 `pnpm`（用于构建桌面端前端界面）
- **macOS 本地挂载依赖**：
  - `NFSv3`、`局域网只读 NFSv3` 与 `WebDAV` 均**完全免驱动**
  - 若需使用 `macFUSE` 挂载及系统 SMB 共享，请先安装 [macFUSE](https://osxfuse.github.io/)
- **无需本机安装 `protoc`**：项目通过 `protoc-bin-vendored` 自动编译 `proto/vfs.proto`

### 方式一：运行 Tauri v2 桌面端（推荐 · macOS）

```bash
# 1. 安装前端依赖并构建静态产物
cd apps/desktop/web
pnpm install
pnpm build

# 2. 启动 Tauri v2 开发模式（将自动拉起 Vite 与 Rust 微内核）
pnpm tauri dev

# 3. 打包 macOS 生产安装包（.app / .dmg）
pnpm tauri build
```

> **提示**：桌面端首次启动后可在「网盘与挂载」中直接通过 **夸克手机扫码** 添加云盘，并在「缓存与设置」中开启开机自启、自定义磁盘缓存目录、菜单栏实时上下行速率显示以及一键安装访达右键菜单。

### 方式二：运行无头守护进程 `clouddrive-daemon`（NAS / Linux / 命令行）

无头模式通过 `rust-embed` 内嵌完整 Web 控制台与全部协议网关，单二进制即可运行：

```bash
# 确保前端静态产物已构建（apps/desktop/web/dist）
cd apps/desktop/web && pnpm install && pnpm build && cd ../../..

# 启动无头守护进程（支持命令行直接挂载本地目录）
cargo run -p clouddrive-daemon -- \
  --bind 127.0.0.1:19798 \
  --grpc-bind 127.0.0.1:19799 \
  --data-dir ./.clouddrive-data \
  --demo-local-dir /path/to/local/folder
```

启动后即可访问以下统一服务入口：

| 服务 | 默认地址 | 说明 |
| :--- | :--- | :--- |
| Web 控制台 | `http://127.0.0.1:19798/` | 内嵌前端管理界面 |
| REST API / 状态 | `http://127.0.0.1:19798/api/v1/status` | 引擎状态、挂载、传输、缓存与预热管理 |
| WebDAV 网关 | `http://127.0.0.1:19798/dav/` | 供 Infuse / VidHub / 访达 `⌘K` 直接接入 |
| HTTP 流式代理 | `http://127.0.0.1:19798/stream/{mount_id}/{path}` | 支持 Range 拖拽的流式播放直链 |
| gRPC 接口 | `127.0.0.1:19799` | 强类型控制与数据流协议（`proto/vfs.proto`） |

<details>
<summary>查看 <code>clouddrive-daemon</code> 全部常用命令行参数与环境变量</summary>

| 参数 | 环境变量 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `--bind` | `CLOUDDRIVE_BIND` | `127.0.0.1:19798` | HTTP 控制台、API、流式代理与 WebDAV 监听地址 |
| `--grpc-bind` | `CLOUDDRIVE_GRPC_BIND` | `127.0.0.1:19799` | gRPC 监听地址 |
| `--data-dir` | `CLOUDDRIVE_DATA_DIR` | `./.clouddrive-data` | SQLite 数据库与默认缓存存储目录 |
| `--os-mount-dir` | `CLOUDDRIVE_OS_MOUNT_DIR` | 无 | 启动时自动将云盘挂载至本机真实目录（如 `~/QuarkDrive`） |
| `--os-mount-backend` | `CLOUDDRIVE_OS_MOUNT_BACKEND` | `nfs` | 本地挂载后端：`nfs` \| `fuse` \| `webdav` |
| `--os-mount-source` | `CLOUDDRIVE_OS_MOUNT_SOURCE` | 全部聚合根 | 指定待挂载的虚拟根路径（如 `/quark`） |
| `--os-mount-rw` | — | `false` | 开启本地目录读写模式（默认只读保护） |
| `--demo-local-dir` | `CLOUDDRIVE_DEMO_LOCAL_DIR` | 无 | 自动挂载一个本地目录作为演示存储源 |
| `--auth-token` | `CLOUDDRIVE_AUTH_TOKEN` | 无 | 非回环地址暴露网关时强烈建议配置的 Bearer 鉴权令牌 |

</details>

### 编译校验与单元测试

```bash
cargo check --workspace --all-targets
cargo test --workspace
```

---

## Infuse / 4K 影视库极速体验推荐配置

1. **扫码接入夸克网盘**：打开 SkyDock →「网盘与挂载」→「添加云盘」→ 使用夸克手机端扫码完成授权（自动启用 Cookie 续期保活）。
2. **开启影视目录预热与热区锁定**：进入「文件空间」找到影视根目录，点击 **「影视预热」**：
   - 模式选择 **`MediaHot`（目录树 + 海报/NFO/字幕 + 视频首尾索引）**
   - 勾选 **`TTL = 0` 锁定目录元数据**，并按需配置定时增量预热（如每天自动补齐新剧集）
   - 在「缓存与设置」中为 `L2-Hot` 预留 `2–4 GiB` 独立空间（可指定外接 SSD 目录）
3. **接入播放器**：
   - **Infuse（macOS / iOS / Apple TV）**：直接添加 SkyDock 的 WebDAV 地址 `http://<局域网IP>:19798/dav/`，或在「网盘与挂载」中一键开启 **局域网只读 NFSv3** 直连；
   - **macOS 访达 / SMB 共享**：使用 `macFUSE` 挂载并勾选 `允许其他用户与 SMB 共享`，随后在系统设置中共享该挂载目录。

---

## 项目结构

项目采用 Cargo Workspace 分层解耦，核心逻辑完全零 UI 依赖，桌面端与无头守护进程共享同一套 Rust VFS 引擎与网关层：

```text
clouddrive-rs/
├── apps/
│   ├── desktop/
│   │   ├── src-tauri/          # Tauri v2 微内核桌面外壳（托盘实时网速、窗口用完即焚、单实例锁、LaunchAgent）
│   │   └── web/                # React 19 + Vite + TypeScript + Tailwind CSS v4 管理工作台
│   └── daemon/                 # 无头单二进制守护进程（内嵌前端产物，适合 NAS / Linux / 命令行）
├── crates/
│   ├── vfs-core/               # 虚拟文件系统核心引擎（MetaCache、双池 ChunkCache、LibraryWarmer、零落盘上传队列、自愈清理）
│   ├── mount/                  # 多后端 OS 挂载管理器（NFSv3、macFUSE、WebDAV 挂载、局域网只读 NFSv3、内存写暂存与防噪过滤）
│   ├── gateway/                # 统一协议网关（Axum REST / WS、WebDAV、HTTP Range 流式代理、gRPC、访达 Quick Action）
│   └── providers/
│       ├── quark/              # 夸克网盘原生驱动（扫码登录、Cookie 自动续期、30 批量解链、秒传与 OSS 分片直传）
│       ├── local/              # 本地目录驱动
│       └── webdav/             # 通用 WebDAV / OpenList 桥接驱动骨架
├── proto/
│   └── vfs.proto               # gRPC 强类型协议定义
└── docs/                       # 架构规划与模块设计文档
```

---

## 深度设计文档

> 以下文档完整记录了 SkyDock 关键子系统的演进思路、协议分析与架构取舍：

| 文档 | 核心主题 |
| :--- | :--- |
| [夸克驱动与多后端本地挂载设计](docs/quark_local_mount_design.md) | 夸克接口逆向与防风控、NFSv3 / macFUSE / WebDAV 三套本地挂载方案实现细节 |
| [完美分层缓存与 Infuse 影视库加速设计](docs/perfect_cache_design.md) | `L2-Hot` / `L2-Stream` 物理双池隔离、`LibraryWarmer` 预热引擎与多协议加速闭环 |
| [零落盘上传体系与实时进度设计](docs/upload_architecture_design.md) | 挂载盘内存优先直传、软件内拖放/粘贴流式上传、访达右键快捷操作与 64 KiB 进度推送 |
| [纯后台微内核与菜单栏模式设计](docs/microkernel_menubar_design.md) | 零 WebView 常驻、窗口用完即焚、可选隐藏托盘彻底隐身与开机自启架构 |
| [性能优化与高阶能力设计](docs/performance_optimization_design.md) | 自适应读长、Singleflight 合并、显式预读提示、目录级缓存规则与背压保护 |
| [客户端全栈能力与 UI 交互重构设计](docs/ui_redesign_plan.md) | 枚举优先配置体系、五大核心页面交互闭环与桌面视觉规范 |

---

## 当前支持矩阵与 Roadmap

| 模块 / 能力 | 状态 | 说明 |
| :--- | :---: | :--- |
| 夸克网盘原生驱动（扫码 / 续期 / 批量解链 / 秒传 / 分片直传） | ✅ 已就绪 | 主力生产级支持 |
| 本地目录聚合驱动（`local`） | ✅ 已就绪 | 统一纳入 WebDAV / NFS / 缓存管线 |
| 本地磁盘挂载（NFSv3 / macFUSE / WebDAV）与局域网只读 NFSv3 | ✅ 已就绪 | macOS 全链路验证通过 |
| 物理双池缓存、自定义缓存目录、Infuse 预热与远端删除自愈 | ✅ 已就绪 | 完整自动化测试覆盖 |
| 零落盘上传、访达右键快捷操作、后台微内核与菜单栏实时速率 | ✅ 已就绪 | 桌面端闭环可用 |
| 通用上游 WebDAV / OpenList 桥接驱动网络层 | 🗓️ 规划中 | 驱动骨架与配置模型已预留 |
| ChaCha20 流式透明加密完整加解密管线 | 🗓️ 规划中 | 中间件配置与算法依赖已预留 |
| Windows WinFsp 挂载 & macOS 原生 FileProvider Extension | 🗓️ 规划中 | Cargo feature 与 gRPC 协议已预留 |

---

## 开源协议与免责声明

- 本项目基于 [MIT License](LICENSE) 开源。
- SkyDock 仅作为个人数据管理、本地磁盘挂载与网络流式传输技术研究工具提供，请遵守各云存储服务商的用户协议及相关法律法规合理使用。
