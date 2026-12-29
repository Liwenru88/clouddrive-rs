# 夸克网盘驱动与多后端本地磁盘/目录挂载规划设计文档

> 所属项目：`clouddrive-rs`  
> 文档定位：在已完成核心 VFS 引擎与 `LocalProvider` 闭环的基础上，详细规划 **夸克网盘原生驱动（`QuarkProvider`）** 与 **三套本地磁盘/目录挂载引擎（方案 1 NFSv3 / 方案 2 macFUSE / 方案 3 WebDAV）** 的架构、协议细节、数据模型、接口契约与分阶段落地验收标准。

---

## 1. 背景与设计目标

### 1.1 核心诉求

将夸克网盘（以及后续接入的任意 `StorageProvider`）挂载为操作系统中的**真实本地磁盘或目录**（如 `~/QuarkDrive` 或 `/Volumes/Quark`），使 macOS 访达、终端命令行（`ls` / `cp` / `ffmpeg`）、Emby / Jellyfin 媒体服务器以及 Infuse / IINA / mpv 等本地播放器可以像读取本地硬盘一样透明浏览目录并拖动播放 4K 原画视频。

### 1.2 对标 `/Applications/CloudDrive.app`（v1.2.6）的架构吸收

经对本机 `/Applications/CloudDrive.app` 二进制与扩展实测剖析，其核心架构呈现三大特征：

| 维度 | `CloudDrive.app`（v1.2.6）实测机制 | `clouddrive-rs` 吸收与差异化策略 |
| :--- | :--- | :--- |
| **核心引擎** | Rust 编写的 `cloudapi`（含 `mount_manager.rs`、`dir_cache.rs`、`file_buffer_disk_cache.rs`）静态链接进主程序 | 延续纯 Rust 核心（`crates/vfs-core`），零 UI 依赖，双端（Tauri 桌面版 + 无头 Daemon）同核 |
| **本地磁盘挂载** | 纯 Rust 直连 macFUSE 协议（`macos_fuse_{mount,session,handlers}.rs` + `inode_table.rs`），经 `SCM_RIGHTS` 获取内核 FUSE FD，零 `libfuse.dylib` 依赖 | 在 `crates/mount` 中统一抽离 `InodeTable` + `LocalMountManager`，并同时提供 **NFSv3（免驱动）+ macFUSE（`fuser 0.23` 零 `libfuse` 编译依赖）+ WebDAV** 三套挂载后端 |
| **访达免驱动与流控** | `FileProvider` 扩展（需 Xcode + 苹果签名）通过 `127.0.0.1` gRPC 调主程序；支持目录级缓存过滤与账号级 QPS 限流 | 近期用 **本机 NFSv3** 实现零驱动/零 Xcode 签名的原生目录挂载；远期保留 `proto/vfs.proto` gRPC 对接 Swift `FileProvider` |
| **夸克支持** | `CloudDrive.app` 当前版本未内置夸克网盘 | 原生实现 `QuarkProvider`（Cookie 自动续期、原画 412 规避、分块预读代理） |

### 1.3 三套挂载方案协同定位

单一挂载方案无法覆盖所有使用环境与权限边界，因此本设计采用 **“统一 `VfsEngine` + 可插拔三后端”**：

1. **方案 1：本地 NFSv3 免驱动挂载（默认首选）**：纯 Rust 内置 NFSv3 服务端（`nfsserve`）+ macOS/Linux 系统原生 `mount_nfs`，**零驱动、零重启、免 Xcode 签名**，大文件随机 Seek 性能优秀。
2. **方案 2：macFUSE / FUSE 原生挂载（高阶完整 POSIX）**：基于 `fuser 0.23`（macOS 上已移除编译期 `libfuse` / `pkg-config` 依赖，支持 macFUSE 5.5+ FSKit 后端），安装 macFUSE 后提供最完整的本地文件系统语义与自定义挂载参数。
3. **方案 3：WebDAV 本地目录挂载（零依赖通用兜底）**：直接复用已建成的 `/dav/` 网关，通过 macOS `/sbin/mount_webdav` 挂载为本地目录，同时支持访达 `⌘K` 与 Infuse/nPlayer 局域网直连。

---

## 2. 总体分层架构

