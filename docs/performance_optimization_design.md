# `clouddrive-rs` 性能优化与高阶能力规划设计文档

> 所属项目：`clouddrive-rs`  
> 文档定位：在已完成核心 VFS 引擎、夸克原生读写驱动、三套本地挂载（NFSv3 / macFUSE / WebDAV）以及基础分块预读的基础上，吸收成熟产品 `/Applications/CloudDrive.app`（v1.2.6）的工程实践，系统规划 **读缓冲与预读、分段磁盘缓存、分层元数据缓存、并行传输与上传管线、网络防风控与显式预读协议** 的全链路优化设计。  
> 文档范围：仅规划与设计，不直接执行代码修改；待确认具体分期后按阶段实施。

---

## 1. 背景、现状诊断与优化目标

### 1.1 当前底座与已识别的 6 大瓶颈

当前 `clouddrive-rs` 已打通基础闭环（4 MiB `ChunkCache` + Singleflight + 可取消 2 秒空闲预读 + `mount_nfs readahead=2` + 夸克 PC 客户端 UA 与 5 步上传），但在真实桌面日常使用（访达浏览大型夸克影音库、大文件拖拽/播放、多文件批量上传）中，对照 `CloudDrive.app` 的成熟实现，仍存在 6 类典型瓶颈：

| 编号 | 瓶颈现象 | 当前代码落点 | 根本原因与影响 |
| :--- | :--- | :--- | :--- |
| **B1** | 访达缩略图 / QuickLook / MP4 尾索引随机小读造成 **64× 读放大** 与首字节延迟 | `crates/vfs-core/src/chunk_cache.rs`、`model.rs` | `CachePolicy` 仅支持固定 4 MiB 分块；读 64 KiB 头部或 `moov` 尾索引也要拉完整个 4 MiB，非会员/慢速链路下首帧卡顿且浪费流量 |
| **B2** | 大视频顺序读单连接吞吐受限，且多个网盘争抢同一全局内存池 | `crates/vfs-core/src/engine.rs`、`chunk_cache.rs` | 全局仅一个 128 MiB `moka` 内存缓存，缺少按云盘隔离的缓冲池配额、顺序并发拉流线程数与字节级带宽限速 |
| **B3** | 磁盘缓存重启即“失忆”，且无法按目录精细控制与切换淘汰策略 | `crates/vfs-core/src/chunk_cache.rs` (`DiskIndex`) | `DiskIndex` 仅存在于内存，重启后已落盘 `.chunk` 既无法命中也不被 LRU 清理；仅支持挂载级统一配置，无法按子目录继承或选用 `LargestFirst` 淘汰 |
| **B4** | 归档目录频繁过期重刷，写操作触发整盘元数据清空抖动 | `crates/vfs-core/src/meta_cache.rs`、`engine.rs` | 仅挂载级单一 `meta_ttl_secs`（300s），影视库无法设长 TTL；`delete`/`rename` 清空整盘缓存，且 SQLite 缺少条目上限与定期 `VACUUM` 维护 |
| **B5** | 批量上传算哈希阻塞网络上传、无并发上限与任务优先级、缺少大文件并行落盘下载 | `crates/vfs-core/src/upload_queue.rs` | `UploadQueue` 直接 `tokio::spawn` 无并发控制，秒传预检与大文件分片上传耦合；无带宽限速、无上传防抖配置与前台优先级插队 |
| **B6** | API 控制面与 CDN 数据面代理/限流耦合，源短暂故障缺少熔断保护 | `crates/vfs-core/src/middleware.rs`、`crates/providers/quark/src/client.rs` | 无法做到“API 走代理、CDN 数据直连”；单一网盘鉴权失效或触发 429 时访达风暴反复重试加剧风控；缺少供播放器精准控流的显式预读接口 |

### 1.2 量化优化目标（SLO）

