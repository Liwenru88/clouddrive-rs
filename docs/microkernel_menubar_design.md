# CloudDrive RS 后台微内核运行模式（Microkernel Background Mode）规划设计文档

> **文档状态**：规划设计稿（v2 · 已按用户反馈精简为纯桌面窗口用完即焚 + 可选隐藏菜单栏彻底隐身模式）  
> **适用范围**：`apps/desktop/src-tauri`、`crates/gateway`、`crates/vfs-core`、`apps/desktop/web`  
> **核心目标**：实现**“后台仅保留 1 个纯 Rust 核心服务进程、零页面进程常驻、顶部菜单栏可显示亦可彻底隐藏；需要界面时直接打开程序拉起窗口，关掉窗口即真销毁回收内存”**。

---

## 0. 概述与核心设计原则

基于当前全栈架构与用户明确的产品形态要求，确立 4 条极简原则：

1. **纯净微内核，无需 Web SPA**：桌面端微内核不冗余挂载浏览器 Web 页面，也无需切去浏览器配置——需要界面时直接打开程序窗口（完整保留 Tauri 原生大文件零落盘拖放、`⌘V` 粘贴、原生文件选择器与访达右键 `AskWindow`），用完关闭窗口立即**彻底销毁 `WKWebView`**，释放全部前端渲染进程（`Web Content` / `WebKit.Networking` / `GPU`）。
2. **后台仅留 1 个纯 Rust 服务进程**：冷启不创建窗口、不占 Dock（`ActivationPolicy::Accessory`），后台仅运行 1 个纯 Rust 核心进程（`VfsEngine` + `LocalMountManager` + 本地回环网关），空闲常驻内存从 **~180–280 MB** 骤降至 **~18–30 MB**，活动监视器 **0 页面渲染进程**。
3. **菜单栏可显示、也可一键彻底隐藏（三态自由切换）**：
   - **形态 1 · 菜单栏常驻（默认）**：顶部菜单栏展示 macOS 原生单色 Template 图标 + 实时速率角标（`↑ 38.4M`），常用磁盘打开/切换读写/挂载卸载、传输暂停与限速、清缓存一步闭环；
   - **形态 2 · 彻底隐身模式（隐藏菜单栏图标）**：支持在菜单栏或设置页一键关闭菜单栏图标；关闭后 **无窗口 + 无 Dock + 无菜单栏图标**，系统界面 0 视觉打扰，后台仅静默运行 1 个纯 Rust 服务进程；
   - **形态 3 · 按需打开程序窗口（用完即焚）**：无论菜单栏显示还是彻底隐藏，只要像平时一样在访达/应用程序/Spotlight 直接打开 `CloudDrive RS`，单实例互斥机制即自动通知后台主进程瞬间拉起原生程序窗口；关闭窗口后自动回到形态 1 或形态 2。
4. **全隐藏状态下同样操作闭环**：当菜单栏图标隐藏时，程序窗口侧边栏底部及设置页提供 **「恢复显示菜单栏图标」** 与 **「彻底退出后台服务（安全卸载全部磁盘）」** 按钮（同时支持 `⌘Q` 显式退出），绝不会出现隐藏托盘后无法安全退出后台进程的死胡同。

![CloudDrive RS 后台微内核运行模式（可隐藏菜单栏 + 窗口用完即焚）](./images/microkernel_menubar_preview.png)

---

## 1. 现状诊断（基于源码证据）