```mermaid
flowchart TB
    subgraph Consumers["本地与网络消费者"]
        POSIX["终端 / Emby / IINA / 访达<br/>访问 ~/QuarkDrive 或 /Volumes/Quark"]
        Player["Infuse / 浏览器 / 访达 ⌘K"]
    end

    subgraph MountLayer["本地挂载引擎层 (crates/mount)"]
        Mgr["LocalMountManager<br/>环境探测 / 挂载会话管理 / 退出自动卸载"]
        Inode["共享 InodeTable<br/>inode (u64) ↔ (mount_id, virtual_path)"]
        Noise["macOS 噪声文件拦截器<br/>.DS_Store / ._* / .Spotlight-V100"]
        NFS["方案 1: NfsBackend<br/>nfsserve (127.0.0.1:0) + mount_nfs"]
        FUSE["方案 2: FuseBackend<br/>fuser 0.23 (macFUSE / Linux FUSE)"]
        DAVM["方案 3: WebDavOsMountBackend<br/>mount_webdav → /dav/*"]
    end

    subgraph Control["控制与网关层"]
        API["Gateway REST / WS / WebDAV / gRPC<br/>(crates/gateway)"]
        UI["React 19 控制台 / Tauri v2 托盘 / Daemon CLI"]
    end

    subgraph Core["VFS 核心引擎 (crates/vfs-core)"]
        Engine["VfsEngine (统一路径翻译与挂载编排)"]
        Meta["MetaCache (moka + SQLite TTL)"]
        Chunk["ChunkCache (4MiB 分块 + Singleflight + 顺序预读 + 磁盘 LRU)"]
        MW["Middleware 管线 (RateLimit / RoutePolicy / Crypto / EventHook)"]
    end

    subgraph Providers["存储驱动层 (crates/providers)"]
        Quark["QuarkProvider (夸克原生驱动)"]
        Local["LocalProvider (本地联调驱动)"]
        WebDAVP["WebDavProvider (OpenList 桥接)"]
    end

    POSIX --> NFS
    POSIX --> FUSE
    POSIX --> DAVM
    Player --> API

    UI --> API
    API --> Mgr
    Mgr --> NFS
    Mgr --> FUSE
    Mgr --> DAVM

    NFS --> Inode
    FUSE --> Inode
    NFS --> Noise
    FUSE --> Noise
    Inode --> Engine
    DAVM --> API
    API --> Engine

    Engine --> Meta
    Engine --> Chunk
    Engine --> MW
    MW --> Quark
    MW --> Local
    MW --> WebDAVP
```

---

## 3. 夸克网盘原生驱动（`QuarkProvider`）详细设计

实现位置：[crates/providers/quark/src/lib.rs](../crates/providers/quark/src/lib.rs)（拆分为 `client.rs`、`cookie.rs`、`models.rs`、`provider.rs` 四个子模块）。

### 3.1 基础协议与固定请求约束

- **API 基址**：`https://drive-pc.quark.cn/1/clouddrive`
- **固定客户端查询参数**：所有 API 请求统一附带 `pr=ucpro&fr=pc&uc_param_str=`
- **固定请求头**：
  - `User-Agent`：固定 PC Chrome UA（可在 `QuarkProviderConfig` 中自定义，默认与获取 Cookie 的浏览器保持一致）
  - `Referer`：`https://pan.quark.cn/`
  - `Origin`：`https://pan.quark.cn`
  - `Cookie`：由 `CookieJarState` 动态生成
- **HTTP 客户端**：`reqwest::Client`（rustls，开启连接池、关闭自动 CookieJar 改为显式可控的 `CookieJarState`，以便精准捕获并持久化 `Set-Cookie`）。

### 3.2 核心接口映射明细