| 指标维度 | 当前基线 | 优化后目标 | 验证手段 |
| :--- | :--- | :--- | :--- |
| **随机小读放大倍率**（64 KiB 头/尾探测） | 64×（拉取整块 4 MiB） | **≤ 4×**（按 `min_read_length = 256 KiB` 起步） | `ChunkCache` 单元测试 + 字节计数对比 |
| **顺序流吞吐与首帧起播** | 单块 4 MiB 串行冷启动 | 256 KiB 首块秒出 + 连续流自动升档 1→4 MiB + 多线程前瞻拉流 | 真实大视频（>500 MB）起播与拖动测试 |
| **取消/中断后拖尾流量** | 2 秒内中止预读，内核保留 ~1 MiB | 保持 ≤ 2 秒中止 + 显式 Hint 0ms 撤销 + 磁盘缓存不写入被取消残块 | 断连/取消单元测试 + 抓包观测 |
| **重启后磁盘缓存复用率** | 0%（内存 `DiskIndex` 丢失） | **100% 索引恢复** + 自动清理孤儿 `.tmp` 文件 | 模拟进程重启单测 |
| **归档目录浏览 API 消耗** | 每 5 分钟全量重拉 `/file/sort` | 按目录设长 TTL / `0` 永不过期，日常浏览 **0 上游 API 请求** | `MetaCache` 单测 + 请求计数 |
| **批量混合上传秒传响应** | 被慢速大文件占用队列 | 预处理池独立算哈希，**秒传文件秒级完成**，不被大文件阻塞 | `UploadQueue` 两阶段管线单测 |

---

## 2. 总体优化架构与兼容原则

### 2.1 优化后核心架构全景

```mermaid
flowchart TB
    subgraph Clients["消费者与接入层"]
        OS["本地挂载<br/>NFSv3 (readahead=2) / macFUSE / WebDAV"]
        HTTP["HTTP Range / .strm / Web 控制台"]
        Player["播放器 / 外部客户端<br/>(显式 Prefetch Hint API)"]
    end

    subgraph ReadEngine["读缓冲与缓存引擎 (vfs-core)"]
        Adaptive["AdaptiveReadEngine<br/>Probe(256K) → Stream(1M→4M)<br/>按云盘独立内存池 + 2s 空闲看门狗"]
        HintMgr["PrefetchHintManager<br/>显式范围预读 + TTL + hint_id 精准取消"]
        DiskCache["SegmentedDiskCache<br/>SQLite 持久索引 + 启动恢复<br/>目录树规则继承 + LRU/大优先/小优先"]
    end

    subgraph MetaEngine["分层元数据引擎 (vfs-core)"]
        TierMeta["MetaCache<br/>按目录独立 TTL (folder_properties)<br/>局部子树失效 + 条目上限 + 定期 VACUUM"]
    end

    subgraph TransferEngine["传输与写管线 (vfs-core)"]
        Stage1["Stage 1: 预处理池<br/>(max_preprocess_tasks)<br/>MD5/SHA1 计算 + 秒传预检"]
        Stage2["Stage 2: 上传执行池<br/>(max_process_tasks)<br/>按来源优先级调度 + 字节限速"]
        ParDown["ParallelDownloader<br/>大文件多线程分片落盘 + .progress 断点续传"]
        Spool["CopySpool (P2)<br/>跨云复制哈希阶段临时落盘复用"]
    end

    subgraph NetLayer["网络、代理与风控层"]
        SplitProxy["SplitProxyClient<br/>api_proxy / data_proxy 分离 + force_ipv4"]
        Throttle["BandwidthThrottle + SplitRateLimit<br/>控制面/数据面分流限速 + 全局字节令牌桶"]
        Breaker["SourceAvailabilityTracker<br/>源不可用宽限期熔断 + 实时事件告警"]
    end

    OS --> Adaptive
    OS --> TierMeta
    HTTP --> Adaptive
    Player -. "POST/DELETE /api/v1/prefetch" .-> HintMgr
    HintMgr --> Adaptive
    Adaptive --> DiskCache
    Adaptive --> Throttle
    OS --> Stage1
    Stage1 --> Stage2
    Stage2 --> Throttle
    ParDown --> Throttle
    Spool --> Stage1
    TierMeta --> Breaker
    Throttle --> Breaker
    Breaker --> SplitProxy
```

### 2.2 设计约束与兼容性原则
1. **零破坏平滑升级**：所有新增到 `MountConfig`、`CachePolicy`、`MiddlewareConfig` 的字段均加 `#[serde(default)]`，老用户 SQLite 中已保存的 JSON 自动补全默认值；新增数据库表统一放进 `crates/vfs-core/migrations/0003_perf_rules.sql`（仅 `CREATE TABLE IF NOT EXISTS`）。
2. **双端同核零分叉**：全部核心能力沉淀在 `crates/vfs-core` 与 `crates/providers/*`，Tauri 桌面版和 `clouddrive-daemon` 无头守护进程共享同一套配置模型与 API。
3. **资源有界、绝不 OOM**：所有内存池、磁盘缓存、预处理/上传队列、预读任务都必须有硬上限与取消/淘汰路径。

---

## 3. 六大优化模块详细设计

### 模块 A（P0）：自适应读长 + 单云盘多线程缓冲池

