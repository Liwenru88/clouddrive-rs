# CloudDrive RS 完美分层缓存与 Infuse 影视库加速规划设计文档

> **文档状态**：规划设计待确认（未改动业务代码）  
> **适用项目**：`clouddrive-rs`（Rust Cargo Workspace + Tauri v2 微内核客户端 + WebDAV / HTTP / macFUSE / NFSv3 多协议挂载网关）  
> **设计目标**：在不破坏现有「纯内存 0 落盘上传、可取消流式预读、微内核低占」架构的前提下，彻底打通 **Infuse / VidHub 影视库极速扫库、海报字幕零回源、4K 影片秒开起播、后台断点预热、前台观影自动让路与缓存一致性自愈** 的完整闭环。

---

## 0. 核心结论与收益总览

现有缓存体系针对「顺序观看单部 4K 影片」与「访达缩略图防读放大」已经非常扎实，但在 **Infuse 影视库（数百至数千部影片 + 海报/NFO/字幕 + 频繁点开详情探测 + 多片连看）** 场景下存在 7 处结构性短板：核心症结在于 **探针读（Probe）不落盘且 120 秒过期、正片与媒体元数据共用同一个磁盘淘汰池、WebDAV 网关缺少 `ETag` 与读流复用、以及缺少批量解链与可控的后台影视库预热引擎**。

本次改造以 **「物理双区磁盘池隔离（`L2-Hot` 媒体热区永不被 4K 正片冲刷） + 协议接入层零损耗 + 夸克批量解链预热 + 前台观影优先让路 + 变更即失效自愈」** 五大支柱构建完美闭环：

![CloudDrive RS 完美分层缓存与 Infuse 影视库加速全景架构](./images/perfect_cache_architecture.png)

### 改造前后量化收益预估

| 典型用户场景 | 当前实现表现 | 完美缓存改造后预期 | 关键提速来源 |
|---|---|---|---|
| **Infuse 增量扫库（1,000 部片）** | 数分钟，易触发夸克 API 频率抖动 | **< 3 秒**（变更外零回源） | SQLite 持久化（TTL=0） + WebDAV 稳定 `ETag` + 目录列举 Singleflight |
| **海报墙 / 字幕 / NFO 加载** | 2 分钟后或看完 1 部 4K 即失效重下 | **100% 本地 SSD 命中（< 10ms）** | 小资源绕过 Probe 限制直入独立 `L2-Hot` 热区，与正片物理隔离 |
| **点开 4K 电影详情 & 首帧起播** | 5～10 秒（重启后冷启动重拉首尾） | **0.5～1.2 秒**（重启后依旧秒开） | 视频首 4 MiB + 尾 2 MiB（`moov`/`Cues`）持久锁入 `L2-Hot` + 有状态 `VfsDavReadFile` |
| **批量预热 300 部电影控制面 API** | 300 次 `/file/download`（高风控） | **10 次（下降 96.7%）** | 启用夸克原生 `fids` 数组批量解链（30 个/次）并预灌直链缓存 |
| **连看 10 部 4K 原盘后重进海报墙** | 热数据被 4 GiB 单池全部挤出 | **媒体热区 0 淘汰、全量存活** | `L2-Hot` 与 `L2-Stream` 独立配额、独立目录与独立 LRU 回收 |
| **同名覆盖 / 删除文件后重读** | 可能读到旧分块残留（脏读风险） | **100% 强一致** | 写删同步 `invalidate_node` + 读盘校验 `file_mtime_unix` / `size` |
| **清理大体积正片缓存** | 仅支持清空全部（海报首尾全毁） | **一键只清正片、保留全部热区** | `purge_cache(scope)` 分池清理 + 宿主机低剩余空间红线保护 |

---

## 1. 现状深度诊断：基于源码的 7 大核心瓶颈

以下每条结论均直接追溯至当前仓库源码文件与具体行号。

### 瓶颈 1：探针态读取（`ReadStage::Probe`）强制不落盘且 120 秒即过期