| `StorageProvider` 方法 | 夸克 API 端点与方法 | 关键参数与处理逻辑 |
| :--- | :--- | :--- |
| `health_check()` | `GET /member?pr=ucpro&fr=pc&fetch_subscribe=true&_ch=home&fetch_identity=true` | 校验返回 `code == 0`；解析 `member_type`、`total_capacity`、`use_capacity` 填充 `ProviderHealth`（同时供 `statfs` 汇报真实网盘容量） |
| `list_dir(dir_id, opts)` | `GET /file/sort?pr=ucpro&fr=pc&uc_param_str=&pdir_fid={dir_id}&_page={page}&_size=100&_fetch_total=1&_fetch_sub_dirs=0&_sort=file_type:asc,updated_at:desc` | 循环翻页拉取全部条目（受 `metadata._total` 与单页返回条数控制），并内置单目录最大页数保护（如上限 500 页防死循环）；转换为 `Vec<VfsNode>`（`id = fid`, `parent_id = pdir_fid`, `kind = dir ? Directory : File`） |
| `stat(node_id)` | 优先命中 `VfsEngine` 的 `MetaCache`；兜底 `GET /file/info?pr=ucpro&fr=pc&fid={node_id}` 或查询父目录 | 夸克目录浏览天然返回子节点完整元数据，99% 的 `stat` 调用由 `MetaCache` 直接命中，不额外发网盘请求 |
| `resolve_download(node_id)` | `POST /file/download?pr=ucpro&fr=pc&uc_param_str=`<br/>Body: `{"fids": [node_id]}` | 返回 `DownloadTarget`：<br/>- 默认 `allow_302 = false`（强校验请求头，规避 `412`）<br/>- `headers` 填入当前最新 `Cookie`、`User-Agent`、`Referer`<br/>- 在驱动内使用 `moka` 对 `fid -> CachedDownloadUrl` 做 **10 分钟短时缓存**（过期前自动复用，避免每个 4 MiB 分块都请求一次 `/file/download` 触发风控） |
| `read_range(node_id, start, end)` | 对 `download_url` 发起 `GET` + `Range: bytes={start}-{end-1}` | 附带 `Cookie`/`User-Agent`/`Referer` 请求头；接收 `200`/`206` 返回 `reqwest::Response::bytes_stream()` 流。<br/>**失效自愈**：若 CDN 返回 `403` / `410` / `412`，立即淘汰 `fid` 对应的直链缓存，重新调用一次 `resolve_download` 并重试 Range 请求（最多重试 1 次） |
| `create_dir(parent_id, name)` | `POST /file?pr=ucpro&fr=pc`<br/>Body: `{"pdir_fid": parent_id, "file_name": name, "dir_path": "", "dir_init_lock": false}` | 返回新建目录 `fid` 并构造 `VfsNode`（受本地挂载只读开关保护） |
| `rename(node_id, new_name)` | `POST /file/rename?pr=ucpro&fr=pc`<br/>Body: `{"fid": node_id, "file_name": new_name}` | 校验业务 `code == 0` |
| `delete(node_id)` | `POST /file/delete?pr=ucpro&fr=pc`<br/>Body: `{"action_type": 2, "filelist": [node_id], "exclude_fids": []}` | 将目标移入夸克回收站（不直接物理不可逆销毁），校验 `code == 0` |
| `upload_file(...)` | 预留 Phase 3 三段式分片上传（预检秒传 → OSS 分片直传 → 合并回调） | Phase 1 返回明确的 `VfsError::Unsupported`，避免写入静默失败 |

### 3.3 Cookie 自动保活与持久化回写链路

夸克 Web 会话中的 `__puus` 等字段会在接口交互过程中通过响应头 `Set-Cookie` 滚动刷新；如果只留在内存中，重启程序就会失效。

```mermaid
sequenceDiagram
    participant Engine as VfsEngine / SQLite
    participant Quark as QuarkProvider
    participant API as drive-pc.quark.cn / CDN

    Quark->>API: 携带当前 Cookie 发起 API 或 CDN 请求
    API-->>Quark: 返回响应（含 Set-Cookie: __puus=new_token; ...）
    Quark->>Quark: CookieJarState::merge_set_cookie_headers()
    alt 检测到 Cookie 字段变化
        Quark->>Engine: 触发 on_cookie_updated(mount_id, new_cookie)
        Engine->>Engine: 更新 SQLite mounts.config_json 并落盘
    end
    alt 返回 HTTP 401 或夸克未登录错误码
        Quark->>Engine: 发送 VfsEvent::CookieExpiring { mount_id, reason }
        Engine-->>Quark: 返回 VfsError::AuthExpired 提示前端告警
    end
```

**核心引擎配合改动（`crates/vfs-core`）**：
- 在 `ProviderFactory::create` 或扩展 trait `ProviderContext` 中向驱动注入轻量回调 `CredentialUpdater`（或 `Arc<dyn Fn(String) + Send + Sync>`），使 `QuarkProvider` 无需直接依赖 SQLite 即可安全回写续期后的 Cookie，保持分层解耦。
- `GET /api/v1/mounts` 返回配置时，应对 `quark` 类型的 `config_json.cookie` 字段做脱敏展示（如仅展示前 12 位 + `***` + 状态），避免在浏览器控制台与日志中明文泄露完整 Cookie。

### 3.4 宽松反序列化与防风控基线

- **宽松 serde 模块（`serde_lenient`）**：对夸克非官方接口中可能漂移的 `size`、`l_updated_at`、`updated_at`、`dir`、`file` 等字段兼容字符串/数字/布尔/null 互转，单条脏数据不击穿整目录列举。
- **默认防风控参数**：新建 `quark` 挂载点时自动推荐以下默认配置（用户可在设置页微调）：
  - `meta_ttl_secs = 300`（5 分钟目录缓存，防止 Emby/访达频繁刮削）
  - `rate_limit.max_qps = 8`、`rate_limit.max_concurrent_reads = 6`
  - `cache_policy.chunk_size_bytes = 4 MiB`（4K 原画可调 8 MiB）、`read_ahead_chunks = 3`
  - `route_mode = Auto`（保持 `allow_302 = false` 防 412）

---

## 4. 统一本地挂载抽象层（`crates/mount`）详细设计

将现有占位 `crates/mount` 升级为完整的多后端本地挂载模块，目录结构规划如下：