#### 3.1.1 解决的问题
当前 [chunk_cache.rs](../crates/vfs-core/src/chunk_cache.rs) 对所有读请求统一按 4 MiB 对齐拉取：
- QuickLook 读一个 2 GB MP4 的前 64 KiB 和后 64 KiB（`moov` 原子）就会触发 **8 MiB** 下载；
- 顺序拷贝/播放 4K 高码率原画时，前瞻预读和主读路径缺少明确的“探测期 → 顺序流期”切换与按云盘隔离的内存配额。

#### 3.1.2 核心机制设计
1. **扩展配置模型 `ReadBufferConfig`（嵌入 `CachePolicy`）**：
   - `min_read_length_bytes: u64`（默认 `256 KiB`）：探针/随机读步长；
   - `default_read_length_bytes: u64`（默认 `1 MiB`）：进入顺序读初期的步长；
   - `max_read_length_bytes: u64`（默认 `4 MiB`）：稳定顺序大流步长（与现有 `chunk_size_bytes` 对齐）；
   - `session_gap_bytes: u64`（默认 `512 KiB`）：两次读取偏移差落在该阈值内且向前推进，则判定为同一连续读会话；
   - `max_download_threads: usize`（默认 `4`）：单个挂载点/云盘允许并行拉取数据块的最大线程/协程数；
   - `max_buffer_pool_bytes: u64`（默认 `128 MiB`）：该云盘独立的内存块缓冲池上限（取代全局单一共享池，避免慢网盘挤占热网盘）。

2. **自适应读长状态机（按 `(mount_id, node_id)` 维护 `ReadSessionState`）**：

```mermaid
stateDiagram-v2
    [*] --> Probe : 首次读取或大幅随机 Seek\n(偏移跳跃 > session_gap)
    Probe : 探针态\n块大小 = min_read_length (256 KiB)\n不触发后台预读
    Probe --> Warmup : 连续向前推进 2 次\n(如 0→256K→512K)
    Warmup : 预热态\n块大小 = default_read_length (1 MiB)\n后台预读 1 块
    Warmup --> Streaming : 连续推进 ≥ 2 MiB
    Streaming : 稳定顺序流态\n块大小 = max_read_length (4 MiB)\n并发预读 min(read_ahead_chunks, max_download_threads - 1)
    Warmup --> Probe : 大幅 Seek (> session_gap)
    Streaming --> Probe : 大幅 Seek (> session_gap)
    Warmup --> IdleEvict : 前台空闲 > 2s 或流提前 Drop
    Streaming --> IdleEvict : 前台空闲 > 2s 或流提前 Drop
    IdleEvict : 立即 abort 全部后台预读\n清理会话态，释放缓冲槽位
    IdleEvict --> [*]
```

3. **细粒度区间缓存与 4 MiB 主块协同**：
   - **探针态（256 KiB）**：数据仅存入**轻量内存热区间表**（按 `(mount_id, node_id, 256 KiB, block_idx)`，短 TTL 如 120s，默认不落盘避免产生海量小文件碎片），既满足 QuickLook / MP4 头尾反复探测零回源，又绝不放大成 4 MiB；
   - **升档至 1 MiB / 4 MiB 顺序态**：切回标准大块存储并接入磁盘缓存（若命中目录缓存规则）；当顺序读推进经过曾拉取过的 256 KiB 探针块时，可直接复用内存字节或自然过渡到下一个 4 MiB 对齐边界。
4. **单云盘独立缓冲池与状态可观测**：
   - `ChunkCache` 内部从单个 `memory: Cache` 演进为 `mount_pools: RwLock<HashMap<String, MountBufferPool>>`，按 `mount_id` 独立设置 `max_capacity = policy.max_memory_bytes` 与专属并发读信号量 `Semaphore(max_download_threads)`；
   - 新增下载器状态枚举 `DownloaderState::{Idle, RequestingData, Readahead, Error}`，供前端状态页实时观测活跃下载线程数与缓冲池水位。

---

### 模块 B（P0）：分段磁盘缓存增强、重启索引恢复与按目录规则继承

#### 3.2.1 解决的问题
1. 当前 `ChunkCache.disk_index` 仅在内存中维护：进程重启后 `cache/` 目录里的 `.chunk` 文件成为“失忆僵尸”，既不会命中缓存，也不会计入 `max_disk_bytes` 淘汰配额。
2. 所有目录共享同一份挂载级 `CachePolicy`，用户无法做到“`/夸克/电影` 开启 10 GB 磁盘缓存（仅缓 `mp4, mkv`），`/夸克/临时文件` 禁用缓存”。
3. 淘汰策略仅有单一 LRU，看一部 30 GB 蓝光原盘会把之前缓存的上百份常用小文档/音乐全部挤出。