| 现有瓶颈 | 源码位置 | 当前行为 | 本次改造动作 |
|---|---|---|---|
| **1. 启动即拉起页面进程** | [tauri.conf.json](../apps/desktop/src-tauri/tauri.conf.json#L14-L24) | 静态声明了 `main` 窗口 | 改为 `"windows": []`，由 Rust 后端按需用 `WebviewWindowBuilder` 懒创建 |
| **2. 关闭窗口只是假隐藏** | [lib.rs](../apps/desktop/src-tauri/src/lib.rs#L698-L703) | `CloseRequested` 执行 `window.hide()` + `api.prevent_close()` | 微内核模式下不再拦截关闭，允许真销毁 `WKWebView`；由 `RunEvent::ExitRequested` 拦截非显式退出保活后台 |
| **3. 托盘不可隐藏且过于简陋** | [lib.rs](../apps/desktop/src-tauri/src/lib.rs#L662-L694) | 仅 2 项静态菜单 + 彩色图标，无显隐切换 | 升级为 macOS 单色 Template 动态菜单栏，支持实时速率显示与 `show_tray_icon` 动态显隐 |
| **4. 无窗口时事件丢失与冷启竞态** | [lib.rs](../apps/desktop/src-tauri/src/lib.rs#L630-L654) | 依赖已存在的 `main` 窗口接收 `vfs-event` | 引入内核级 `PendingUiBridge` 缓冲队列 + macOS 原生通知，懒建窗首帧消费不丢任何事件 |
| **5. 再次打开程序会撞端口崩溃** | [lib.rs](../apps/desktop/src-tauri/src/lib.rs#L583-L618) | 无单实例锁，重复打开会抢占 `127.0.0.1:19798` | 引入 Unix `flock` 单实例锁 + 回环 `/api/v1/runtime/open-console` 转发，二次打开程序直接唤醒主进程建窗 |
| **6. 无开机后台自启与全路径卸载守卫** | [lib.rs](../apps/desktop/src-tauri/src/lib.rs#L680-L686) | 仅点托盘「退出」才会 `unmount_all()` | 增加 LaunchAgent (`--background`) 一键管理 + `SIGTERM`/`SIGINT`/应用退出统一 5s 卸载守卫 |

---

## 2. 核心架构与详细设计

### 2.1 进程与模块分层架构

```mermaid
flowchart TB
    subgraph OS["macOS 操作系统入口"]
        AppLaunch["访达 / Spotlight 打开程序\n(全隐藏时也能随时唤起窗口)"]
        MenuBar["顶部菜单栏 StatusItem (可选隐藏)\n单色 Template 图标 + 实时速率"]
        Finder["访达 Finder\n本地磁盘卷 + 右键 Quick Action"]
        Launchd["launchd 开机自启\n~/Library/LaunchAgents/*.plist"]
    end

    subgraph Kernel["CloudDrive RS 纯 Rust 微内核单进程（常驻 ~18–30 MB）"]
        Lock["SingleInstance 锁\ninstance.lock (flock) + 跨实例唤起"]
        TrayCtrl["DynamicTrayController\n支持动态显示/隐藏 + 防抖刷新"]
        Pending["PendingUiBridge\n无窗口事件缓冲 + macOS 原生通知"]
        Engine["VfsEngine 核心引擎\n夸克驱动 / L1+L2 缓存 / 两阶段上传"]
        Mounts["LocalMountManager\nNFSv3 / macFUSE / WebDAV 挂载"]
        Gateway["本地回环网关 127.0.0.1:19798\n/dav + /stream + /api/v1 (含 open-console)"]
    end

    subgraph EphemeralUI["原生程序窗口（默认不存在 · 关闭即真销毁）"]
        WV["WKWebView 主窗口 (main)\n大文件零落盘拖放 / ⌘V / 全部设置闭环"]
    end

    Launchd -->|"开机 --background 静默启动"| Kernel
    AppLaunch -->|"已有实例：携 local_token 唤起窗口后立即退出"| Lock
    Lock -->|"唤醒信号"| WV
    MenuBar <-->|"可随时隐藏/恢复"| TrayCtrl
    TrayCtrl --> Engine
    TrayCtrl --> Mounts
    Finder <-->|"FUSE / NFS / Quick Action"| Mounts
    Finder -->|"HTTP + X-CloudDrive-Token"| Gateway
    TrayCtrl -.->|"点击「打开程序窗口」"| WV
    Pending -.->|"窗口创建首帧原子消费"| WV
    Engine --> Pending
    Engine --> TrayCtrl
```

### 2.2 全形态生命周期状态机（含“彻底隐身 → 打开程序唤起 → 关闭即焚”）

```mermaid
stateDiagram-v2
    [*] --> InstanceCheck: 启动 CloudDrive RS (.app / --background)

    InstanceCheck --> ForwardOpenAndExit: 检测到 instance.lock 已被主微内核持有
    ForwardOpenAndExit --> [*]: 非 --background 时发 POST /api/v1/runtime/open-console\n唤醒主微内核弹窗口，副进程 0 秒退出

    InstanceCheck --> PureBackground: 获取单实例锁成功
    state PureBackground {
        [*] --> CheckTray
        CheckTray --> MenubarResident: show_tray_icon = true
        CheckTray --> StealthDaemon: show_tray_icon = false (彻底隐身)

        MenubarResident: 仅 1 个纯 Rust 进程 · 0 页面进程\n无 Dock · 顶部菜单栏常驻
        StealthDaemon: 仅 1 个纯 Rust 进程 · 0 页面进程\n无 Dock · 无菜单栏图标 (零视觉打扰)

        MenubarResident --> StealthDaemon: 点击「隐藏菜单栏图标」
        StealthDaemon --> MenubarResident: 在程序窗口设置中重新开启
    }

    PureBackground --> WindowActive: 再次打开程序(.app) / 点击菜单栏「打开程序窗口」\n/ 访达右键 AskWindow / 点击 macOS 通知
    state WindowActive {
        [*] --> LazyCreate
        LazyCreate: 切 ActivationPolicy::Regular (临时现身 Dock)\nWebviewWindowBuilder 动态创建 main 窗口\nReact 首帧调用 consume_pending_ui_state()
    }

    WindowActive --> PureBackground: 关闭窗口 (× / ⌘W)\n允许真销毁 WKWebView\nWindowEvent::Destroyed -> 切回 Accessory\nRunEvent::ExitRequested -> prevent_exit()\n全部页面渲染进程立即被系统回收

    PureBackground --> GracefulQuit: 菜单栏退出 / SIGTERM / SIGINT
    WindowActive --> GracefulQuit: 窗口内「彻底退出后台服务」/ ⌘Q
    state GracefulQuit {
        [*] --> Cleanup
        Cleanup: EXPLICIT_QUIT = true\n5s 超时执行 mount_manager.unmount_all()\n释放 instance.lock
    }
    GracefulQuit --> [*]
```

**核心细节说明**：
- **首次全新安装 vs 日常后台运行**：
  - 传入 `--background`（如开机 LaunchAgent）：强制静默启动，绝不弹出窗口；
  - 用户手动直接双击打开程序：
    - 若已有后台微内核在线：副进程通知主进程**直接打开程序窗口**并退出（完美响应“如果要窗口页面，直接去打开程序就行”！）；
    - 若是冷启动（后台尚未运行）：当 `start_in_background == false` 或**尚未配置任何云盘源（首次安装引导）**时自动打开一次程序窗口方便用户初始化配置；一旦已配置好云盘且 `start_in_background == true`，冷启动直接静默进入纯后台微内核，再双击一次程序即可随时唤起窗口！
- **macOS `Reopen` 事件同步支持**：即使窗口刚关闭、用户通过 Spotlight、访达或 `open -a "CloudDrive RS"` 唤起已在运行的主实例，Tauri `RunEvent::Reopen { has_visible_windows: false, .. }` 也会同步捕获并立刻懒创建主窗口，实现 **“冷热双路径、只要打开程序就必出窗口”** 的无缝体验！

---

### 2.3 菜单栏显隐控制与精简菜单设计

#### 1. 菜单栏图标显隐切换（热生效，无需重启）
- 默认展示 44×44 (`@2x`) **macOS 原生单色 Template 轮廓图标**（`.icon_as_template(true)`，自动适配深浅色壁纸），传输活跃时右侧可选显示简洁速率文字（`↑ 38.4M`），空闲清空恢复极简图标。
- 在配置项 `show_tray_icon` 切换为 `false`（或在菜单栏直接点击「隐藏菜单栏图标（纯后台隐身）」）时：
  - 立即调用 `tray.set_visible(false)`（同时停止菜单栏速率刷新定时任务，零后台轮询）；
  - 发送一条一次性 macOS 系统通知提示：**“CloudDrive RS 菜单栏图标已隐藏，后台核心服务继续运行；需要界面时直接打开 CloudDrive RS 程序即可。”**
- 当用户再次打开程序窗口后，随时可在「设置 → 后台微内核」一键重新开启 `show_tray_icon = true`，顶部菜单栏图标立刻恢复。

#### 2. 精简纯粹的原生菜单结构（无 Web UI 冗余入口）
| 分区 | 菜单项 | 动作 |
|---|---|---|
| **状态摘要** | `● CloudDrive RS 运行中 · v0.1.0 (0 页面进程)`<br/>`↑ 38.4 MB/s · ↓ 0 B/s · 缓存命中 94.2%`<br/>*(有告警时置顶)* `⚠ 夸克网盘 Cookie 临期 — 点击修复` | 只读状态展示；点击告警项直接懒建窗并定位至该云盘的「更新 Cookie」抽屉 |
| **本地挂载磁盘** | 动态枚举每个 `OsMountSession`：<br/>• `● QuarkDrive (可读写)` ▸ `在访达中打开` / `切换为只读并重挂` / `重新挂载` / `安全卸载`<br/>• `○ QuarkArchive (未挂载)` ▸ `立即挂载` | 直接由 `LocalMountManager` 执行，0 页面进程即可管理磁盘 |
| **传输与缓存** | • `进行中任务 (N)` ▸ `全部暂停` / `全部恢复` / `打开传输中心`<br/>• `全局限速：不限速` ▸ `不限速` / `5 MB/s` / `10 MB/s` / `20 MB/s` / `50 MB/s`<br/>• `一键清理本地缓存` | 即时热生效并弹原生通知汇报清理结果 |
| **窗口入口** | • **`打开程序窗口`（关闭即释放页面进程）** | 懒创建 `main` 桌面窗口并置顶聚焦 |
| **微内核设置** | • `[✓] 开机后台微内核自启`<br/>• `[✓] 启动时静默后台运行`<br/>• `隐藏菜单栏图标（纯后台隐身）` | 与设置页双向同步 |
| **安全退出** | • **`退出并安全卸载全部磁盘`** | 安全卸载全部本地磁盘后彻底结束后台服务 |

---

### 2.4 单实例互斥锁与「打开程序即唤起窗口」机制

为了确保**全部隐藏（无窗口 + 无 Dock + 无菜单栏）时，用户直接打开程序 100% 稳定弹出窗口**，采用双保险机制：

1. **进程级互斥与转发（覆盖双击 `.app` / 终端执行二进制）**：
   - 主进程启动首步对 `<data_dir>/instance.lock` 加非阻塞排他文件锁（Unix `flock(LOCK_EX | LOCK_NB)`）；
   - 副进程抢锁失败时：
     - 若带 `--background` 参数，直接退出码 `0` 结束；
     - 若不带 `--background` 参数（用户主动打开程序），读取 `<data_dir>/runtime_endpoint` 与 `0600` 权限的 `<data_dir>/local_token`，向主进程发起 `POST /api/v1/runtime/open-console`（携带 `X-CloudDrive-Token` 防 CSRF），主进程收到后立即懒创建并聚焦 `main` 窗口，副进程收到 `200 OK` 后静默退出。
2. **macOS 系统级 `Reopen` 捕获（覆盖 macOS LaunchServices 复用已有 `.app` 实例）**：
   - macOS 下通过访达双击 `.app` 或 Spotlight 回车启动已在运行的 App Bundle 时，系统不会新开进程，而是向主进程派发 `applicationShouldHandleReopen:`（Tauri v2 对应 `RunEvent::Reopen`）；
   - 在 `RunEvent::Reopen` 中检测到当前无可见窗口，直接调用 `open_or_focus_console_window(&app_handle, None)`，毫秒级拉起桌面窗口！

> 这两条通路叠加，确保无论用户通过 **Spotlight、访达「应用程序」、程序坞、终端 `open -a` 还是直接运行可执行文件**，全隐藏后台微内核都能瞬间响应并弹出窗口！

---

### 2.5 无窗口事件零丢失（`PendingUiBridge`）与全隐藏退出闭环

1. **`PendingUiBridge` 内核待消费缓冲队列**：
   - 无窗口或刚懒建窗时，后端把 `UploadRejected`、`ExternalUploadRequested`（访达右键 `AskWindow`）、`CookieExpiring`、`SourceStateChanged` 及目标定位页 `initial_route` 写入内核内存队列，并按需发送 macOS 原生通知；
   - `ExternalUploadRequested` 触发时自动调用 `open_or_focus_console_window` 懒建窗口；
   - 前端 `AppShell` 挂载首帧立即调用 `consume_pending_ui_state()` 原子消费并渲染对应弹窗/横幅，**彻底消除冷启竞态丢包**。
2. **彻底退出后台服务入口（防隐藏托盘后无法退出）**：
   - 新增 Tauri IPC 命令 `quit_application`（触发与菜单栏「退出」完全一致的安全卸载 + 退出流程）；
   - 在桌面窗口侧边栏底部微内核状态卡及「设置 → 系统维护与外观 → 后台微内核」卡片中均提供 **「彻底退出后台服务」** 按钮（带二次确认，明确提示将安全卸载所有已挂载的本地磁盘）以及一键 **「显示/隐藏菜单栏图标」** 开关。

---

### 2.6 开机静默自启（LaunchAgent）与配置模型扩展

1. **macOS `LaunchAgent` 规范**（`~/Library/LaunchAgents/com.clouddrive.rs.agent.plist`）：
   - `ProgramArguments`: `["<current_exe_path>", "--background"]`
   - `RunAtLoad`: `true`
   - `KeepAlive`: `false`（用户手动彻底退出后台服务后不会被 `launchd` 强行拉起）
   - `ProcessType`: `Interactive`（防止 NFS/macFUSE 后台 I/O 被 macOS 降频限速）
2. **新增 5 个向后兼容配置项**（`crates/vfs-core/src/model.rs` 的 `SystemPerformanceSettings`）：
   - `microkernel_mode: bool`（默认 `true`：关闭窗口真销毁页面进程，不常驻 WebView）
   - `start_in_background: bool`（默认 `true`：启动时静默驻留后台不弹窗口；首次无云盘时自动弹窗引导）
   - `show_tray_icon: bool`（默认 `true`：是否在顶部菜单栏显示图标；关闭后进入彻底隐身单进程态）
   - `show_tray_transfer_speed: bool`（默认 `true`：菜单栏图标显示时，有传输自动展示实时速率）
   - `launch_at_login: bool`（默认 `false`：开机以 `--background` 自动启动后台微内核）

---

## 3. 分阶段实施计划与量化验收标准

| 阶段 | 核心工作内容 | 涉及文件 |
|---|---|---|
| **Phase 1：配置模型、单实例锁与 LaunchAgent** | 在 `SystemPerformanceSettings` 扩展 5 个微内核字段；实现 `flock` 单实例锁与 `/api/v1/runtime/open-console` 回环唤起（校验 `X-CloudDrive-Token`）；实现 macOS `LaunchAgent` 读写与 `plutil -lint` 单元测试 | `crates/vfs-core/src/model.rs`、`crates/gateway/src/api.rs`、`apps/desktop/src-tauri/src/{single_instance.rs,launch_agent.rs}` |
| **Phase 2：零窗口冷启、用完即焚与双通路唤起** | `tauri.conf.json` 清空静态窗口；实现 `window_mgr.rs`（懒创建、关闭真销毁、`Accessory/Regular` 自动切换、`ExitRequested` 防退出、`Reopen` 唤起、`SIGTERM`/`SIGINT` 5s 优雅卸载守卫、`quit_application` IPC） | `apps/desktop/src-tauri/tauri.conf.json`、`apps/desktop/src-tauri/src/{lib.rs,window_mgr.rs}` |
| **Phase 3：可隐藏动态菜单栏与 `PendingUiBridge`** | 生成 22×22 / 44×44 单色 Template 图标；实现 `tray.rs`（动态磁盘/传输/限速/清缓存/隐藏托盘开关 + 500ms 菜单防抖 + 1s 速率标题）；实现 `pending_ui.rs` 消除冷启事件竞态 | `apps/desktop/src-tauri/icons/tray-template*.png`、`apps/desktop/src-tauri/src/{tray.rs,pending_ui.rs}` |
| **Phase 4：前端微内核设置闭环与实机验收** | 前端挂载首帧消费 `consume_pending_ui_state`；侧边栏底部与设置页新增「后台微内核与菜单栏」控制卡片（含隐藏/恢复菜单栏、彻底退出后台服务）；全量单元测试 + macOS 实机验收 | `apps/desktop/web/src/{App.tsx,lib/api.ts,lib/types.ts,pages/SettingsPage.tsx}` |

### 可量化验收清单
1. **0 页面进程验证**：启动进入后台态（以及打开窗口后点击关闭等待 3 秒），`ps aux | grep -iE 'CloudDrive|WebKit'` 确认 **0 个 `Web Content` / `WebKit.Networking` 子进程**，仅余 1 个纯 Rust 服务进程，空闲 RSS 目标 ≤ 40 MB。
2. **全隐藏单进程 + 打开程序唤起验证**：开启「隐藏菜单栏图标」并关闭窗口，确认无窗口、无 Dock、无菜单栏图标且本地挂载磁盘读写依旧正常；随后再次启动程序（或 `open -a`），确认**直接唤醒后台主进程并瞬间弹出程序窗口**、无端口冲突，关闭窗口后再次回归纯后台单进程。
3. **冷启事件零丢失验证**：0 窗口状态下触发访达右键 `AskWindow` 与挂载盘超限写入，确认窗口自动唤起并完整展示对应弹窗/横幅。
4. **安全退出与自启验证**：窗口内点击「彻底退出后台服务」或发 `SIGTERM`，确认所有本地磁盘安全卸载无僵尸目录；开启开机自启生成的 LaunchAgent plist 通过 `plutil -lint`。