```text
crates/mount/
├── Cargo.toml                  # 依赖 vfs-core, nfsserve(0.11), fuser(0.23), tokio, serde, tracing
└── src/
    ├── lib.rs                  # 导出统一类型与 LocalMountManager
    ├── model.rs                # MountBackendKind, OsMountRequest, OsMountSession, BackendProbe
    ├── inode.rs                # 线程安全共享 InodeTable（NFSv3 与 FUSE 共用）
    ├── noise_filter.rs         # macOS 隐式噪声文件过滤规则（.DS_Store / ._* 等）
    ├── manager.rs              # LocalMountManager：探测、挂载、卸载、防冲突、退出清理
    ├── nfs.rs                  # 方案 1：本地 NFSv3 挂载（nfsserve + mount_nfs）
    ├── fuse.rs                 # 方案 2：macFUSE / FUSE 挂载（fuser 0.23）
    └── webdav_mount.rs         # 方案 3：WebDAV 本地目录挂载（mount_webdav）
```

### 4.1 共享核心：`InodeTable` 设计（`inode.rs`）

无论是 NFSv3（`fileid3: u64`）还是 FUSE（`ino: u64`），内核文件系统都是基于**整型 `inode` 号**而不是路径与用户态交互的；而我们的 `VfsEngine` 是按 `(mount_id, virtual_path)` 组织的。因此必须抽象统一的 `InodeTable`：

- **固定根节点**：`ROOT_INO = 1`，对应本次本地挂载的根（可以是单个云盘挂载点，例如仅挂夸克 `/quark`；也可以是聚合根 `/`，把所有已启用挂载点作为一级目录展示）。
- **数据结构**：
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Hash)]
  pub struct VirtualTarget {
      /// None 表示聚合根 "/"；Some(id) 表示某个具体挂载点内的路径
      pub mount_id: Option<String>,
      /// 挂载点内规范化虚拟路径（始终以 '/' 开头）
      pub path: String,
  }
  ```
  内部维护 `RwLock` 保护的双向映射：
  - `ino_to_target: HashMap<u64, VirtualTarget>`
  - `target_to_ino: HashMap<VirtualTarget, u64>`
  - `next_ino: AtomicU64`（从 `2` 递增）
- **一致性维护**：
  - `get_or_alloc(target)`：幂等分配稳定 `inode`，确保同一路径在会话生命周期内 `inode` 不漂移（防止访达报错 `ESTALE` / 文件句柄失效）。
  - `rename_prefix(mount_id, old_path, new_path)`：重命名目录时同步更新其下所有子路径的映射键，保持已打开文件的 `inode` 有效。
  - `remove_prefix(mount_id, path)`：删除节点时清理映射表防止内存膨胀。

### 4.2 macOS 噪声文件拦截器（`noise_filter.rs`）

在 macOS 上把网盘挂载成本地目录后，访达、Spotlight、QuickLook 会自动探测并尝试读写大量隐藏系统文件（`.DS_Store`、`._filename`、`.Spotlight-V100`、`.Trashes`、`.fseventsd`、`.TemporaryItems`、`.ql_disablethumbnails`、`Icon\r`）。如果不拦截：
1. 每次打开一个含 200 个视频的夸克目录，访达会并发触发数百次 `lookup("._xxx.mp4")`，直接把夸克 QPS 限流打满导致目录卡死；
2. 读写模式下会在云盘里留下一堆 `._*` 垃圾文件。

**设计策略**：
- 提供可配置开关 `ignore_macos_junk: bool`（默认 `true`）；
- 在 `NfsBackend` 与 `FuseBackend` 的 `lookup` / `create` / `setattr` 入口第一时间短路拦截匹配名称：
  - 读查询（`lookup` / `getattr`）直接返回 `ENOENT`（不触达 `VfsEngine` 和夸克 API）；
  - 写创建（`create` / `mkdir`）直接返回 `EROFS` / `EACCES`。

### 4.3 `LocalMountManager` 会话模型与安全守卫（`manager.rs`）

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountBackendKind {
    Nfs,            // 方案 1：本地 NFSv3 免驱动挂载
    Fuse,           // 方案 2：macFUSE / Linux FUSE 挂载
    WebDavMount,    // 方案 3：WebDAV 本地目录挂载 (mount_webdav)
    WebDavGateway,  // 仅协议地址模式（访达 ⌘K / Infuse）
    MacOsFileProviderGrpc, // Phase 4 预留
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendProbe {
    pub backend: MountBackendKind,
    pub available: bool,
    pub requires_driver: bool,
    pub summary: String,
    pub install_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateOsMountRequest {
    /// 指定挂载的云盘 mount_id；为 None 时挂载所有已启用网盘的聚合根
    pub source_mount_id: Option<String>,
    pub backend: MountBackendKind,
    /// 本机目标目录（如 ~/QuarkDrive 或 /Volumes/Quark）
    pub local_dir: String,
    /// 卷显示名称（默认取云盘名称）
    pub volume_name: Option<String>,
    /// 默认 true（只读安全保护）
    #[serde(default = "default_true")]
    pub read_only: bool,
    /// 启动时是否自动恢复挂载（持久化至 SQLite）
    #[serde(default)]
    pub auto_mount: bool,
}
```