#### 3.2.2 核心机制设计
1. **持久化分段索引 + 启动异步校准**：
   - 新增 SQLite 表 `disk_cache_segments` 记录 `(cache_key, mount_id, node_id, virtual_path, chunk_size, chunk_idx, file_path, byte_size, last_access_unix, created_at_unix)`；
   - 引擎启动时后台异步加载索引并校验磁盘文件是否存在、清理未完成的 `.tmp` 残片，支持扫描状态查询（`scanning / completed`）；
   - 写入采用原子 `write(.tmp) -> rename(.chunk) -> upsert SQLite`，保证异常断电不产生损坏缓存块。
2. **目录树级缓存规则继承（`FolderCacheRule`）**：
   - 新增 SQLite 表 `folder_cache_rules`：
     - `mount_id`、`folder_path`（规范化虚拟路径，如 `/影视库/4K`）
     - `enabled: bool`
     - `min_file_size_bytes: u64`、`max_file_size_bytes: u64`
     - `extension_filter_mode: disabled | include | exclude`、`extensions: Vec<String>`
   - **解析算法（最长前缀继承）**：查找文件 `/影视库/4K/动作/a.mkv` 的生效规则时，沿祖先路径 `/影视库/4K/动作` → `/影视库/4K` → `/影视库` → `/` 向上匹配第一条命中记录，并返回 `inherited_from: Option<String>` 供 UI 清晰展示；若均未配置，回退至 `MountConfig.cache_policy`。
3. **三种可切换磁盘淘汰策略（`EvictionStrategy`）**：
   - `Lru`（默认）：优先移除 `last_access_unix` 最久未读的分段；
   - `LargestFirst`：按所属文件累计缓存体积降序（同体积按 LRU），优先淘汰占用空间最大的巨型文件，保护小文件/高频热数据；
   - `SmallestFirst`：优先淘汰零散小文件，保护大视频热段。
   - 全局磁盘缓存总上限 `disk_cache_max_bytes` 统一控制，淘汰时同步删除物理文件与 `disk_cache_segments` 记录，并统计 `evicted_segments`。

---

### 模块 C（P1）：分层目录元数据缓存与局部精准失效

#### 3.3.1 解决的问题
1. 夸克网盘 `/file/sort` 是最容易触发风控与限流的接口；影视归档目录几个月不变，却每 5 分钟失效重拉。
2. 当前 `delete` / `rename` 调用 `meta_cache.invalidate_mount(mount_id)`，删一个文件会把整盘几千个已缓存目录全部清空，紧接着访达浏览其他目录全变成冷启动。

#### 3.3.2 核心机制设计
1. **按目录独立 TTL（`folder_properties` 表）**：
   - 字段：`(mount_id, folder_path, dir_cache_ttl_secs, updated_at)`；
   - 约定：`dir_cache_ttl_secs == 0` 表示**永不按时间过期**（仅当写操作发生或用户手动点击“刷新/过期目录缓存”时才回源）；
   - 解析顺序：当前目录规则 → 最近祖先目录规则 → 挂载点默认 `meta_ttl_secs`。
2. **局部精准失效替代整盘清空**：
   - `delete(mount_id, virtual_path)`：
     - 若被删目标是**普通文件**：仅从父目录 `dir_cache` / SQLite 中移除该节点 + 清除该文件 `path_cache` 与 `recent_children` 中同名条目，**保留同挂载点其他所有已缓存目录**；
     - 若被删目标是**目录**：仅清除该目录前缀下的 `path_cache` / SQLite 子树，并从父目录移除该目录节点；
   - `rename(mount_id, old_path, new_name)`：同理，更新父目录中该节点名称，对目录重命名仅失效该旧前缀子树，不再整盘清空。
3. **元数据持久化治理**：
   - 限制 `vfs_nodes` 最大条目数（默认 `200_000`，超出按 `cached_at` 最旧批次淘汰）；
   - 提供手动 `POST /api/v1/cache/meta/expire`（按挂载或按目录路径强制过期）与 `POST /api/v1/cache/meta/vacuum`（SQLite `VACUUM` 整理碎片，并支持每周后台自动执行一次）。

---

### 模块 D（P1）：两阶段上传管线、优先级调度与大文件并行下载拷贝