- **源码证据**：
  - [chunk_cache.rs](../crates/vfs-core/src/chunk_cache.rs#L244-L249)：全局 `probe_memory` 仅 32 MiB 容量且 `time_to_live = 120s`。
  - [chunk_cache.rs](../crates/vfs-core/src/chunk_cache.rs#L409-L484)：`choose_read_stage()` 仅在 `node_size <= min_chunk (256 KiB)` 或连续读取超过 1～2 MiB 后才升格为 `Warmup`/`Streaming`；所有首包小于 1 MiB 的随机读均落入 `ReadStage::Probe`。
  - [chunk_cache.rs](../crates/vfs-core/src/chunk_cache.rs#L604-L618) 与 [chunk_cache.rs](../crates/vfs-core/src/chunk_cache.rs#L841-L845)：调用 `get_or_fetch_chunk` 时硬编码传入 `allow_disk_cache && !is_probe`，且在读盘路径直接判断 `if !is_probe { read_from_disk(...) }`。
- **对 Infuse 的直接伤害**：
  1. Infuse 刮削或进入电影详情页时，会分别读取视频**头部几十至数百 KiB** 和**尾部 `moov`/`Cues` 索引**。这两次典型跳跃读几乎 100% 触发 `ReadStage::Probe` → 永远不写 SSD、也不查 SSD，120 秒后或重启程序后必然重新回源夸克。
  2. 大量高清海报、背景图（`fanart.jpg`，通常 300 KiB～3 MiB）和 ASS/SUP 字幕（256 KiB～8 MiB）在单次读取时同样落入 `Probe`，导致海报墙反复重新下载。

### 瓶颈 2：单一 L2 磁盘池混合淘汰，4K 正片瞬间冲刷掉全部热资源

- **源码证据**：
  - [0003_perf_rules.sql](../crates/vfs-core/migrations/0003_perf_rules.sql#L35-L46)：`disk_cache_segments` 无分层标记，所有文件块混在同一张索引表中。
  - [chunk_cache.rs](../crates/vfs-core/src/chunk_cache.rs#L1401-L1443)：`write_to_disk()` 统一受单一 `global_max_disk_bytes`（默认 4 GiB）约束，超限时全池混淘。
- **对 Infuse 的直接伤害**：一部 4K Remux 电影动辄 30～60 GiB，播放 15 分钟就会把 4 GiB 磁盘池彻底灌满，将此前好不容易缓存下来的全部海报、字幕、NFO 以及视频首尾索引段全部踢出硬盘。

### 瓶颈 3：多协议网关与 macFUSE / SMB 共享存在五大损耗（直击 Infuse 全接入路径）

- **源码证据**：
  1. **WebDAV 缺失 `ETag`**：[webdav.rs](../crates/gateway/src/webdav.rs#L46-L84) 中 `VfsDavMeta` 仅实现 `len()`、`modified()`、`is_dir()`，未覆写 `DavMetaData::etag()`（默认返回 `None`）。Infuse 增量同步校验变更时失去最可靠的 `ETag` 对比依据，容易触发多余探测。
  2. **WebDAV、macFUSE 与 NFSv3 每次分片读都重走 `read_range_stream`**：[webdav.rs](../crates/gateway/src/webdav.rs#L139-L157) 的 `VfsDavReadFile::read_bytes`、[fuse.rs](../crates/mount/src/fuse.rs#L486-L545) 的 `open`/`read` 与 [nfs.rs](../crates/mount/src/nfs.rs#L528) 的 `VfsNfsAdapter::read` 均未缓存已解析节点/规则，导致 WebDAV、macFUSE、NFSv3 及 macOS `smbd`（SMB2 每次 64 KiB~1 MiB 分片读）高频重复执行 `stat()`、目录规则继承计算与 `ForegroundReaderGuard` 启停抖动（还会误触发后台预热恢复）；此外上游 `nfsserve 0.11` 默认 `fsinfo()` 存在 `rtpref = 1024 * 124` 非 2 的幂笔误，且 NFSv3 当前仅绑定 `127.0.0.1:0`，尚不支持局域网直连暴露，本机 `mount_nfs` 也未针对只读 SMB 重导出延长 `acregmin`/`acdirmin`。
  3. **macFUSE 经 macOS SMB (`smbd`) 共享的权限、并发与阻塞瓶颈**：
     - [fuse.rs](../crates/mount/src/fuse.rs#L940) 硬编码 `cfg.acl = SessionACL::Owner`（在 macFUSE 5.5 FSKit 下等价仅允许挂载者与 root），当通过 macOS「文件共享（SMB）」把挂载目录共享给 Apple TV / iPad 上的 Infuse（使用访客或其他 SMB 账号登录）时，会被 FUSE 权限校验直接拒绝；
     - [fuse.rs](../crates/mount/src/fuse.rs#L941) 仅开启 `n_threads = Some(4)` 工作线程，并发扫库或 SMB 多客户端并发读流时极易饿死 `lookup`/`getattr`；
     - [fuse.rs](../crates/mount/src/fuse.rs#L651-L724) `readdir` 未缓存属性且未提供 `readdirplus`，`smbd` 遍历目录后紧跟数百次 `lookup`/`getattr`/`getxattr`；[fuse.rs](../crates/mount/src/fuse.rs#L735-L756) 的 `statfs()` 每 60 秒**同步阻塞**调用远程 `check_mount_health()`，网盘接口抖动会直接卡住整个 SMB 共享与访达。
  4. **HTTP `/stream` 缓存命中仍多余调解链**：[http_proxy.rs](../crates/gateway/src/http_proxy.rs#L27-L30) 在代理模式下也会先调 `resolve_download()`，即使命中 `L2-Hot` 本地 SSD，直链 12 分钟过期后仍会多打一次夸克 API。
  5. **目录列举缺少 Singleflight 与空目录缓存**：[engine.rs](../crates/vfs-core/src/engine.rs#L612-L645) 中 `list_dir_by_id` 未对同目录并发回源去重；[meta_cache.rs](../crates/vfs-core/src/meta_cache.rs#L102-L105) 对空目录未记录同步时间导致反复穿透；L1 元数据容量（4,096 目录 / 65,536 节点，[meta_cache.rs](../crates/vfs-core/src/meta_cache.rs#L59-L70)）在大型万级影片库中偏紧。

### 瓶颈 4：夸克原生批量解链接口未启用

- **源码证据**：[client.rs](../crates/providers/quark/src/client.rs#L400-L413) 中夸克接口 `POST file/download` 原生支持传入 `json!({ "fids": [...] })` 并返回 `Vec<QuarkDownloadItem>`，但目前 `fetch_download_target` 每次只传单个 `[node_id]`。
- **对预热的直接伤害**：预热 300 部电影时，若逐个解链会产生 300 次控制面请求，耗时长且容易撞到夸克账号风控 / HTTP 429；改为 30 个 `fid` 一批后仅需 10 次请求，API 消耗直降 **96.7%**。

### 瓶颈 5：缺少影视库级后台预热引擎与“观影优先让路”机制

- **源码证据**：[chunk_cache.rs](../crates/vfs-core/src/chunk_cache.rs#L29) 与 [#L653-L756](../crates/vfs-core/src/chunk_cache.rs#L653-L756) 的 `submit_prefetch_hint` 是为单个文件设计的短时提示（最多 16 段区间、最长 TTL 300 秒），没有递归遍历影视目录、断点跳过已缓存段、定时增量预热、以及“前台开始播片时自动挂起后台预热”的协同调度能力。

### 瓶颈 6：缓存一致性缺口（删除/覆盖未同步清理分块缓存）

- **源码证据**：[engine.rs](../crates/vfs-core/src/engine.rs#L770-L793)（`delete`）、[#L804-L833](../crates/vfs-core/src/engine.rs#L804-L833)（`upload_payload_tracked`）与 [#L871-L880](../crates/vfs-core/src/engine.rs#L871-L880)（异步上传回调）均只更新或移除了 `MetaCache`，从未通知 `ChunkCache` 淘汰对应 `node_id` 的 L1/L2 分块；且磁盘缓存记录不含文件修改时间校验字段，本地驱动或同 ID 覆盖文件后可能返回旧内容。

### 瓶颈 7：缺少宿主机磁盘安全红线与分池精细清理

- **源码证据**：[chunk_cache.rs](../crates/vfs-core/src/chunk_cache.rs#L1462-L1501) 的 `purge()` 只有全量清空模式，用户在 SSD 告急时想清理正片缓存只能连海报与片头一起删光；且写入磁盘缓存前不检查宿主机磁盘剩余空间，存在极端配置下写满系统盘的风险。

---

## 2. 完美缓存目标架构与核心机制设计

### 2.1 协议接入层零损耗升级（WebDAV + Singleflight + 元数据扩容）

#### A. WebDAV 稳定 `ETag` 补齐（[webdav.rs](../crates/gateway/src/webdav.rs)）
- 在 `VfsDavMeta` 中新增 `etag: Option<String>` 字段：
  - 文件节点：`format!("{}-{}-{}", node.id, node.size, mtime_unix)`（若 `node.hash` 存在可优先拼接短前缀，确保内容变动即变化）。
  - 目录节点：`format!("{}-dir-{}", node.id, mtime_unix)`；根节点返回 `Some("root".to_string())`。
- 实现 `DavMetaData::etag(&self) -> Option<String>`，使 Infuse / VidHub 在增量同步中可直接比对 `ETag`，未变更影片无需重新发起 `GET Range` 探测。

#### B. 有状态 `VfsDavReadFile` 读流复用（[webdav.rs](../crates/gateway/src/webdav.rs)）
- 在 `DavFileSystem::open` 打开只读文件时一次性完成：
  1. 解析 `VfsNode` 与该文件的 `allow_disk_cache` 及 `CachePolicy`；
  2. 持有一个轻量级按需创建的底层流与内部读缓冲（默认 256 KiB 对齐），顺序调用 `read_bytes(16K/64K)` 时直接从内存切片交付，**不再每次 64 KiB 重复 `stat()`、重算目录规则与启停 `ForegroundReaderGuard`**；
  3. 仅当发生非顺序 `seek()`（例如 Infuse 从文件头跳到文件尾读 `moov`）时丢弃当前内部流缓冲并按新偏移定位。
- 同时在 `VfsEngine` 提供内部直通方法 `read_range_stream_resolved(...)`，跳过重复的挂载点查找与 `stat()`。

#### C. 目录列举 Singleflight 与空目录缓存（[engine.rs](../crates/vfs-core/src/engine.rs)、[meta_cache.rs](../crates/vfs-core/src/meta_cache.rs)）
- 在 `VfsEngine` 中增加 `dir_in_flight: Mutex<HashMap<(String, String), broadcast::Sender<Result<Vec<VfsNode>, String>>>>`（Key 为 `(mount_id, dir_id)`）：
  - 当 Infuse 并发扫描同一目录触发未命中时，仅首个协程请求上游网盘，其余并发请求订阅同一结果，消除扫库风暴；
  - `force_refresh == true` 时不复用普通在途请求，确保手动刷新语义纯净。
- **L1 元数据池扩容**：`dir_cache` 容量从 `4,096` 提升至 `8,192`，`path_cache` 从 `65,536` 提升至 `100,000`（内存增幅不足 15 MiB，可全量容纳大型影视库热节点）。
- **空目录同步标记**：通过新增表 `folder_sync_state(mount_id, dir_id, synced_at_unix)` 记录已拉取过的目录同步时间，空目录在有效 TTL（或 TTL=0）内直接返回 `Ok(vec![])`，杜绝空文件夹反复打网盘 API。

#### D. macFUSE 本地扫描与 macOS SMB (`smbd`) 共享专项优化（[fuse.rs](../crates/mount/src/fuse.rs)）
针对「Mac 本机 Infuse 直扫 macFUSE 目录」及「macFUSE 挂载后再经 macOS 文件共享（SMB）给 Apple TV / iOS Infuse 扫描播放」两条路径，与 WebDAV 同等对待：
1. **有状态只读 `FileHandle`（消除 64~128 KiB 高频重查与前台让路抖动）**：
   - 在 `open(O_RDONLY)` 时分配单调句柄 `fh`，一次性缓存 `(mount_id, virtual_path, VfsNode, CachePolicy, allow_disk_cache)`，并在该句柄首次进入 `read()` 时注册前台读活跃租约（在 `release()` 或连续空闲 2 秒后自动释放）；
   - `read()` 直接调用 `engine.read_range_stream_resolved(...)`，彻底消除 `smbd` / 本地 Infuse 每秒上百次读取带来的重复 `stat()`、目录规则遍历与 `ForegroundReaderGuard` 闪烁，同时保证后台预热引擎在 SMB 播片期间**稳稳让路**。
2. **FUSE 并发线程扩容 + 属性快取 + 非阻塞 `statfs`**：
   - 将 `cfg.n_threads` 从 `4` 扩容至 `16`，避免多路视频探测阻塞目录遍历；
   - `readdir()` 拿到 `Vec<VfsNode>` 后直接写入轻量级 `InodeAttrCache`（30s TTL，在 `write`/`unlink`/`rmdir`/`rename` 时同步失效），并实现 `readdirplus`（当 macFUSE 开启时一次返回目录项+全部属性，否则紧随的 `lookup`/`getattr` 也无需走 `rt.block_on` 直接纳秒返回）；
   - `statfs()` 改为**立刻返回缓存容量并后台异步刷新 `check_mount_health()`**，彻底根除 `smbd` 频繁调 `statfs` 时被远程网络抖动卡死的隐患。
3. **macOS SMB 共享权限与抗噪专项适配**：
   - 为本地挂载配置新增 `allow_other: bool` 选项（UI 文案：「允许局域网 SMB / 其他用户访问」，默认关闭保隐私；开启时将 `cfg.acl` 切为 `SessionACL::All`，解决 macOS `smbd` 以其他账号/访客访问被 `SessionACL::Owner` 拒之门外的问题）；
   - 在 `ignore_macos_junk = true` 时为 macFUSE 附加 `noappledouble`、`noapplexattr` 挂载参数，并显式实现极速 `getxattr`/`listxattr` 返回 `ENOATTR`，挡掉 `smbd` 与访达对每部电影的 `._*` 与扩展属性风暴。

#### E. NFSv3 本地 SMB 重导出优化与局域网只读 NFSv3 共享网关（[nfs.rs](../crates/mount/src/nfs.rs)）
让免驱动的 NFSv3 同时打通「本机挂载 → macOS SMB 共享」与「局域网直接暴露」两条链路：
1. **NFSv3 读链路与 SMB 重导出专项提速**：
   - 在 `VfsNfsAdapter` 新增轻量级 `NfsMetaCache`（30s TTL，在 `write`/`setattr`/`remove`/`rename` 时失效）：`readdir` 时顺手回填属性快取，`read()` 直接复用已解析 `(VfsNode, CachePolicy, allow_disk_cache)` 走 `engine.read_range_stream_resolved(...)`，并维护每文件 3 秒滑动前台读租约，确保 NFSv3 / NFSv3→SMB 播片期间**后台预热引擎稳稳让路不闪烁**；
   - 覆写 `NFSFileSystem::fsinfo()`，修复上游 `nfsserve` 默认 `rtpref = 124 KiB` 笔误，统一对齐为 `rtpref = 512 KiB`、`rtmax = 1 MiB`、`dtpref = 1 MiB`；
   - 优化 macOS `mount_nfs` 参数：只读挂载自动附加 `acregmin=30,acregmax=60,acdirmin=30,acdirmax=60`（读写模式附加 `acregmin=5,acdirmin=5`），减少 macOS `smbd` 经由 NFSv3 目录扫描时的 `getattr` 风暴 90%+；且 NFSv3 本身权限为 `0o555/0o444`（无 macFUSE `SessionACL::Owner` 限制），挂载后可直接加入 macOS「文件共享」通过 SMB 给局域网设备扫描播放。
2. **新增「局域网只读 NFSv3 共享网关」（可选开关，默认关闭）**：
   - 复用 `VfsNfsAdapter`（**强制只读 `read_only = true`**，彻底杜绝局域网未认证写入/删除风险），按配置绑定 `0.0.0.0:<port>`（枚举端口：`2049 标准端口` / `12049` / `20490`，非 root 均可直接监听，并支持指定共享全部已启用云盘或单个指定云盘）；
   - 由 `OsMountManager` 统一托管生命周期，配置变更时支持**热启停**，无需重启应用；
   - 运行态接口自动探测本机局域网 IPv4 地址并返回现成可复制的连接串（如 `nfs://192.168.x.x:2049/` 与 Linux/macOS 一键 `mount -t nfs` 命令）；UI 中同时清晰提示端口与 `portmapper (111)` 兼容性说明（Linux / macOS / Kodi 等可直接指定端口挂载；若 Apple TV / iOS Infuse 需 111 端口自动发现，可无缝改用同页 WebDAV 或本机挂载盘经 macOS SMB 共享）。

#### F. HTTP `/stream` 缓存命中免解链优化（[http_proxy.rs](../crates/gateway/src/http_proxy.rs#L27-L30)）
- 当挂载点配置为 `RouteMode::ProxyOnly`、开启加密、或驱动默认不走 302（如夸克原画 `prefer_transcode_302 = false`）时，`handle_stream` 不再前置调用 `resolve_download()`，而是直接 `stat()` 后交由 `ChunkCache` 读取——命中 `L2-Hot` / `L2-Stream` 时做到 **0 次夸克解链 API**。

---

### 2.2 物理双区磁盘缓存池（`L2-Hot` 媒体热区 vs `L2-Stream` 正片滑动池）

这是解决“4K 正片冲刷海报与片头”及“Probe 探针读不落盘”的根本设计。

#### A. 分层判定规则（确定性分级，零猜测）

每次读取文件 `(node, virtual_path, [start, end))` 时，先由纯函数 `classify_cache_tier(node, start, end, settings)` 判定目标池：

1. **命中 `CacheTier::Hot`（`L2-Hot` 媒体热区，强制持久化，无视 `ReadStage::Probe` 限制）**，满足以下任意一条即可：
   - **规则 H1（媒体小资源全量持久）**：文件扩展名属于高频媒体配套资源集合（`jpg, jpeg, png, webp, gif, bmp, nfo, xml, srt, ass, ssa, vtt, sub, idx, sup, lrc`）且 `node.size <= hot_small_file_max_bytes`（默认 **8 MiB**）；或任意非视频小文件 `node.size <= hot_small_file_max_bytes`（可通过配置开关控制仅媒体小文件或全部小文件，默认“媒体配套文件 + 任意 ≤ 1 MiB 小文件”）。
   - **规则 H2（视频头部索引区持久）**：文件扩展名属于视频集合（`mp4, m4v, mkv, mov, avi, ts, m2ts, webm, flv, wmv, rmvb, iso`），且请求区间 `[start, end)` 与文件头部保护区 `[0, video_head_cache_bytes)`（默认 **4 MiB**）有交集。
   - **规则 H3（视频尾部索引区持久）**：同一视频文件，请求区间 `[start, end)` 与文件尾部保护区 `[node.size.saturating_sub(video_tail_cache_bytes), node.size)`（默认 **2 MiB**，精准覆盖 MP4 末尾 `moov` 原子、MKV `Cues` 索引与 AVI 索引表）有交集。
   - **重要细节（跨块对齐防碎片）**：落入 `L2-Hot` 的分块统一采用确定性块大小——小资源直接按单块（`chunk_size = node.size.max(1)` 或对齐到 256 KiB）存整文件；视频首尾段采用固定 `hot_chunk_size = 1 MiB`（头 4 块 + 尾 2 块，总计 ≤ 6 MiB/部），确保无论 Infuse 第一次读 64 KiB、第二次读 512 KiB 还是起播读 4 MiB，都能 **100% 命中同一个 `L2-Hot` 块键**，彻底解决 Probe 块与 Streaming 块尺寸不同导致无法复用的问题！
2. **命中 `CacheTier::Stream`（`L2-Stream` 正片滑动池）**：
   - 视频中部正文区间与大文件顺序读取，沿用现有自适应读长状态机（`256 KiB → 1 MiB → 4 MiB`）、可取消顺序预读与 2 秒空闲看门狗。
   - 保持对非媒体随机小杂项（如访达遍历大压缩包中间随机字节）的 `Probe` 防放大保护：只有归类为 `Hot` 的区间才穿透 `Probe` 持久化，其余随机探针依旧仅驻留 32 MiB `probe_memory`。

#### B. 物理隔离与独立淘汰铁律

- **磁盘目录隔离**：
  - `L2-Hot`：`<cache_dir>/hot/<mount_hash>/<node_hash>_<chunk_size>_<chunk_idx>.chunk`
  - `L2-Stream`：`<cache_dir>/stream/<mount_hash>/<node_hash>_<chunk_size>_<chunk_idx>.chunk`
- **索引与配额隔离**：
  - `DiskIndex` 拆分为 `hot: PoolIndex`（上限 `hot_disk_cache_max_bytes`，默认 **2 GiB**）与 `stream: PoolIndex`（上限 `stream_disk_cache_max_bytes`，默认 **6 GiB**，旧用户的 `disk_cache_max_bytes` 平滑迁移至此）。
  - **严格单向边界**：写入 `L2-Stream` 超限时**仅在 `stream` 池内部**按配置策略（`Lru` / `LargestFirst` / `SmallestFirst`）淘汰，**绝不允许触碰 `L2-Hot` 中的任何一块**；`L2-Hot` 仅在自身超过 2 GiB 时在 `hot` 池内部按 `Lru` 回收最久未访问的冷门影片首尾。
  - **容量测算**：按每部电影「海报/字幕约 1 MiB + 视频首 4 MiB + 尾 2 MiB ≈ 7 MiB」计算，默认 **2 GiB 的 `L2-Hot` 可永久锁留约 290 部电影**；调至 **8 GiB** 可完整锁留 **1,100+ 部影视库的全部秒开热数据**！

#### C. 分层读取与双池路由流程图

```mermaid
flowchart TD
    A["客户端读取请求 (Infuse / WebDAV / macFUSE / HTTP)"] --> B["分类器 classify_cache_tier"]
    B --> C{"属于 L2-Hot 媒体热区? (海报/NFO/字幕 <= 8M 或 视频首4M/尾2M)"}

    C -- 是 --> D["固定热区粒度查 L1 内存池"]
    D -- 命中 --> Z["切片返回客户端 (纳秒级)"]
    D -- 未命中 --> E["查 L2-Hot 独立 SSD 池 (校验 file_mtime_unix 与 size)"]
    E -- 命中 --> F["回填 L1 内存池 + 异步更新 LRU"] --> Z
    E -- 未命中 --> G["Singleflight 并发去重回源拉取"]
    G --> H{"宿主机剩余空间 >= 红线? (默认 5 GiB)"}
    H -- 是 --> I["原子写入 L2-Hot (hot/), 超限时仅在 Hot 池内部 LRU 淘汰"] --> Z
    H -- 否 --> J["降级仅写 L1 内存 + 广播低空间告警"] --> Z

    C -- 否 --> K["自适应读长状态机 (Probe 256K -> Warmup 1M -> Stream 4M)"]
    K --> L{"处于 Probe 探针态?"}
    L -- 是 --> M["查 32M probe_memory, 不落盘防放大"] --> Z
    L -- 否 --> N["查 L1 内存 -> 查 L2-Stream (stream/)"]
    N -- 命中 --> O["触发可取消顺序预读 (受前台守卫看门狗控制)"] --> Z
    N -- 未命中 --> P["Singleflight 回源 + 写入 L2-Stream, 满额仅淘汰 Stream 池"] --> Z
```

---

### 2.3 Infuse 影视库后台预热引擎（`LibraryWarmer`）与夸克批量解链

#### A. 存储驱动批量解链接口（[provider.rs](../crates/vfs-core/src/provider.rs) & [client.rs](../crates/providers/quark/src/client.rs)）
- 在 `StorageProvider` trait 新增默认方法（完全向后兼容本地盘/WebDAV 等驱动）：
  ```rust
  async fn resolve_downloads_batch(
      &self,
      node_ids: &[String],
  ) -> VfsResult<HashMap<String, DownloadTarget>> {
      let mut out = HashMap::with_capacity(node_ids.len());
      for id in node_ids {
          if let Ok(target) = self.resolve_download(id).await {
              out.insert(id.clone(), target);
          }
      }
      Ok(out)
  }
  ```
- **夸克驱动覆写**：按每批最多 **30 个 `fid`** 切分（先过滤掉 `download_cache` 中尚未临近过期的已有直链），单次 `POST file/download` 携带 `json!({ "fids": chunk })`，把返回的全部 `QuarkDownloadItem` 批量写入 `self.download_cache`（有效期 12 分钟），预热读取首尾段时全部直连 CDN，**零重复解链**。

#### B. 影视库预热引擎（新增模块 `crates/vfs-core/src/warmer.rs`）
- **3 档枚举预热模式（`WarmupMode`）**：
  1. `metadata_only`（**极速扫目录**）：低并发（默认 2 协程）递归遍历目标目录，把全部目录树写入 SQLite `MetaCache`；若开启 `pin_meta_ttl_zero`，自动为该根目录写入 `folder_properties.dir_cache_ttl_secs = 0`（永不过期）。
  2. `media_hot`（**媒体热区预热 · 推荐**）：在完成目录树扫描后，筛选目录下所有：
     - 小资源（海报/封面/NFO/字幕 `<= hot_small_file_max_bytes`）→ 检查 `L2-Hot` 是否已存在有效分段，**已存在直接跳过（天然断点续热）**，缺失则入队；
     - 视频文件（`.mp4/.mkv/.mov/...`）→ 批量解链后仅拉取头部 `[0, video_head_cache_bytes)` 与尾部 `[size - video_tail_cache_bytes, size)` 并写入 `L2-Hot`；已缓存部分自动跳过。
  3. `incremental`（**定时增量补齐**）：配合定时周期（`manual / every_6h / daily / weekly`），增量对比目录树，仅对新增或 `mtime` 变化的影片执行 `media_hot` 预热。
- **流控与防风控保护**：
  - 独立低并发信号量（枚举可选：温和 1 并发 / 均衡 2 并发推荐 / 快速 3 并发）；
  - 复用全局 `BandwidthThrottle`，默认将预热限速设为独立档位（如 `10 MB/s` / `20 MB/s` / `不限速`），且支持遇 HTTP 429 自动指数退避冷却（15s → 30s → 60s），绝不拖垮账号。
- **前台观影绝对优先让路（Foreground Yield）**：
  - `ChunkCache` 新增 `active_foreground_readers_total() -> usize` 与 `foreground_idle_notify: Arc<Notify>`（直接复用已有的 `PrefetchTracker::active_readers` 计数）；
  - `LibraryWarmer` 在每批解链前、以及每个分块拉取前检查前台计数：一旦检测到 `active_foreground_readers_total() > 0`（用户正在 Infuse 播放或访达读取文件），立即切换状态为 `YieldedForPlayback` 并挂起等待，**100% 释放上行/下行带宽与驱动连接池给前台观影**；待前台读者归零并持续安静 **5 秒** 后，自动无感恢复预热。

#### C. 预热与前台让路协同交互时序图

```mermaid
sequenceDiagram
    participant UI as 客户端/定时触发器
    participant Warmer as LibraryWarmer 预热引擎
    participant Meta as MetaCache (SQLite)
    participant Quark as QuarkProvider (批量解链)
    participant Cache as ChunkCache (L2-Hot)
    participant Infuse as Infuse 播放器 (WebDAV)

    UI->>Warmer: 启动影视目录预热 (mode=media_hot, path="/电影")
    Warmer->>Meta: 递归扫描目录树 (跳过有效缓存 / 落盘 SQLite)
    Warmer->>Cache: 批量探测哪些海报/视频首尾已存在 L2-Hot
    Note over Warmer,Cache: 已命中项计入 skipped_cached, 天然断点续热

    Warmer->>Quark: resolve_downloads_batch(30 fids/批)
    Quark-->>Warmer: 1 次 API 返回 30 条直链并灌入 download_cache

    loop 逐批拉取缺失海报与视频首4M/尾2M
        Warmer->>Cache: 检查 active_foreground_readers_total()
        Cache-->>Warmer: 0 (前台空闲)
        Warmer->>Cache: 写入 L2-Hot 独立保护池 + 广播 WarmupUpdated
    end

    Infuse->>Cache: 开始播放 4K 电影 (ForegroundReaderGuard +1)
    Note over Warmer: 检测到前台活跃读取 -> 状态切为 YieldedForPlayback 并挂起让出全部带宽与并发槽位
    Infuse->>Cache: 首 4M + 尾 2M 100% 命中 L2-Hot -> 0.8s 秒开起播
    Infuse->>Cache: 后续正片顺序写入 L2-Stream (不挤占 L2-Hot)

    Infuse-->>Cache: 观影结束 (ForegroundReaderGuard 归零)
    Note over Warmer: 等待前台连续空闲 5 秒后自动恢复剩余预热任务
    Warmer->>UI: 推送 WarmupUpdated (status=completed)
```

---

### 2.4 缓存一致性、宿主机磁盘自保与分池清理闭环

#### A. 写/删同步失效 + 读盘版本校验（消除脏读）
1. 在 `ChunkCache` 新增：
   - `pub async fn invalidate_node(&self, mount_id: &str, node_id: &str) -> u64`：立即中止该文件在途预读、失效 L1 内存池（含 `probe_memory`）与 L2（`hot` + `stream`）磁盘记录并删除物理 `.chunk` 文件。
   - `pub async fn invalidate_mount(&self, mount_id: &str) -> u64`：删除云盘挂载点时一并清理全部残留缓存。
2. 接入全部变更入口：
   - [engine.rs](../crates/vfs-core/src/engine.rs#L770) `delete()`：文件删除成功后调用 `chunk_cache.invalidate_node(mount_id, &node.id)`；目录删除时按前缀清理受影响节点；
   - [engine.rs](../crates/vfs-core/src/engine.rs#L804) `upload_payload_tracked()` 与 [#L871](../crates/vfs-core/src/engine.rs#L871) 异步上传完成回调：若覆盖了已有节点（或写入了同路径新节点），同步失效旧分块；
   - [engine.rs](../crates/vfs-core/src/engine.rs#L453) `delete_mount()`：调用 `chunk_cache.invalidate_mount(mount_id)`。
3. **版本漂移校验（兜底防网盘端外部修改）**：
   - 磁盘索引记录保存 `file_mtime_unix`（来自 `node.modified_at`）。读取磁盘缓存时若当前 `VfsNode` 的 `modified_at`（非空且不等于记录值）发生变动，立即将该分块判定为陈旧并回源刷新。

#### B. 宿主机剩余磁盘空间红线保护
- 新增系统参数 `min_free_disk_bytes`（默认 **5 GiB**）。
- 新增跨平台 `available_disk_bytes(path: &Path) -> Option<u64>`（macOS / Linux 使用 `libc::statvfs`，Windows 使用 `GetDiskFreeSpaceExW`），带 10 秒内存采样缓存（零系统调用负担）。
- 当缓存盘所在分区剩余空间低于 `min_free_disk_bytes` 时：
  1. 暂停所有新的 L2 落盘（自动降级为纯 L1 内存模式，不影响正常观影与文件读取）；
  2. 尝试先清理最多 25% 的 `L2-Stream` 最冷分块以自愈；
  3. 仅广播一次带冷却期的 `VfsEvent::DiskSpaceLow` 事件，在 UI 中显示温和提示条；空间恢复后自动解除降级。

#### C. 分池精准清理（`CachePurgeScope`）
- 将现有 `purge()` 升级为 `purge_with_scope(scope: CachePurgeScope) -> VfsResult<CachePurgeReport>`：
  - `StreamOnly`（推荐日常维护）：清空 `L2-Stream` 磁盘池与非热区内存，**完整保留 `L2-Hot` 中的全部海报、字幕、NFO 与视频首尾索引**；
  - `HotOnly`：仅清空 `L2-Hot` 媒体热区（例如大面积整理重命名影视库后希望重新预热）；
  - `All`：清空全部 L1/L2 并中止全部在途预读与预热任务（完全兼容现有语义）。

---

## 3. 数据库 Schema、核心结构与 API 契约设计

### 3.1 数据库增量迁移（`crates/vfs-core/migrations/0004_tiered_cache.sql`）

遵循 SQLite 增量无损迁移原则，存量数据无需重建库即可平滑升级：

```sql
-- 1. 磁盘缓存分段表升级：引入物理池分层与文件版本时间戳
ALTER TABLE disk_cache_segments
    ADD COLUMN tier TEXT NOT NULL DEFAULT 'stream';

ALTER TABLE disk_cache_segments
    ADD COLUMN file_mtime_unix INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS idx_disk_cache_segments_tier_lru
    ON disk_cache_segments (tier, last_access_unix ASC);

-- 2. 目录同步状态表：解决空目录反复穿透上游 API 的问题
CREATE TABLE IF NOT EXISTS folder_sync_state (
    mount_id TEXT NOT NULL,
    dir_id TEXT NOT NULL,
    virtual_path TEXT NOT NULL,
    synced_at_unix INTEGER NOT NULL,
    child_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (mount_id, dir_id)
);

-- 3. 影视库预热方案持久化表（支持定时增量预热与 UI 一键管理）
CREATE TABLE IF NOT EXISTS warmup_profiles (
    id TEXT PRIMARY KEY NOT NULL,
    mount_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    mode TEXT NOT NULL DEFAULT 'media_hot',         -- 'metadata_only' | 'media_hot' | 'incremental'
    schedule TEXT NOT NULL DEFAULT 'manual',        -- 'manual' | 'every_6h' | 'daily' | 'weekly'
    pin_meta_ttl_zero INTEGER NOT NULL DEFAULT 1,   -- 是否自动将目录元数据设为永不过期
    enabled INTEGER NOT NULL DEFAULT 1,
    last_run_at TEXT,
    last_summary_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (mount_id, folder_path)
);

-- 4. 本地挂载记录新增 SMB/多用户共享开关（用于 macFUSE SessionACL::All）
ALTER TABLE os_mounts
    ADD COLUMN allow_other INTEGER NOT NULL DEFAULT 0;
```

### 3.2 核心数据模型增量字段（`crates/vfs-core/src/model.rs`）

所有新增字段均带 `#[serde(default = "...")]`，保证旧版 `system_settings` JSON 零报错平滑反序列化：

1. **`SystemPerformanceSettings` 新增字段**：
   | 字段名 | 类型 | 默认值 | 说明 |
   |---|---|---|---|
   | `hot_disk_cache_max_bytes` | `u64` | `2 * 1024^3` (2 GiB) | `L2-Hot` 媒体热区独立配额 |
   | `disk_cache_max_bytes`（复用） | `u64` | `6 * 1024^3` (6 GiB) | `L2-Stream` 正片滑动池独立配额（旧配置自动继承） |
   | `hot_small_file_max_bytes` | `u64` | `8 * 1024^2` (8 MiB) | 自动进入 `L2-Hot` 的海报/字幕/NFO 小资源上限 |
   | `video_head_cache_bytes` | `u64` | `4 * 1024^2` (4 MiB) | 视频头部索引保护长度 |
   | `video_tail_cache_bytes` | `u64` | `2 * 1024^2` (2 MiB) | 视频尾部索引保护长度（`moov`/`Cues`） |
   | `min_free_disk_bytes` | `u64` | `5 * 1024^3` (5 GiB) | 宿主机 SSD 最低可用空间红线 |
   | `warmup_concurrency` | `usize` | `2` | 影视库预热后台并发协程数（1～3） |
   | `warmup_speed_limit_kbps` | `u64` | `20_480` (20 MB/s) | 预热独立限速（0 表示不限速），防止占满家庭宽带 |
   | `lan_nfs_enabled` | `bool` | `false` | 是否开启局域网只读 NFSv3 共享网关（默认关闭保安全） |
   | `lan_nfs_port` | `u16` | `2049` | 局域网只读 NFSv3 监听端口（枚举 `2049` / `12049` / `20490`） |
   | `lan_nfs_mount_id` | `Option<String>` | `None` | 共享目标云盘 ID（`None` 表示共享全部已启用云盘） |

2. **`CacheStats` 分池可观测性扩展**：
   - 新增：`hot_disk_files: u64`、`hot_disk_bytes: u64`、`hot_protected_videos: u64`、`hot_small_files: u64`、`stream_disk_files: u64`、`stream_disk_bytes: u64`、`hot_hits: u64`、`stream_hits: u64`、`host_free_disk_bytes: Option<u64>`、`disk_low_space_degraded: bool`。
   - 保留原 `chunk_disk_files`（等于 `hot + stream`）与 `chunk_disk_bytes`（等于 `hot + stream`）以 100% 兼容既有接口消费方。

3. **新增预热模型与事件**：
   - 枚举：`CacheTier`（`Hot` / `Stream`）、`CachePurgeScope`（`StreamOnly` / `HotOnly` / `All`）、`WarmupMode`（`MetadataOnly` / `MediaHot` / `Incremental`）、`WarmupSchedule`（`Manual` / `Every6h` / `Daily` / `Weekly`）、`WarmupJobStatus`（`Queued` / `Running` / `YieldedForPlayback` / `Paused` / `Completed` / `Cancelled` / `Failed`）。
   - 事件：`VfsEvent::WarmupUpdated { job: WarmupJobSnapshot }`、`VfsEvent::DiskSpaceLow { free_bytes: u64, threshold_bytes: u64, degraded: bool }`。

### 3.3 HTTP / WebSocket 与 Tauri IPC 接口契约

与现有 [api.rs](../crates/gateway/src/api.rs#L194-L216) 风格完全对齐：

| HTTP 端点（Daemon / Gateway） | Tauri Command（Desktop IPC） | 请求/响应要点 |
|---|---|---|
| `POST /api/v1/cache/purge` | `purge_cache(scope?)` | Body 可选 `{ "scope": "stream_only" \| "hot_only" \| "all" }`（空 Body 兼容旧调用，默认 `all`）；返回 `{ reclaimed_bytes, scope }` |
| `GET /api/v1/cache/warmup/profiles` | `list_warmup_profiles()` | 返回所有已配置的影视库预热方案列表 |
| `PUT /api/v1/cache/warmup/profiles` | `upsert_warmup_profile(req)` | 创建或更新某目录的预热方案（若 `pin_meta_ttl_zero = true` 自动联动写入目录 TTL=0） |
| `DELETE /api/v1/cache/warmup/profiles/{id}` | `delete_warmup_profile(id)` | 删除预热方案（不删已缓存数据） |
| `POST /api/v1/cache/warmup/run` | `start_warmup(req)` | 按 `profile_id` 或临时 `(mount_id, folder_path, mode)` 立即启动预热任务，返回 `WarmupJobSnapshot` |
| `GET /api/v1/cache/warmup/jobs` | `list_warmup_jobs()` | 返回当前活跃及近期预热任务快照 |
| `POST /api/v1/cache/warmup/jobs/{id}/pause` | `pause_warmup_job(id)` | 暂停运行中/让路中的预热任务 |
| `POST /api/v1/cache/warmup/jobs/{id}/resume` | `resume_warmup_job(id)` | 恢复已暂停预热任务 |
| `POST /api/v1/cache/warmup/jobs/{id}/cancel` | `cancel_warmup_job(id)` | 立即取消预热任务并释放并发槽位 |
| `GET /api/v1/os-mounts/lan-nfs` | `get_lan_nfs_status()` | 返回局域网只读 NFSv3 共享实时状态（运行中/监听端口/本机局域网 IP 列表/可直接复制的挂载命令与错误信息） |
| `WS /api/v1/events` | Tauri Event `vfs-event` | 自动实时推送 `warmup_updated` 与 `disk_space_low`，前端零手动轮询 |

---

## 4. 客户端 UI/UX 闭环设计（枚举优先、零手输、直觉化操作）

严格延续已完成重构的苹果原生风组件体系（`PresetPillGroup`、`SegmentedControl`、`ToggleSwitch`、`CloudFolderPickerModal`、`Modal`、`Toast`），所有新增配置均采用**枚举预设 + 白话中文描述**，零手工输入字节数或路径。

### 4.1 「缓存与设置 → 缓存池与目录规则」升级（[SettingsPage.tsx](../apps/desktop/web/src/pages/SettingsPage.tsx#L719)）

1. **三段式双池状态仪表卡片（顶部概览区）**：
   - **卡片 1 · L1 内存高速池**：显示已用内存、缓存块数、总命中率。
   - **卡片 2 · L2-Hot 媒体热区（琥珀金保护徽章「永不被正片冲刷」）**：
     - 独立进度条：`已用 X.XX GB / 2.00 GB`
     - 直观数字标签：`已保护 142 部视频首尾 · 680 个海报/字幕`
   - **卡片 3 · L2-Stream 正片滑动池（天蓝进度条）**：
     - 独立进度条：`已用 X.XX GB / 6.00 GB`
     - 底部状态灯：`宿主机可用空间 84.2 GB（高于 5 GB 安全红线）`；触发降级时高亮琥珀警告条。
2. **分级清理操作条（防误删热区）**：
   - 默认主按钮：`清理正片缓存`（附提示“保留全部海报、字幕与影片首尾，仅释放正片占用”）；
   - 次级下拉菜单：`重置媒体热区` / `清空全部缓存`（弹窗二次确认并明确展示预计释放体积）。
3. **全枚举分池参数控制区**（使用 `PresetPillGroup` 与 `SegmentedControl`）：
   - **媒体热区独立容量**：`512 MB` / `1 GB` / `2 GB（推荐）` / `4 GB` / `8 GB`
   - **正片滑动池容量**：`2 GB` / `4 GB` / `6 GB（推荐）` / `10 GB` / `20 GB`
   - **视频首尾秒开保护档位**（合并首/尾两个底层参数为一个直观三选一分段器）：
     - `轻量（首 2M + 尾 1M）` — 省空间，适合小硬盘
     - `均衡（首 4M + 尾 2M · 推荐）` — 覆盖绝大多数 MP4/MKV 秒开与信息探测
     - `极速（首 8M + 尾 4M）` — 适合高码率 4K Remux 与外挂大索引原盘
   - **海报/字幕小资源上限**：`2 MB` / `4 MB` / `8 MB（推荐）` / `16 MB`
   - **宿主机磁盘安全保留红线**：`2 GB` / `5 GB（推荐）` / `10 GB` / `20 GB`
   - **后台预热并发与限速**：并发 `温和(1) / 均衡(2·推荐) / 快速(3)`；限速 `5 MB/s / 20 MB/s(推荐) / 50 MB/s / 不限速`。

### 4.2 「影视库预热中心（Infuse 加速）」专属卡片（内置于缓存池页）

- **空状态引导**：一键引导按钮「添加影视库目录（Infuse 加速）」，用一句话说明：“选定你的电影/剧集目录，自动在后台缓存目录树、海报、字幕与影片首尾，看片时自动让路。”
- **新增/编辑影视目录弹窗**：
  1. 云盘下拉选择 + `CloudFolderPickerModal` 可视化点选目录（零手敲路径）；
  2. 预热模式三选一视觉卡片：
     - **仅扫目录树**：极速缓存全部文件夹与文件名，不下载视频数据；
     - **媒体热区全预热（推荐）**：目录树 + 海报/NFO/字幕 + 每部视频首 4M/尾 2M，Infuse 扫库与起播双飞；
     - **定时增量补齐**：仅针对新增影片增量预热。
  3. 定时更新频率胶囊：`仅手动` / `每 6 小时` / `每天凌晨` / `每周一次`；
  4. 联动开关（默认开启）：`同时将该目录元数据设为“永不过期”（Infuse 扫库秒完成）`。
- **实时任务进度条**：
  - 展示状态胶囊：`预热中` / `观影自动让路中（绿色脉冲，提示“检测到前台播放，已自动暂停让出带宽”）` / `已暂停` / `已完成`；
  - 展示明细计数：`已扫 48 目录 · 预热 126 部片 + 410 媒体文件 · 跳过已缓存 84 项 · 14.2 MB/s`；
  - 操作按钮：`立即预热` / `暂停` / `继续` / `取消`。

### 4.3 「文件空间（BrowserPage）」原地一键闭环

- 在文件夹行的快捷操作菜单中新增 **「一键预热影视目录（Infuse）」**：
  - 点击即自动创建或复用该目录的 `media_hot` + `pin_meta_ttl_zero = true` 预热方案并立即在后台启动；
  - 弹出带「查看预热进度」直达按钮的成功 Toast，无需在页面间来回寻找配置入口。

### 4.4 「运行总览（DashboardPage）」摘要联动

- 在现有的缓存概览卡中一行呈现 `媒体热区 X / Y GB · 正片池 A / B GB`；若有正在运行或观影让路中的预热任务，顶部展示紧凑胶囊条，点击直达预热中心。

### 4.5 「本地挂载与局域网共享」闭环入口（`MountsPage` & `CreateOsMountModal`）

- **macFUSE SMB 共享开关**：在 `CreateOsMountModal` 选择 `macFUSE` 时提供直白开关：**「允许局域网共享访问（macOS SMB / 其他用户可读）」**（默认关闭，开启后可直接将该挂载目录添加到 macOS「系统设置 → 通用 → 共享 → 文件共享」通过 SMB 给 Apple TV / iPad Infuse 扫库播放，建议保持「只读挂载」）。
- **NFSv3 转 SMB 提示**：选择 `NFSv3` 本地挂载并开启只读时，已自动注入 `acregmin=30,acdirmin=30` 属性缓存优化，挂载后同样可直接通过 macOS「文件共享（SMB）」共享出去（无需装 macFUSE 驱动）。
- **「局域网只读 NFSv3 共享」卡片（位于「云盘与挂载」页的本地挂载区旁）**：
  - 一键启停开关（默认关闭）+ 端口枚举胶囊（`2049 标准端口（推荐）` / `12049` / `20490`）+ 共享范围下拉（`全部已启用云盘` / 指定单盘）；
  - 开启后直接展示绿色运行状态、自动识别的局域网 IP、一键复制 `nfs://192.168.x.x:2049/` 与 Linux/macOS `mount` 命令，并附透明提示说明只读保护与客户端兼容性。

---

## 5. 分阶段实施路线图、风险与回滚评估

### 5.1 实施阶段划分

| 阶段 | 核心交付模块 | 主要改动文件 | 验证层级 |
|---|---|---|---|
| **Phase 1：双池基石 + 全协议零损耗 + 一致性自愈** | `0004_tiered_cache.sql` 迁移（含 `os_mounts.allow_other`）；`L2-Hot`/`L2-Stream` 物理双池路由、分类器与独立 LRU；WebDAV `ETag` + 有状态 `VfsDavReadFile`；**macFUSE 有状态只读句柄 + 16 线程 + 属性快取/`readdirplus` + 异步 `statfs` + `allow_other`/抗噪**；**NFSv3 读元快取 + 512K `fsinfo` + SMB 属性缓存优化 + 局域网只读 NFSv3 共享网关**；HTTP `/stream` 缓存命中免解链；`list_dir` Singleflight + 空目录同步状态 + L1 扩容；`invalidate_node` 接入写删；宿主机剩余空间红线与分池清理 | `crates/vfs-core/migrations/0004_tiered_cache.sql`<br>`crates/vfs-core/src/{model.rs,db.rs,meta_cache.rs,chunk_cache.rs,engine.rs}`<br>`crates/mount/src/{model.rs,manager.rs,fuse.rs,nfs.rs}`<br>`crates/gateway/src/{webdav.rs,http_proxy.rs,api.rs}` | V2 模块单测 + 集成测试 |
| **Phase 2：夸克批量解链 + 影视库预热引擎** | `StorageProvider::resolve_downloads_batch` 与夸克 30-fid 批量实现；`LibraryWarmer` 调度器、断点跳过、前台观影自动让路、定时增量调度、`VfsEvent::WarmupUpdated`、REST & Tauri IPC 契约 | `crates/vfs-core/src/{provider.rs,warmer.rs,engine.rs,lib.rs}`<br>`crates/providers/quark/src/client.rs`<br>`crates/gateway/src/api.rs`<br>`apps/desktop/src-tauri/src/lib.rs` | V2 调度/让路/批量解链自动化测试 |
| **Phase 3：UI 全枚举闭环与交互联调** | `presets.ts`、`types.ts`、`api.ts` 扩展；`SettingsPage` 双池仪表盘 + 分级清理 + 全枚举参数 + 影视库预热中心；`BrowserPage` 一键预热入口；`DashboardPage` 双池与预热胶囊 | `apps/desktop/web/src/lib/{types.ts,api.ts,presets.ts}`<br>`apps/desktop/web/src/pages/{SettingsPage.tsx,BrowserPage.tsx,DashboardPage.tsx}` | V2 前端编译 + Live 端到端 UI 巡检 |
| **Phase 4：全链路基准验证与边界收口** | `cargo test --workspace`、`pnpm build`、真实 WebDAV 压测（Infuse 典型行为模拟：并发 `PROPFIND` + `ETag` 校验 + 4K 影片连续读流验证热区零淘汰 + 观影触发预热让路） | 测试套件与验证报告 | V3 全链路端到端验证 |

### 5.2 风险、兼容性与回退说明

| 风险项 | 影响对象 | 可逆性 | 兼容性与行为变化说明 | 缓解与回退方式 |
|---|---|---|---|---|
| **SQLite 新增列与新表（`0004_tiered_cache.sql`）** | 本地 `clouddrive.db` 元数据与缓存索引库 | **可逆**（仅新增列与新表，不删除或改写既有列） | 旧版 `disk_cache_segments` 记录自动默认归类为 `tier = 'stream'`、`file_mtime_unix = 0`，平滑兼容不丢缓存 | 迁移脚本使用标准幂等/受控版本升级；旧版 `.chunk` 路径通过索引 `file_path` 字段兼容读取，必要时清空 `chunks/` 重建无业务数据损失 |
| **WebDAV `VfsDavReadFile` 引入内部流状态** | 所有通过 `/dav` 接入的播放器（Infuse / VidHub / 访达 WebDAV） | **完全可逆** | 顺序读行为完全一致、吞吐显著提升；随机 `Seek` 需准确丢弃内部缓冲防止偏移错位 | 为 `VfsDavReadFile` 编写严格边界单测（头读 → `SeekFrom::End(-2M)` 尾读 → 回到中部读 → 越界读），逐字节比对校验 |
| **夸克批量 `/file/download` 传多 `fid`** | 夸克网盘预热链路 | **完全可逆** | 夸克官方接口原设计即接收 `fids` 数组；若极少数文件（如违规/已被删）缺席返回数组，单批可能返回少于 30 条 | 按每批上限 30 个保守切分；若批量调用返回错误或遗漏个别 `fid`，自动记录告警并仅对缺失项降级或跳过，不影响其余文件 |
| **物理双池开启后总磁盘占用上限变化** | 本机缓存目录所在 SSD 分区 | **完全可逆** | 默认总磁盘上限从原 4 GiB 变为 `2 GiB (Hot) + 6 GiB (Stream) = 8 GiB` | 同步强制生效 `min_free_disk_bytes = 5 GiB` 宿主机剩余空间安全红线，且用户可在设置页一键选择更小枚举档位（最低 `512 MB + 2 GB`） |
| **后台预热触发网盘风控 / 占满带宽** | 夸克账号频率与局域网观影体验 | **完全可逆** | 预热仅在用户显式配置目录并触发（或开启定时）时运行，**默认关闭不自动扫描全盘** | 强制「前台观影自动让路」+ 默认 2 并发 + 20 MB/s 限速 + 429 自动退避冷却；用户可一键暂停/取消 |
| **macFUSE 开启 `allow_other` 供 SMB 共享** | 本机同一台 Mac 的其他系统账号 / 局域网 SMB 访客 | **完全可逆** | 默认关闭（维持 `SessionACL::Owner`）；仅用户主动勾选「允许局域网 SMB 共享访问」时切换为 `SessionACL::All` | 推荐与「只读挂载」搭配使用，关闭开关并重挂即可立即收回权限 |
| **开启局域网只读 NFSv3 共享网关** | 局域网内可直连 `0.0.0.0:<port>` 的设备 | **完全可逆** | 默认关闭；开启后**强制只读（`VFSCapabilities::ReadOnly`）**，任何客户端无法修改或删除云盘文件 | 随时一键热关闭监听端口；如端口 2049 被系统已有 `nfsd` 占用，界面直接提示并可一键切至 `12049` |

---

## 6. 量化验收标准（Definition of Done）

1. **物理双池隔离验证（自动化单测）**：
   - 将海报（512 KiB）与视频首尾（头 4 MiB + 尾 2 MiB）写入 `L2-Hot`（配额设为 16 MiB），随后向 `L2-Stream`（配额设为 8 MiB）持续灌入 32 MiB 正片数据触发多次淘汰 → 断言 `L2-Hot` 中海报与视频首尾 **100% 存活、0 条被逐出**。
2. **Probe 探针读智能入热区验证（自动化单测）**：
   - 模拟 Infuse 首次以 64 KiB 读视频头部、再 `Seek` 至文件末尾读 128 KiB → 断言两者均持久落盘至 `L2-Hot`；清空 L1 内存模拟重启后再次读取 → 断言 **0 次上游回源调用、100% 命中 `L2-Hot`**。
3. **WebDAV & macFUSE/SMB & HTTP 全协议零损耗验证（自动化集成测试）**：
   - **WebDAV**：`PROPFIND` 响应包含稳定非空 `ETag`，文件未改动时严格一致；`VfsDavReadFile` 连续 16 次 `read_bytes(64 KiB)` 仅触发 1 次底层流构建，中间执行 `SeekFrom::End(-65536)` 逐字节一致；
   - **macFUSE / SMB**：验证 `build_fuse_config` 在 `allow_other = true` 时启用 `SessionACL::All` 与 `n_threads = Some(16)`；验证有状态只读 `FileHandle` 连续读流复用已解析节点、`readdir` 填充属性快取且写删即失效、以及 `statfs` 不同步阻塞 FUSE 线程；
   - **NFSv3（本机 SMB 转出 + 局域网只读网关）**：验证 `VfsNfsAdapter::fsinfo` 返回 `rtpref == 512 KiB`、`NfsMetaCache` 复用与写删失效、局域网只读网关热启停与写操作返回 `NFS3ERR_ROFS`；
   - **HTTP `/stream`**：验证 `ProxyOnly`/非 302 模式下命中缓存时 `resolve_download` 调用次数为 **0**。
4. **目录列举 Singleflight 与空目录缓存验证（自动化单测）**：
   - 10 个并发协程同时 `list_dir` 同一未缓存目录 → 断言 `provider.list_dir` 仅被调用 **1 次**；
   - 空目录首次列举后二次列举 → 断言命中缓存、**0 次上游穿透**。
5. **一致性与分池清理验证（自动化单测）**：
   - 删除或同名覆盖已缓存文件 → 断言旧分块被同步清除，重读不返回旧字节；
   - 执行 `purge_cache(StreamOnly)` → 断言 `stream_disk_bytes == 0` 且 `hot_disk_bytes` 保持不变。
6. **预热引擎 + 前台观影让路 + 批量解链验证（自动化集成测试）**：
   - 预热包含 65 个文件的目录 → 断言批量解链按 30/30/5 仅调用 **3 次**；二次启动同一目录预热 → 断言 `skipped_cached == 65`（0 重复下载）；
   - 预热进行中开启前台读取流 → 断言预热任务自动切换为 `YieldedForPlayback` 并停止拉取新块，前台结束后自动恢复至 `Completed`。
7. **全工程编译与前端联调验收**：
   - `cargo check --workspace --all-targets`（0 warning）、`cargo test --workspace` 全绿、`pnpm build` 零报错；
   - Live 启动客户端验证：双池仪表盘数据实时准确、一键清理正片保留热区、目录右键一键预热与进度推送全链路无 Console Error / HTTP 4xx/5xx。

---

> **请确认**：以上方案中几项默认参数与边界如无异议，请回复 **`确认` / `开始实施`**，我将按 Phase 1 → Phase 4 稳步落地并逐项给出实测证据：
> 1. 默认物理双池配额：**`L2-Hot` 2 GiB + `L2-Stream` 6 GiB**，宿主机剩余空间保护红线 **5 GiB**；
> 2. 默认视频首尾保护档位：**均衡（首 4 MiB + 尾 2 MiB）**，小资源自动入热区上限 **8 MiB**；
> 3. 后台预热默认策略：**用户按目录手动触发或按需开启定时（不默认全盘扫）**，并强制开启 **前台观影自动让路**。