**挂载前安全校验（防止误操作破坏宿主机）**：
1. 路径展开：支持 `~` 自动展开为当前用户 `$HOME`。
2. 禁止挂载到系统高危路径：`/`、`/System`、`/Library`、`/Applications`、`/usr`、`/bin`、`/etc`、`/var`、`/Users` 以及用户主目录 `$HOME` 本身。
3. 目录检查：若目标目录不存在则自动 `create_dir_all`；若已存在，必须为空目录（防止挂载覆盖已有本地文件造成“目录内容消失”的错觉）。
4. 防重入：拒绝同一 `local_dir` 被多个活跃挂载会话重复挂载。
5. **优雅卸载与防残留**：
   - 每个 `ActiveOsMount` 持有 `shutdown_tx`（关闭本地 NFS/FUSE 服务）和卸载句柄；
   - 卸载顺序：先执行系统 `/sbin/umount <local_dir>`（失败时在 macOS 回退 `/usr/sbin/diskutil unmount force <local_dir>`）→ 再停止后台协议服务 → 回收会话；
   - `clouddrive-daemon` 收到 `Ctrl+C` / `SIGTERM` 或 Tauri 桌面端点击「退出程序」时，统一调用 `local_mount_manager.unmount_all().await`。

---

## 5. 三套本地挂载引擎详细设计

### 5.1 方案 1：本地 NFSv3 免驱动挂载（`nfs.rs`）

**核心依赖**：`nfsserve = "0.11"`（纯 Rust 异步 Tokio NFSv3 服务端，无需任何内核扩展与 C 库）。

**运行流程**：
1. 构造 `VfsNfsAdapter`（持有 `Arc<VfsEngine>`、`Arc<InodeTable>`、`source_mount_id`、`read_only`）。
2. 在 `127.0.0.1:0` 上绑定 `NFSTcpListener`，获取操作系统动态分配的空闲端口 `port`（允许多个本地挂载并行不冲突）。
3. 后台 `tokio::spawn` 启动 NFSv3 事件循环，同时保存 `AbortHandle` / `oneshot` 停止信号。
4. 在 macOS 上执行原生命令将 `127.0.0.1:/` 挂载到 `local_dir`：
   ```bash
   /sbin/mount_nfs \
     -o locallocks,nolocks,vers=3,tcp,rsize=1048576,wsize=1048576,port=<PORT>,mountport=<PORT>,noatime,intr[,rdonly] \
     127.0.0.1:/ <LOCAL_DIR>
   ```
   - `vers=3,tcp`：匹配 `nfsserve` 协议栈，稳定走 TCP 回环；
   - `nolocks,locallocks`：关闭 NLM 网络锁 RPC（`nfsserve` 无需维护独立 lockd），避免访达打开文件时阻塞等待锁超时；
   - `rsize=1048576,wsize=1048576`：单次内核读请求提升至 1 MiB，大幅减少 4K 视频播放时的内核态/用户态往返次数；
   - `noatime,intr`：避免单纯浏览目录触发更新访问时间，并在异常时可安全中断；
   - `rdonly`：当 `read_only = true` 时在内核层直接强制只读。

**`NFSFileSystem` 接口映射**：

| `nfsserve` 方法 | 映射到 `VfsEngine` 的核心逻辑 |
| :--- | :--- |
| `capabilities()` | `read_only` 为真返回 `ReadOnly`，否则返回 `ReadWrite` |
| `root_dir()` | 返回 `ROOT_INO (1)` |
| `lookup(dirid, filename)` | 先过 `noise_filter` → 从 `InodeTable` 反查父路径 → 调 `engine.stat()` 校验存在并分配子 `inode` |
| `getattr(id)` | 反查路径 → `engine.stat()` → 转为 `fattr3`（文件大小、`mtime`、权限 `0o555`/`0o755` 或 `0o444`/`0o644`） |
| `readdir(dirid, start_after, max_entries)` | 反查目录路径 → `engine.list_dir()`（命中 `MetaCache` 毫秒返回）→ 逐条分配 `inode` 并按分页游标输出 |
| `read(id, offset, count)` | 反查文件路径 → 调 `engine.read_range_stream(mount_id, path, offset, offset + count)` → **直接复用 `ChunkCache` 的 4 MiB 分块缓存、Singleflight 去重与顺序预读**，汇总返回 `(Vec<u8>, eof)` |
| `mkdir` / `remove` / `rename` | 仅当 `read_only == false` 时透传给 `engine.create_dir()` / `delete()` / `rename()` 并同步更新 `InodeTable` |