#### 3.4.1 解决的问题
当前 [upload_queue.rs](../crates/vfs-core/src/upload_queue.rs) 存在四个短板：
1. 每次 `enqueue_upload` 直接 `tokio::spawn`，批量拖入 500 个文件会同时拉起 500 个上传协程打爆内存、文件句柄与夸克风控；
2. 计算整文件 MD5/SHA1（磁盘密集型）与 OSS 分片上传（网络密集型）混在同一个阶段，大文件慢速上传会堵死小文件秒传；
3. 缺少全局/单方向字节限速（上传打满家宽上行会导致整个网络卡顿）与任务优先级（后台批量任务阻塞前台挂载写入）；
4. 缺少面向“主动下载到本地 / 大文件复制”的多线程断点续传下载器。

#### 3.4.2 核心机制设计
1. **两阶段并发解耦上传管线**：
   - **Stage 1：预处理信号量（`max_preprocess_tasks`，默认 `2`）**
     - 负责计算文件哈希（MD5/SHA1）与云端预检/秒传（例如在 `StorageProvider` 中新增可选 `prepare_upload` 扩展方法，未实现时平滑降级为直接进入 Stage 2）；
     - 命中云端秒传的文件在 Stage 1 **直接标记 `Completed` 并回调缓存回填**，不占用网络上传槽位。
   - **Stage 2：网络上传信号量（`max_process_tasks`，默认 `3`）**
     - 仅承载未命中秒传的真实分片上传任务；
     - 内部由优先队列（`BinaryHeap`）驱动，优先级顺序可配置（默认：`MountWrite(0) > Copy(1) > ManualUpload(2) > Backup(3)`，同优先级按 FIFO）。
2. **上传防抖与过滤规则可配置化**：
   - 将当前 `nfs.rs` 中硬编码的 `1200ms` 写入防抖与 `noise_filter.rs` 的过滤列表升级为系统可配置项：`upload_delay_ms`（默认 1200ms）与 `upload_ignored_extensions`（如 `tmp, part, crdownload`），兼顾编辑器连续保存合并与防脏文件上传。
3. **全局字节限速器（`BandwidthThrottle`）**：
   - 基于异步令牌桶实现 `max_download_speed_kbps` 与 `max_upload_speed_kbps`（`0` 表示不限速），挂载在流式读与分片上传的字节流包装层，实时生效且支持运行时热修改。
4. **大文件并行落盘下载器（`ParallelDownloader`）**：
   - 适用于 Web UI/API 主动触发的“下载到本地目录”任务（及后续批量拷贝）：
     - 将目标文件按固定分片（如 8 MiB）划分为 `num_chunks`，由 `max_download_threads` 个 worker 并行调用 `provider.read_range` 并使用 `pwrite` 写入预分配目标文件；
     - 配套写入轻量 `.cdprogress` JSON/二进制位图 sidecar 记录已完成分片；
     - 断网/暂停/重启后自动读取 sidecar **仅重传未完成分片**，全部完成后校验并删除 sidecar。
5. **批量扫描高/低水位背压（为后续自动备份/批量同步预留）**：
   - 当待处理任务数达到 `queue_high_water`（如 2000）时暂停目录扫描器，消费回落到 `queue_low_water`（如 500）后自动恢复，确保扫描几十万文件不 OOM。

---

### 模块 E（P1）：网络代理分流、分接口限流与源不可用熔断

#### 3.5.1 解决的问题
1. 夸克等国内云盘在部分网络环境下，控制面 API（登录/鉴权）与 CDN 数据面需要不同路由；若用户电脑开了全局代理，大文件流量绕代理既慢又费流量。
2. 当前 `RateLimitLayer` 对所有操作共用同一个令牌桶，且无源故障熔断机制：一旦 Cookie 过期或触发 429，macOS 访达会瞬间发出几十次重试请求加剧风控。

#### 3.5.2 核心机制设计
1. **双代理 + IPv4 配置（`ProviderNetworkConfig`）**：
   - 在驱动配置中支持独立配置 `api_proxy: Option<ProxyConfig>`（用于登录/列目录/取链/上传元数据）与 `data_proxy: Option<ProxyConfig>`（用于 CDN 分片下载与 OSS 分片直传，默认直连 `None`），以及 `force_ipv4: bool`（解决部分宽带 IPv6 到国内网盘 CDN 丢包/慢速问题）与 `read_timeout_secs: u64`（默认 30s）；
   - `QuarkClient` 内部拆分为 `api_http: reqwest::Client` 与 `data_http: reqwest::Client` 两个连接池。
2. **控制面 / 数据面分流限流**：
   - 控制面（`list_dir` / `stat` / `resolve_download` / `create_dir` / `rename` / `delete`）采用独立较严 QPS 桶（如默认 8 QPS），保护账号不触发夸克接口风控；
   - 数据面（`read_range`）仅受 `max_download_threads` 并发流信号量（已修复为流全生命周期持有）+ 全局 `BandwidthThrottle` 字节限速约束，不与浏览目录互相抢占 QPS 令牌。
3. **源不可用宽限期熔断（`SourceAvailabilityTracker`）**：
   - 按 `mount_id` 追踪连续致命故障：
     - 命中 `AuthExpired`（401 / 31001）或连续 N 次（默认 5 次）网络不可达/429 时，将源标记为 `Degraded / Unavailable`，开启短时冷却熔断窗口（如 `grace_secs = 15s`）；
     - 熔断窗口内的重复读/列目录请求直接快速失败（不继续打上游），并通过 `VfsEvent::SourceStateChanged` 推送桌面通知；
     - 冷却到期后进入半开探活（放行 1 次请求），成功即自动恢复，或用户更新 Cookie 后立即重置熔断态。

---

### 模块 F（P2，远期高阶）：显式范围预读协议、跨云 `CopySpool` 与协议层优化

1. **显式范围预读 Hint API（REST + gRPC）**：
   - 接口：
     - `POST /api/v1/prefetch`（参数：`mount_id`, `path`, `ranges: [{start, end}]`, `ttl_secs`）→ 返回 `{ hint_id, accepted_ranges, rejected_ranges }`；
     - `DELETE /api/v1/prefetch/{hint_id}` → 立即中止对应预读协程；
     - `GET /api/v1/prefetch` → 查看当前全部活跃预读 Hint；
   - 在 `proto/vfs.proto` 同步定义 `PrefetchFileRanges` / `CancelFilePrefetch` / `GetActivePrefetchHints`，供外接播放器或自研视频预览器精准声明起播与拖动预读窗口，彻底告别“盲猜预读”。
2. **跨云复制 `CopySpool` 临时落盘复用**：
   - 实现网盘 A → 网盘 B 复制时，针对需要预先算整文件 MD5/SHA1 才能上传/秒传的目标网盘（如夸克），在算哈希阶段边从源网盘流式读取边写入 `<data_dir>/spool/<task_id>.tmp`；
   - 若命中目标网盘秒传，直接删临时文件；若未命中秒传，上传阶段直接读本地临时文件，**节省 50% 下行流量与耗时**；启动前检查本地剩余磁盘空间，空间不足自动回退双读流式。
3. **挂载与协议层高阶减载**：
   - macFUSE 后端按 `fuser` 支持能力逐步补齐 `readdirplus`（若支持）与更细粒度属性 TTL 调优；
   - 预留可选压缩包只读虚拟挂载（ZIP/ISO 远程 Range 索引）扩展点。

---

## 4. 数据模型、SQLite 迁移与接口变更清单

### 4.1 SQLite 迁移草案（`crates/vfs-core/migrations/0003_perf_rules.sql`）

```sql
-- 全局系统性能与限速设置（单行 KV 持久化）
CREATE TABLE IF NOT EXISTS system_settings (
    key TEXT PRIMARY KEY NOT NULL,
    value_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

-- 按目录树继承的磁盘缓存精细规则
CREATE TABLE IF NOT EXISTS folder_cache_rules (
    mount_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    min_file_size_bytes INTEGER NOT NULL DEFAULT 0,
    max_file_size_bytes INTEGER NOT NULL DEFAULT 0,
    extension_filter_mode TEXT NOT NULL DEFAULT 'disabled',
    extensions_json TEXT NOT NULL DEFAULT '[]',
    updated_at TEXT NOT NULL,
    PRIMARY KEY (mount_id, folder_path)
);

-- 按目录独立覆盖的元数据 TTL 与属性
CREATE TABLE IF NOT EXISTS folder_properties (
    mount_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    dir_cache_ttl_secs INTEGER,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (mount_id, folder_path)
);

-- 磁盘分段缓存持久化索引（重启可恢复、支持三种淘汰策略）
CREATE TABLE IF NOT EXISTS disk_cache_segments (
    cache_key TEXT PRIMARY KEY NOT NULL,
    mount_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    virtual_path TEXT NOT NULL,
    chunk_size INTEGER NOT NULL,
    chunk_idx INTEGER NOT NULL,
    file_path TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    last_access_unix INTEGER NOT NULL,
    created_at_unix INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_disk_cache_segments_lru
    ON disk_cache_segments (last_access_unix ASC);

CREATE INDEX IF NOT EXISTS idx_disk_cache_segments_file
    ON disk_cache_segments (mount_id, node_id);
```