> **关键验证点**：在 macOS 27.3.1 普通用户权限下，需在落地验证阶段实测 `/sbin/mount_nfs` 挂载到用户自有目录（如 `/tmp/...` 或 `~/QuarkDrive`）是否完全免 `sudo`；若特定 macOS 策略限制非特权 `mount_nfs` 参数（如 `rsize` 或 `resvport`），则在设计中预留参数回退列表并在实测后固化。

---

### 5.2 方案 2：macFUSE / FUSE 挂载（`fuse.rs`）

**核心依赖**：`fuser = { version = "0.23", default-features = false }`。

**为什么选 `fuser 0.23` 而非旧版 `fuser 0.14~0.17`**：
- `fuser 0.23` 在 macOS 上已**彻底移除 `libfuse.dylib` 与 `pkg-config` 编译期依赖**，在未安装 macFUSE 的开发机上也能 100% 正常编译；
- 原生对接 **macFUSE 5.5+ 的用户态 FSKit 后端**（契合当前 macOS 27.3.1，无需进入恢复模式降低系统内核安全策略），同时在 Linux 平台直接走内核 `/dev/fuse`。
- （架构兼容说明：如果用户机器安装的是旧版 kext 形态 macFUSE，后续可按需在 `fuse.rs` 增补一个参考 `CloudDrive.app` 的 `mount_macfuse` + `SCM_RIGHTS` 子后端，两者对外接口完全一致。）

**环境探测（`probe_fuse_backend()`）**：
- macOS：检测 `/Library/Filesystems/macfuse.fs` 或 macFUSE FSKit 框架是否存在；未检测到时 `BackendProbe.available = false`，并在 `install_hint` 返回：
  `brew install --cask macfuse`（并在「系统设置 → 通用 → 登录项与扩展」中启用 macFUSE 扩展）。
- Linux：检测 `/dev/fuse` 是否可读可写。

**`VfsFuseFs`（实现 `fuser::Filesystem`）核心设计**：
- **异步桥接**：`fuser` 的回调运行在专用 FUSE 工作线程中，通过持有 `tokio::runtime::Handle` 调用 `handle.block_on(...)` 访问异步 `VfsEngine`（多线程读流互不阻塞）。
- **核心回调映射**：
  - `lookup` / `getattr`：先经 `noise_filter` 拦截 macOS 隐藏文件 → 查 `InodeTable` 与 `VfsEngine::stat()` → 返回属性并附带 **`TTL = 60s`**（避免内核高频重复 `getattr`）。
  - `readdir`：查 `VfsEngine::list_dir()`（走 `MetaCache`），填充 `.`、`..` 与子节点。
  - `open` / `read`：复用 `VfsEngine::read_range_stream()` 透明经过 `ChunkCache` 分块预读缓存，设置 `FOPEN_KEEP_CACHE` 让 macOS 内核统一缓冲区协同加速顺滑拖动。
  - `statfs`：调用挂载点 `health_check()`（带缓存）读取夸克总容量与已用容量，折算为 `blocks` / `bfree` / `bavail` 回报内核——**访达底部状态栏将直接显示夸克网盘的真实总空间与剩余空间**！
  - `mkdir` / `rename` / `unlink` / `rmdir`：当 `read_only == false` 时透传给 `VfsEngine`，否则返回 `libc::EROFS`。
- **生命周期**：使用 `fuser::spawn_mount2(fs, &local_dir, &options)` 返回 `BackgroundSession`，将其存入 `ActiveOsMount`；卸载时 `drop(session)` 即可触发干净卸载。

---

### 5.3 方案 3：WebDAV 本地目录挂载（`webdav_mount.rs`）

**复用现有资产**：直接对接已在 [crates/gateway/src/webdav.rs](../crates/gateway/src/webdav.rs) 验证通过的 `/dav/` 协议网关（支持 `PROPFIND 207` 与 `GET Range 206` 且复用 `ChunkCache`）。

**运行流程**：
1. 根据 `source_mount_id` 拼接本地回环 WebDAV URL：
   - 挂载单个云盘（如夸克 `/quark`）：`http://127.0.0.1:{http_port}/dav/quark/`
   - 挂载全部网盘根：`http://127.0.0.1:{http_port}/dav/`
2. 确保 `local_dir` 为空目录，调用 macOS 系统原生命令：
   ```bash
   /sbin/mount_webdav -v "<VOLUME_NAME>" [-o rdonly] <WEBDAV_URL> <LOCAL_DIR>
   ```
3. 卸载时执行 `/sbin/umount <LOCAL_DIR>`（失败回退 `/usr/sbin/diskutil unmount <LOCAL_DIR>`）。
4. 同步提供「复制 WebDAV 地址」能力，方便在访达 `⌘K`、Infuse、VidHub、nPlayer 或 Windows 映射网络驱动器中跨设备挂载。

---

### 5.4 三方案综合对比与推荐选择

| 维度 | 方案 1：NFSv3 (`nfsserve`) | 方案 2：macFUSE (`fuser 0.23`) | 方案 3：WebDAV (`mount_webdav`) |
| :--- | :--- | :--- | :--- |
| **是否需要安装第三方驱动** | **不需要**（开箱即用） | 需要安装 macFUSE 5.5+ | **不需要**（开箱即用） |
| **4K 原画拖动 / 随机 Seek** | **优秀**（1 MiB 块 + `ChunkCache` 预读） | **极佳**（内核页缓存 + 预读 + FUSE 低开销） | 一般（受限于 macOS `webdavfs` 客户端缓冲机制） |
| **POSIX 兼容度** | 高（支持终端/Emby/ffmpeg/播放器） | **最高**（含完整 `statfs` 容量展示、更细粒度权限与扩展属性） | 中等（偏重访达浏览与只读访问） |
| **macOS 垃圾文件拦截** | **支持**（服务端层拦截） | **支持**（FUSE 层拦截） | 弱（`webdavfs` 易频繁探测 `._*`） |
| **适用推荐** | **默认首选**：装完即挂夸克网盘为本地目录 | **高阶首选**：已装 macFUSE、追求极致本地硬盘体验 | **兜底与跨端**：快速验证、局域网电视/手机播放器连接 |

---

## 6. 数据库、接口、CLI 与前端 UI 设计

### 6.1 SQLite 持久化扩展（`0002_os_mounts.sql`）

在 `crates/vfs-core/migrations/` 新增 `0002_os_mounts.sql`，用于记住用户的本地挂载配置以支持重启自动重新挂载（`auto_mount`）：

```sql
CREATE TABLE IF NOT EXISTS os_mounts (
    id TEXT PRIMARY KEY NOT NULL,
    source_mount_id TEXT,
    backend TEXT NOT NULL,
    local_dir TEXT NOT NULL UNIQUE,
    volume_name TEXT NOT NULL,
    read_only INTEGER NOT NULL DEFAULT 1,
    auto_mount INTEGER NOT NULL DEFAULT 0,
    ignore_macos_junk INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
```

### 6.2 REST API 与 Tauri Command 契约

| 操作 | HTTP REST (`crates/gateway`) | Tauri Command (`src-tauri`) | 说明 |
| :--- | :--- | :--- | :--- |
| 探测本机挂载能力 | `GET /api/v1/os-mounts/backends` | `probe_os_mount_backends` | 返回 `nfs` / `fuse` / `webdav_mount` 的实时可用性与安装引导 |
| 查询本地挂载列表 | `GET /api/v1/os-mounts` | `list_os_mounts` | 返回所有配置与当前运行状态（已挂载 / 未挂载 / 报错信息 / 本地监听端口） |
| 创建并挂载到本地目录 | `POST /api/v1/os-mounts` | `mount_to_local` | 校验目录合法性、启动对应后端并执行系统挂载 |
| 一键卸载本地目录 | `DELETE /api/v1/os-mounts/{id}` | `unmount_local` | 执行系统卸载并停止后端服务 |
| 在访达中打开目录 | —（桌面端专属） | `open_in_finder(path)` | 调用 `open <local_dir>` 直接弹出访达窗口 |

### 6.3 无头 Daemon CLI 扩展（`apps/daemon`）

支持命令行一条命令直接将夸克或本地演示目录挂到本机文件夹：

```bash
clouddrive-daemon \
  --bind 127.0.0.1:19798 \
  --os-mount-backend nfs \
  --os-mount-source /quark \
  --os-mount-dir ~/QuarkDrive
```

参数说明：
- `--os-mount-backend <nfs|fuse|webdav>`：选择本地挂载方案；
- `--os-mount-source <mount_path>`：指定要挂载的云盘虚拟路径（留空则挂载聚合根 `/`）；
- `--os-mount-dir <path>`：本机目标目录路径；
- `--os-mount-rw`：显式开启读写模式（默认只读保护）。

### 6.4 React 前端 UI 升级（`apps/desktop/web`）

在 [MountsPage.tsx](../apps/desktop/web/src/pages/MountsPage.tsx) 中分为上下两个清晰区块：

1. **云盘存储源管理（上方）**：
   - 夸克网盘卡片展示：账号状态、会员类型、**已用/总容量进度条**、Cookie 脱敏状态与「一键测活」按钮；
   - 支持直接更新 Cookie（免删重配）。