### 4.2 核心配置结构体增量（均保持 `#[serde(default)]` 向后兼容）

| 位置 | 结构体 / 枚举 | 关键新增字段 | 默认值 |
| :--- | :--- | :--- | :--- |
| `crates/vfs-core/src/model.rs` | `CachePolicy` | `min_read_length_bytes` / `default_read_length_bytes` / `session_gap_bytes` / `max_download_threads` | `256 KiB` / `1 MiB` / `512 KiB` / `4` |
| `crates/vfs-core/src/model.rs` | `EvictionStrategy` | `Lru` / `LargestFirst` / `SmallestFirst` | `Lru` |
| `crates/vfs-core/src/model.rs` | `SystemPerformanceSettings` | `max_preprocess_tasks` / `max_process_tasks` / `max_download_speed_kbps` / `max_upload_speed_kbps` / `upload_delay_ms` / `disk_cache_eviction_strategy` / `max_meta_entries` | `2` / `3` / `0` / `0` / `1200` / `Lru` / `200_000` |
| `crates/vfs-core/src/model.rs` | `ProviderNetworkConfig` | `api_proxy` / `data_proxy` / `force_ipv4` / `read_timeout_secs` | `None` / `None` / `false` / `30` |
| `crates/vfs-core/src/model.rs` | `TransferTask` | `operator_type` (`mount_write` / `copy` / `manual_upload` / `download`) / `priority` | `manual_upload` / `1` |
| `crates/vfs-core/src/model.rs` | `CacheStats` | `probe_memory_entries` / `active_prefetch_tasks` / `disk_evicted_segments` / `disk_scan_completed` / `eviction_strategy` | 实时聚合 |

### 4.3 REST API / Tauri IPC / 前端页面增量清单

| 分类 | 接口路径 / Command | 用途 |
| :--- | :--- | :--- |
| **系统性能设置** | `GET / PUT /api/v1/settings/performance` | 读取/热更新限速、预处理/上传并发、上传防抖延迟、磁盘淘汰策略 |
| **目录磁盘缓存规则** | `GET / PUT / DELETE /api/v1/cache/folder-rules` | 管理按目录树继承的磁盘缓存规则，返回有效规则与 `inherited_from` |
| **目录 TTL 与维护** | `GET / PUT / DELETE /api/v1/meta/folder-ttl`、`POST /api/v1/meta/expire`、`POST /api/v1/meta/vacuum` | 按目录配置 TTL、局部/全量过期、SQLite 碎片清理 |
| **并行下载任务** | `POST /api/v1/transfers/download-local`、`POST /api/v1/transfers/{id}/pause\|resume\|cancel` | 发起多线程断点续传下载到本地，支持暂停/恢复/取消 |
| **显式预读（P2）** | `POST / GET /api/v1/prefetch`、`DELETE /api/v1/prefetch/{hint_id}` | 外部播放器申报/查询/取消显式范围预读 |

**前端 UI 增量落点（保持现有 5 页结构不膨胀）**：
- [SettingsPage.tsx](../apps/desktop/web/src/pages/SettingsPage.tsx)：新增“性能与传输限制”卡片（上下行限速、预处理/上传并发数、上传防抖延迟、磁盘淘汰策略、SQLite 一键清理）。
- [MountsPage.tsx](../apps/desktop/web/src/pages/MountsPage.tsx)：单存储源高级折叠区新增“读缓冲参数（最小/默认/最大读长、下载线程数、缓冲池大小）”与“API / 数据分离代理 + 强制 IPv4”。
- [TransfersCachePage.tsx](../apps/desktop/web/src/pages/TransfersCachePage.tsx)：新增“按目录磁盘缓存规则”与“按目录 TTL”管理表格、分段数/淘汰统计展示、传输任务暂停/取消操作。
- [BrowserPage.tsx](../apps/desktop/web/src/pages/BrowserPage.tsx)：文件夹右键/操作栏提供“设置此目录缓存规则 / TTL”和“高速并行下载到本地”快捷入口。

---

## 5. 分阶段实施路线图与验收标准

为控制单次改动风险、每阶段都能交付立即可感知的体验提升，建议拆分为 **3 个独立可验收的 Phase**：