2. **本地磁盘 / 目录挂载管理（下方，新增）**：
   - **三后端状态栏**：并排展示「方案 1：NFSv3 免驱动」「方案 2：macFUSE 原生」「方案 3：WebDAV 目录」的实时可用徽章；若 macFUSE 未安装，点击提示框可一键复制 `brew install --cask macfuse`。
   - **一键挂载表单**：下拉选择源云盘（单个夸克或全部聚合）→ 选择挂载方案 → 填写本机目录（如 `~/QuarkDrive`）→ 勾选「只读保护（推荐）」「过滤 macOS 隐藏文件」「启动时自动挂载」→ 点击「立即挂载」。
   - **活跃挂载列表**：显示本地路径、方案标签、状态灯，提供「在访达打开」「复制路径」「卸载」操作。

---

## 7. 关键工程边界与风险缓解

| 风险点 | 潜在后果 | 设计级缓解措施 |
| :--- | :--- | :--- |
| **非正常退出（`kill -9` / 断电）导致僵尸挂载** | 目标目录处于失效挂载状态，访达卡顿或下次挂载报 `Resource busy` | ① 正常退出信号（`SIGINT`/`SIGTERM`/托盘退出）自动执行 `unmount_all()`；② 下次挂载前检测目标目录是否已是残留失效挂载，提供界面一键「强制清理卸载」（`diskutil unmount force`） |
| **macOS 访达写入 `._*` 与 `.DS_Store`** | 污染夸克网盘或触发大量 404 请求导致风控 | 默认只读模式 + `noise_filter` 拦截全部 macOS 系统隐藏文件 |
| **夸克直链过期或 `412` 拒绝访问** | 播放 4K 视频 15 分钟后卡顿或拖进度条失败 | `allow_302 = false` 始终由本机携带 `Cookie/UA/Referer` 代理；直链缓存 10 分钟；遇 `403/410/412` 自动刷新直链并无感重试 1 次 |
| **Cookie 长时间运行后 `__puus` 刷新丢失** | 重启后夸克掉线 | 统一响应拦截 `Set-Cookie`，变更后即时回写 SQLite；遇到未登录码主动向 UI 推送 `CookieExpiring` 告警 |
| **普通用户权限执行 `mount_nfs` / `mount_webdav` 限制** | macOS 某些系统配置下可能需要特定选项 | 落地前在当前 macOS 27.3.1 真机环境直接实测 `mount_nfs` 与 `mount_webdav` 挂载/卸载流程，固化经过实测的参数组合 |

---

## 8. 分阶段研发与验收路线

| 阶段 | 交付内容 | 可执行验收标准 |
| :--- | :--- | :--- |
| **Milestone 1：夸克驱动闭环** | 完整实现 `QuarkProvider`（`/member`、`/file/sort` 翻页、`/file/download` 缓存+412重试、Range 流式读取、`Set-Cookie` 持久化回写、基础目录增删改）+ Mock HTTP 集成测试 | ① `cargo test -p provider-quark` 覆盖分页、412 重试、`__puus` 续期回写全部通过；<br/>② 填入真实夸克 Cookie 后，可在 Web 控制台浏览目录并通过 `/stream/...` 流畅拖动播放视频，无 `412` 报错 |
| **Milestone 2：统一挂载核心 + 方案 1 & 方案 3** | 实现 `crates/mount` 的 `InodeTable`、`noise_filter`、`LocalMountManager`、`NfsBackend`（`nfsserve 0.11`）与 `WebDavOsMountBackend`（`mount_webdav`） | 在本机 macOS 启动 Daemon，分别通过方案 1（NFSv3）与方案 3（WebDAV）将测试源挂载到真实本地临时目录，通过终端 `ls` / `cat` / 字节区间读取验证通过并干净卸载无残留 |
| **Milestone 3：方案 2（macFUSE）** | 引入 `fuser 0.23` 实现 `FuseBackend`（`lookup`/`getattr`/`readdir`/`read`/`statfs` + 读写保护）及环境探测 | ① 无 macFUSE 环境下 `cargo check --workspace && cargo test --workspace` 零报错编译通过；<br/>② 未安装 macFUSE 时探测返回准确状态与安装指引；安装 macFUSE 后可直接挂载到本地目录 |
| **Milestone 4：全栈交互与桌面端整合** | 打通 Gateway `/api/v1/os-mounts*`、Tauri Commands、Daemon CLI 参数、`os_mounts` 持久化表与 React 19「本地磁盘/目录挂载」面板 | 桌面端 `pnpm tauri dev` 与无头 Daemon 均可一站式完成：粘贴夸克 Cookie → 测活显示容量 → 选择 NFSv3 / macFUSE / WebDAV → 一键挂载到本地目录 → 访达正常浏览 → 一键卸载 |