### Phase 1（P0 · 读体验与磁盘缓存质变）—— 强烈建议优先实施
- **范围**：
  1. `AdaptiveReadEngine`：实现 `Probe (256 KiB) → Warmup (1 MiB) → Streaming (4 MiB)` 自适应读长状态机 + 按云盘隔离内存缓冲池；
  2. `SegmentedDiskCache`：落地 `0003_perf_rules.sql` 中的 `disk_cache_segments` 与 `folder_cache_rules`，实现重启索引恢复、目录树规则继承及 `LRU / LargestFirst / SmallestFirst` 三种淘汰策略；
  3. 对应基础 API 与 `SettingsPage` / `TransfersCachePage` 可视化配置。
- **验收标准**：
  - 单元测试：单测验证 64 KiB 随机头/尾读仅拉取 256 KiB（放大 ≤ 4×）且不触发后台预读；连续读跨 2 MiB 后自动升档 4 MiB 并并发预读；模拟重启后磁盘分段 100% 命中；三种淘汰策略各自按预期踢出正确分段；子目录继承并覆盖父目录规则。
  - 真实 macOS NFSv3 验证：打开含多个大 MP4 的目录并拖动播放，验证小探测流量显著下降、起播与拖动顺滑、停止/取消后 2 秒内网络归零。

### Phase 2（P1 · 元数据分级与传输管线升级）
- **范围**：
  1. `folder_properties` 按目录独立 TTL + `delete/rename` 局部精准失效 + SQLite `VACUUM` 维护；
  2. `UploadQueue` 升级为两阶段管线（预处理池 + 上传池 + 来源优先级队列）+ 全局字节令牌桶限速 + 可配置上传防抖；
  3. `ParallelDownloader` 多线程分片下载到本地（含 `.cdprogress` 断点续传）。
- **验收标准**：
  - 单元测试：验证 `ttl=0` 目录永不自动过期；删单文件不清空兄弟目录缓存；混合提交 1 个慢速大文件 + 3 个可秒传文件时，秒传文件在预处理池直接完成不被阻塞；全局限速器实际速率落在目标阈值 ±15% 内；并行下载中途模拟中断后再次启动仅重拉未完成分片且最终 SHA-256 一致。

### Phase 3（P1/P2 · 网络防风控与高阶能力）
- **范围**：
  1. `ProviderNetworkConfig`：API 代理 / 数据代理分离 + `force_ipv4` + 控制面/数据面分流限流；
  2. `SourceAvailabilityTracker`：源不可用熔断宽限期与前端事件通知；
  3. 显式预读 Hint API（REST + gRPC `proto/vfs.proto`）与跨云复制 `CopySpool` 临时落盘复用。
- **验收标准**：
  - 单元测试：验证 `QuarkClient` 的 API 请求走 `api_proxy`、CDN 下载走 `data_proxy`（或直连）；连续 5 次 401/故障触发熔断，冷却期内快速失败不打上游；显式 `PrefetchFileRanges` 可按 `hint_id` 精准取消；`CopySpool` 跨云复制验证源端仅被下载 1 次。

---

## 6. 风险评估与回退策略

| 风险点 | 影响与原因 | 缓解与回退方案 |
| :--- | :--- | :--- |
| **自适应读长边界拼接错位** | 256 KiB 探针块与 1 MiB / 4 MiB 顺序块若索引混用，可能导致偏移错乱或重复缓存 | 探针层与大块层采用独立 `ChunkKey`（键中包含 `chunk_size`），切片统一以绝对字节偏移 `[start, end)` 计算并做全量 SHA-256 属性测试；可通过将 `min_read_length = max_read_length` 一键退回固定块模式 |
| **多线程顺序拉流触发夸克 CDN 风控** | 并发过高（如 8~16 线程同时打同一 `fid`）可能触发夸克 403/429 限速 | 默认 `max_download_threads = 4`（保守安全值），取链复用单飞 `resolve_download`，遇 429 自动降并发退避；用户可随时按云盘把线程数调回 `1` |
| **磁盘缓存重启扫描慢** | 若缓存目录积累数万块，启动同步扫描会拖慢应用打开 | 启动时采用后台异步任务校准 SQLite 与磁盘文件（不阻塞 UI/网关启动），且仅按需修正缺失条目 |
| **SQLite 并发写锁竞争 (`SQLITE_BUSY`)** | 缓存命中高频更新 `last_access_unix` 若每次同步写 SQLite 会造成写锁争用 | `last_access_unix` 在内存中高频更新，后台每 5~10 秒批量合并刷写（batch flush）到 SQLite，零热路径写锁开销 |
| **数据库迁移兼容性** | 已有用户本地 `clouddrive.db` 升级时需平滑无损 | `0003_perf_rules.sql` 全部使用 `CREATE TABLE IF NOT EXISTS`，不修改旧表列结构；配置字段全部 `#[serde(default)]` |
