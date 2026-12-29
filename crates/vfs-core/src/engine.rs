use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::StreamExt;
use tokio::sync::{broadcast, RwLock};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::bandwidth::{BandwidthThrottle, SourceAvailabilityTracker};
use crate::chunk_cache::{validate_and_prepare_cache_dir, ChunkCache};
use crate::db::MetadataStore;
use crate::error::{VfsError, VfsResult};
use crate::meta_cache::{ancestor_paths, DirReconcileDiff, MetaCache};
use crate::middleware::compose_middlewares_with_availability;
use crate::model::{
    is_masked_secret, normalize_virtual_path, split_parent_and_name, ActivePrefetchHint,
    BatchUploadSummary, ByteRange, CachePolicy, CachePurgeReport, CachePurgeScope,
    CreateMountRequest, CredentialSummary, DownloadTarget, EffectiveFolderCacheRule,
    FolderCacheRule, FolderTtlRule, ListOptions, MiddlewareConfig, MountConfig, NodeKind,
    OsMountRecord, PrefetchHintReply, ProviderHealth, RouteMode, RuntimeStatus, StartWarmupRequest,
    SystemPerformanceSettings, TransferOperatorType, TransferTask, UpdateMountRequest,
    UpsertWarmupProfileRequest, VfsEvent, VfsNode, WarmupJobSnapshot, WarmupProfile,
};
use crate::provider::{ByteStream, ProviderContext, ProviderFactory, StorageProvider, UploadPayload};
use crate::upload_queue::{UploadCompleteCallback, UploadQueue};
use crate::warmer::{build_warmup_profile_record, LibraryWarmer};

/// 网关对外地址信息（供状态接口与 UI 一键复制展示）
#[derive(Debug, Clone)]
pub struct GatewayEndpoints {
    pub http_endpoint: String,
    pub webdav_endpoint: String,
    pub grpc_endpoint: String,
}

impl Default for GatewayEndpoints {
    fn default() -> Self {
        Self {
            http_endpoint: "http://127.0.0.1:19798".to_string(),
            webdav_endpoint: "http://127.0.0.1:19798/dav/".to_string(),
            grpc_endpoint: "http://127.0.0.1:19799".to_string(),
        }
    }
}

struct ActiveMount {
    config: MountConfig,
    provider: Arc<dyn StorageProvider>,
}

/// 预解析完成的只读文件句柄（供 WebDAV / macFUSE / NFSv3 / HTTP 复用，消除每次分片读重复 `stat` 与规则计算）
#[derive(Clone)]
pub struct ResolvedReadHandle {
    pub mount_id: String,
    pub virtual_path: String,
    pub node: VfsNode,
    pub policy: CachePolicy,
    pub allow_disk_cache: bool,
    provider: Arc<dyn StorageProvider>,
}

type DirInFlightMap = HashMap<(String, String), broadcast::Sender<Result<Vec<VfsNode>, String>>>;

struct DirInFlightGuard {
    map: Arc<std::sync::Mutex<DirInFlightMap>>,
    key: (String, String),
}

impl Drop for DirInFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.key);
        }
    }
}

/// VFS 核心引擎：统一管理挂载点生命周期、路径翻译、中间件编排、分层缓存与并行传输管线
pub struct VfsEngine {
    data_dir: PathBuf,
    store: MetadataStore,
    meta_cache: MetaCache,
    chunk_cache: Arc<ChunkCache>,
    warmer: LibraryWarmer,
    upload_queue: UploadQueue,
    download_throttle: Arc<BandwidthThrottle>,
    upload_throttle: Arc<BandwidthThrottle>,
    availability: Arc<SourceAvailabilityTracker>,
    perf_settings: RwLock<SystemPerformanceSettings>,
    folder_cache_rules: RwLock<HashMap<(String, String), FolderCacheRule>>,
    folder_ttl_rules: RwLock<HashMap<(String, String), u64>>,
    dir_in_flight: Arc<std::sync::Mutex<DirInFlightMap>>,
    factories: RwLock<HashMap<String, Arc<dyn ProviderFactory>>>,
    mounts: RwLock<HashMap<String, ActiveMount>>,
    events: broadcast::Sender<VfsEvent>,
    endpoints: RwLock<GatewayEndpoints>,
    started_at: Instant,
}

impl VfsEngine {
    /// 初始化引擎并加载持久化数据库、性能策略、目录规则与磁盘缓存索引
    pub async fn open(data_dir: PathBuf, endpoints: GatewayEndpoints) -> VfsResult<Arc<Self>> {
        tokio::fs::create_dir_all(&data_dir).await?;
        let store = MetadataStore::open(&data_dir.join("clouddrive.db")).await?;
        Self::build_with_store(data_dir, store, endpoints, true).await
    }

    /// 供测试使用的全内存引擎
    pub async fn open_in_memory(cache_dir: PathBuf) -> VfsResult<Arc<Self>> {
        let store = MetadataStore::open_in_memory().await?;
        Self::build_with_store(cache_dir, store, GatewayEndpoints::default(), false).await
    }

    async fn build_with_store(
        data_dir: PathBuf,
        store: MetadataStore,
        endpoints: GatewayEndpoints,
        recover_disk_async: bool,
    ) -> VfsResult<Arc<Self>> {
        let settings = store.get_system_settings().await.unwrap_or_default();
        let download_throttle = BandwidthThrottle::new(settings.max_download_speed_kbps);
        let upload_throttle = BandwidthThrottle::new(settings.max_upload_speed_kbps);
        let (events, _rx) = broadcast::channel(256);
        let availability =
            SourceAvailabilityTracker::new(settings.source_unavailable_grace_secs, events.clone());

        let meta_cache = MetaCache::new(store.clone());
        let default_cache_dir = data_dir.join("cache");
        let mount_dirs: Vec<PathBuf> = store
            .list_os_mounts()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|m| PathBuf::from(m.local_dir))
            .collect();
        let initial_cache_dir = match settings
            .disk_cache_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(custom_raw) => match validate_and_prepare_cache_dir(custom_raw, &mount_dirs) {
                Ok(dir) => dir,
                Err(err) => {
                    warn!(
                        dir = %custom_raw,
                        fallback = %default_cache_dir.display(),
                        "自定义缓存目录当前不可达或无写权限，启动时自动回退至默认缓存目录: {err}"
                    );
                    default_cache_dir.clone()
                }
            },
            None => default_cache_dir.clone(),
        };
        let chunk_cache = Arc::new(ChunkCache::with_store_and_events(
            initial_cache_dir,
            128 * 1024 * 1024,
            store.clone(),
            events.clone(),
            Arc::clone(&download_throttle),
        ));
        chunk_cache.apply_tiered_policy(&settings);

        let upload_queue = UploadQueue::new(
            store.clone(),
            events.clone(),
            Arc::clone(&download_throttle),
            Arc::clone(&upload_throttle),
            data_dir.join("spool"),
        );
        upload_queue.apply_concurrency(settings.max_preprocess_tasks, settings.max_process_tasks);
        let warmer = LibraryWarmer::new(
            settings.warmup_concurrency,
            settings.warmup_speed_limit_kbps,
        );

        let mut cache_rules_map = HashMap::new();
        for rule in store.list_folder_cache_rules(None).await.unwrap_or_default() {
            cache_rules_map.insert((rule.mount_id.clone(), rule.folder_path.clone()), rule);
        }
        let mut ttl_rules_map = HashMap::new();
        for rule in store.list_folder_ttl_rules(None).await.unwrap_or_default() {
            ttl_rules_map.insert((rule.mount_id, rule.folder_path), rule.dir_cache_ttl_secs);
        }

        let engine = Arc::new(Self {
            data_dir,
            store,
            meta_cache,
            chunk_cache,
            warmer,
            upload_queue,
            download_throttle,
            upload_throttle,
            availability,
            perf_settings: RwLock::new(settings),
            folder_cache_rules: RwLock::new(cache_rules_map),
            folder_ttl_rules: RwLock::new(ttl_rules_map),
            dir_in_flight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            factories: RwLock::new(HashMap::new()),
            mounts: RwLock::new(HashMap::new()),
            events,
            endpoints: RwLock::new(endpoints),
            started_at: Instant::now(),
        });

        if recover_disk_async {
            let cache_ref = Arc::clone(&engine.chunk_cache);
            let spool_dir = engine.data_dir.join("spool");
            let store_for_init = engine.store.clone();
            let init_retention_days = engine
                .perf_settings
                .read()
                .await
                .transfer_history_retention_days;
            let init_idle_expire_days = engine
                .perf_settings
                .read()
                .await
                .stream_cache_idle_expire_days;
            tokio::spawn(async move {
                cleanup_stale_spool_files(&spool_dir).await;
                if let Err(err) = cache_ref.recover_disk_cache_from_db().await {
                    warn!("后台恢复磁盘分段缓存索引失败: {err}");
                }
                if init_idle_expire_days > 0 {
                    let _ = cache_ref
                        .evict_expired_stream_chunks(init_idle_expire_days.saturating_mul(86_400))
                        .await;
                }
                let _ = store_for_init
                    .prune_transfer_tasks(init_retention_days, 500)
                    .await;
            });

            // 后台定时增量预热调度（每 5 分钟检查定时影视预热方案；每 12 轮 ≈ 1 小时顺带执行正片闲置过期与传输历史裁剪）
            let engine_sched = Arc::downgrade(&engine);
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(300));
                ticker.tick().await; // 跳过启动即刻 tick，避免与自动挂载争抢
                let mut tick_count: u64 = 0;
                loop {
                    ticker.tick().await;
                    tick_count = tick_count.wrapping_add(1);
                    let Some(eng) = engine_sched.upgrade() else {
                        break;
                    };
                    eng.warmer.tick_scheduled_profiles(Arc::clone(&eng)).await;
                    if tick_count % 12 == 0 {
                        let _ = eng.run_periodic_maintenance().await;
                    }
                }
            });
        } else {
            cleanup_stale_spool_files(&engine.data_dir.join("spool")).await;
            let _ = engine.chunk_cache.recover_disk_cache_from_db().await;
        }

        Ok(engine)
    }

    pub async fn register_factory(&self, factory: Arc<dyn ProviderFactory>) {
        let mut guard = self.factories.write().await;
        guard.insert(factory.provider_type().to_string(), factory);
    }

    pub async fn set_endpoints(&self, endpoints: GatewayEndpoints) {
        let mut guard = self.endpoints.write().await;
        *guard = endpoints;
    }

    pub async fn get_endpoints(&self) -> GatewayEndpoints {
        self.endpoints.read().await.clone()
    }

    pub fn http_endpoint_sync(&self) -> String {
        self.endpoints
            .try_read()
            .map(|g| g.http_endpoint.clone())
            .unwrap_or_else(|_| "http://127.0.0.1:19798".to_string())
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<VfsEvent> {
        self.events.subscribe()
    }

    /// 启动时从 SQLite 恢复全部已启用挂载点
    pub async fn load_mounts_from_db(&self) -> VfsResult<()> {
        let saved = self.store.list_mounts().await?;
        for cfg in saved {
            if !cfg.enabled {
                continue;
            }
            match self.instantiate_provider(&cfg).await {
                Ok(provider) => {
                    let mut guard = self.mounts.write().await;
                    guard.insert(cfg.id.clone(), ActiveMount { config: cfg, provider });
                }
                Err(err) => {
                    warn!(mount_id = %cfg.id, provider = %cfg.provider_type, "恢复挂载点失败: {err}");
                }
            }
        }
        Ok(())
    }

    async fn instantiate_provider(
        &self,
        cfg: &MountConfig,
    ) -> VfsResult<Arc<dyn StorageProvider>> {
        let factory = {
            let guard = self.factories.read().await;
            guard.get(&cfg.provider_type).cloned().ok_or_else(|| {
                VfsError::Config(format!("未注册的存储驱动类型: {}", cfg.provider_type))
            })?
        };
        let store = self.store.clone();
        let mount_id_for_cb = cfg.id.clone();
        let on_cookie_updated = Arc::new(move |new_cookie: String| {
            let store = store.clone();
            let mount_id = mount_id_for_cb.clone();
            tokio::spawn(async move {
                if let Err(err) = store.update_mount_cookie(&mount_id, &new_cookie).await {
                    warn!(mount_id = %mount_id, "回写续期 Cookie 到 SQLite 失败: {err}");
                }
            });
        });
        let ctx = ProviderContext {
            mount_id: cfg.id.clone(),
            on_cookie_updated: Some(on_cookie_updated),
            events: Some(self.events.clone()),
        };
        let raw = factory.create_with_context(&cfg.config_json, ctx)?;
        Ok(compose_middlewares_with_availability(
            raw,
            &cfg.middlewares,
            cfg.id.clone(),
            self.events.clone(),
            Some(Arc::clone(&self.availability)),
        ))
    }

    // ==================== 挂载点管理 ====================

    pub async fn list_mounts(&self) -> VfsResult<Vec<MountConfig>> {
        self.store.list_mounts().await
    }

    /// 返回脱敏后的挂载列表（隐藏 Cookie/密码明文，用于对外 API / 前端展示）
    pub async fn list_mounts_sanitized(&self) -> VfsResult<Vec<MountConfig>> {
        let mounts = self.store.list_mounts().await?;
        Ok(mounts.into_iter().map(|m| m.sanitized()).collect())
    }

    pub async fn get_mount(&self, mount_id: &str) -> VfsResult<MountConfig> {
        self.store
            .get_mount(mount_id)
            .await?
            .ok_or_else(|| VfsError::MountNotFound(mount_id.to_string()))
    }

    pub async fn get_mount_sanitized(&self, mount_id: &str) -> VfsResult<MountConfig> {
        Ok(self.get_mount(mount_id).await?.sanitized())
    }

    /// 列出所有当前激活在内存中的挂载配置
    pub async fn list_active_mounts(&self) -> Vec<MountConfig> {
        let guard = self.mounts.read().await;
        guard.values().map(|a| a.config.clone()).collect()
    }

    /// 按挂载路径（如 `/quark`）查找已激活的挂载点
    pub async fn find_mount_by_path(&self, mount_path: &str) -> VfsResult<Option<MountConfig>> {
        let normalized = normalize_virtual_path(mount_path.trim())?;
        let guard = self.mounts.read().await;
        Ok(guard
            .values()
            .find(|a| a.config.mount_path == normalized)
            .map(|a| a.config.clone()))
    }

    pub async fn create_mount(&self, req: CreateMountRequest) -> VfsResult<MountConfig> {
        let mount_path = normalize_virtual_path(req.mount_path.trim())?;
        if mount_path == "/" {
            return Err(VfsError::InvalidPath(
                "挂载路径不能为根路径 '/'，请指定如 '/local' 或 '/quark'".to_string(),
            ));
        }

        let existing = self.store.list_mounts().await?;
        if existing.iter().any(|m| m.mount_path == mount_path) {
            return Err(VfsError::AlreadyExists(format!(
                "挂载路径已被占用: {mount_path}"
            )));
        }

        let now = Utc::now();
        let cfg = MountConfig {
            id: Uuid::new_v4().to_string(),
            name: req.name,
            mount_path,
            provider_type: req.provider_type,
            config_json: req.config_json,
            middlewares: req.middlewares,
            cache_policy: req.cache_policy,
            meta_ttl_secs: req.meta_ttl_secs.max(5),
            enabled: true,
            created_at: now,
            updated_at: now,
        };

        let provider = self.instantiate_provider(&cfg).await?;
        self.store.upsert_mount(&cfg).await?;

        {
            let mut guard = self.mounts.write().await;
            guard.insert(
                cfg.id.clone(),
                ActiveMount {
                    config: cfg.clone(),
                    provider,
                },
            );
        }

        let _ = self.events.send(VfsEvent::MountChanged {
            mount_id: cfg.id.clone(),
            action: "created".to_string(),
        });

        Ok(cfg)
    }

    /// 幂等地确保指定挂载路径已存在（常用于 Daemon `--demo-local-dir` 快捷挂载）
    pub async fn ensure_local_demo_mount(
        &self,
        name: &str,
        mount_path: &str,
        root_dir: PathBuf,
    ) -> VfsResult<MountConfig> {
        let normalized = normalize_virtual_path(mount_path.trim())?;
        let existing = self.store.list_mounts().await?;
        if let Some(found) = existing.into_iter().find(|m| m.mount_path == normalized) {
            return Ok(found);
        }

        self.create_mount(CreateMountRequest {
            name: name.to_string(),
            mount_path: normalized,
            provider_type: "local".to_string(),
            config_json: serde_json::json!({
                "root_dir": root_dir.to_string_lossy(),
            }),
            middlewares: MiddlewareConfig::default(),
            cache_policy: CachePolicy::default(),
            meta_ttl_secs: 60,
        })
        .await
    }

    pub async fn update_mount(
        &self,
        mount_id: &str,
        req: UpdateMountRequest,
    ) -> VfsResult<MountConfig> {
        let mut cfg = self.get_mount(mount_id).await?;
        if let Some(name) = req.name {
            cfg.name = name;
        }
        if let Some(mut config_json) = req.config_json {
            // 若前端提交了脱敏后的密钥占位（含 ***），自动保留原有真实密钥
            if let (Some(new_obj), Some(old_obj)) =
                (config_json.as_object_mut(), cfg.config_json.as_object())
            {
                for secret_key in ["cookie", "password", "secret_key", "access_token"] {
                    let should_keep_old = new_obj
                        .get(secret_key)
                        .and_then(|v| v.as_str())
                        .map(|s| s.is_empty() || is_masked_secret(s))
                        .unwrap_or(false);
                    if should_keep_old {
                        if let Some(old_val) = old_obj.get(secret_key) {
                            new_obj.insert(secret_key.to_string(), old_val.clone());
                        }
                    }
                }
                for proxy_key in ["api_proxy", "data_proxy"] {
                    let keep_proxy_pw = new_obj
                        .get(proxy_key)
                        .and_then(|v| v.get("password"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.is_empty() || is_masked_secret(s))
                        .unwrap_or(false);
                    if keep_proxy_pw {
                        if let Some(old_pw) =
                            old_obj.get(proxy_key).and_then(|v| v.get("password")).cloned()
                        {
                            if let Some(pobj) =
                                new_obj.get_mut(proxy_key).and_then(|v| v.as_object_mut())
                            {
                                pobj.insert("password".to_string(), old_pw);
                            }
                        }
                    }
                }
            }
            cfg.config_json = config_json;
        }
        if let Some(middlewares) = req.middlewares {
            cfg.middlewares = middlewares;
        }
        if let Some(cache_policy) = req.cache_policy {
            cfg.cache_policy = cache_policy;
        }
        if let Some(ttl) = req.meta_ttl_secs {
            cfg.meta_ttl_secs = ttl;
        }
        if let Some(enabled) = req.enabled {
            cfg.enabled = enabled;
        }
        cfg.updated_at = Utc::now();
        self.availability.reset_mount(&cfg.id);

        if cfg.enabled {
            let provider = self.instantiate_provider(&cfg).await?;
            let mut guard = self.mounts.write().await;
            guard.insert(
                cfg.id.clone(),
                ActiveMount {
                    config: cfg.clone(),
                    provider,
                },
            );
        } else {
            let mut guard = self.mounts.write().await;
            guard.remove(&cfg.id);
        }

        self.store.upsert_mount(&cfg).await?;
        self.meta_cache.invalidate_mount(&cfg.id).await?;

        let _ = self.events.send(VfsEvent::MountChanged {
            mount_id: cfg.id.clone(),
            action: "updated".to_string(),
        });

        Ok(cfg)
    }

    pub async fn delete_mount(&self, mount_id: &str) -> VfsResult<()> {
        let _ = self.chunk_cache.invalidate_mount(mount_id).await;
        {
            let mut guard = self.mounts.write().await;
            guard.remove(mount_id);
        }
        self.meta_cache.invalidate_mount(mount_id).await?;
        let deleted = self.store.delete_mount(mount_id).await?;
        if !deleted {
            return Err(VfsError::MountNotFound(mount_id.to_string()));
        }
        let _ = self.events.send(VfsEvent::MountChanged {
            mount_id: mount_id.to_string(),
            action: "deleted".to_string(),
        });
        Ok(())
    }

    pub async fn check_mount_health(&self, mount_id: &str) -> VfsResult<ProviderHealth> {
        let (_, provider) = self.active_mount(mount_id).await?;
        provider.health_check().await
    }

    /// 将完整统一路径（如 `/local-demo/movies/test.mp4`）路由至对应挂载点与挂载内相对路径
    pub async fn resolve_mount_by_full_path(
        &self,
        full_path: &str,
    ) -> VfsResult<Option<(MountConfig, String)>> {
        let normalized = normalize_virtual_path(full_path)?;
        if normalized == "/" {
            return Ok(None);
        }

        let guard = self.mounts.read().await;
        let mut best: Option<(MountConfig, String)> = None;
        for active in guard.values() {
            let mp = &active.config.mount_path;
            if normalized == *mp {
                best = Some((active.config.clone(), "/".to_string()));
                break;
            }
            let prefix = format!("{mp}/");
            if let Some(rest) = normalized.strip_prefix(&prefix) {
                let rel = normalize_virtual_path(&format!("/{rest}"))?;
                let should_replace = best
                    .as_ref()
                    .map(|(cur, _)| mp.len() > cur.mount_path.len())
                    .unwrap_or(true);
                if should_replace {
                    best = Some((active.config.clone(), rel));
                }
            }
        }
        Ok(best)
    }

    async fn active_mount(&self, mount_id: &str) -> VfsResult<(MountConfig, Arc<dyn StorageProvider>)> {
        let guard = self.mounts.read().await;
        let active = guard
            .get(mount_id)
            .ok_or_else(|| VfsError::MountNotFound(mount_id.to_string()))?;
        Ok((active.config.clone(), Arc::clone(&active.provider)))
    }

    // ==================== VFS 文件操作 ====================

    /// 将挂载点内的 POSIX 虚拟路径解析为具体 `VfsNode`（兼容 ID 型与路径型驱动）
    pub async fn stat(&self, mount_id: &str, virtual_path: &str) -> VfsResult<VfsNode> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (cfg, provider) = self.active_mount(mount_id).await?;

        if normalized == "/" {
            return Ok(VfsNode {
                id: provider.root_id().to_string(),
                parent_id: provider.root_id().to_string(),
                name: cfg.name,
                kind: NodeKind::Directory,
                size: 0,
                modified_at: Some(cfg.updated_at),
                hash: None,
                extra: HashMap::new(),
            });
        }

        // 先尝试命中元数据缓存（遵循所在目录独立 TTL 覆盖，ttl==0 表示永不过期）
        let parent_for_ttl = split_parent_and_name(&normalized)
            .map(|(p, _)| p)
            .unwrap_or_else(|| "/".to_string());
        let effective_ttl = self
            .resolve_effective_meta_ttl(mount_id, &parent_for_ttl, cfg.meta_ttl_secs)
            .await;
        if let Some(cached) = self
            .meta_cache
            .get_by_path(mount_id, &normalized, effective_ttl)
            .await?
        {
            return Ok(cached);
        }

        // 路径型驱动（root_id == "/"）可直接按规范化路径 stat
        if provider.root_id() == "/" {
            let node = provider.stat(&normalized).await?;
            self.meta_cache.put_node(mount_id, &normalized, &node).await?;
            return Ok(node);
        }

        // ID 型驱动（如夸克）逐级沿目录树定位 node_id 并回填缓存
        let mut current_id = provider.root_id().to_string();
        let mut current_path = "/".to_string();
        let segments: Vec<&str> = normalized.trim_start_matches('/').split('/').collect();

        for (idx, seg) in segments.iter().enumerate() {
            let children = self
                .list_dir_by_id(
                    mount_id,
                    &cfg,
                    &provider,
                    &current_id,
                    &current_path,
                    &ListOptions::default(),
                )
                .await?;
            let next = children
                .into_iter()
                .find(|c| c.name == *seg)
                .ok_or_else(|| VfsError::NotFound(format!("{mount_id}:{normalized}")))?;

            current_path = if current_path == "/" {
                format!("/{seg}")
            } else {
                format!("{current_path}/{seg}")
            };
            if idx + 1 == segments.len() {
                return Ok(next);
            }
            current_id = next.id;
        }

        Err(VfsError::NotFound(format!("{mount_id}:{normalized}")))
    }

    pub async fn list_dir(
        &self,
        mount_id: &str,
        virtual_path: &str,
        options: &ListOptions,
    ) -> VfsResult<Vec<VfsNode>> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (cfg, provider) = self.active_mount(mount_id).await?;
        let dir_node = self.stat(mount_id, &normalized).await?;
        if dir_node.kind != NodeKind::Directory {
            return Err(VfsError::InvalidPath(format!(
                "目标不是目录: {normalized}"
            )));
        }

        self.list_dir_by_id(mount_id, &cfg, &provider, &dir_node.id, &normalized, options)
            .await
    }

    async fn list_dir_by_id(
        &self,
        mount_id: &str,
        cfg: &MountConfig,
        provider: &Arc<dyn StorageProvider>,
        dir_id: &str,
        dir_virtual_path: &str,
        options: &ListOptions,
    ) -> VfsResult<Vec<VfsNode>> {
        let effective_ttl = self
            .resolve_effective_meta_ttl(mount_id, dir_virtual_path, cfg.meta_ttl_secs)
            .await;
        if !options.force_refresh {
            if let Some(cached) = self
                .meta_cache
                .get_dir(mount_id, dir_id, effective_ttl)
                .await?
            {
                return Ok(cached);
            }

            // 目录列举 Singleflight 去重：并发 PROPFIND / FUSE / NFS 扫同一目录合并为 1 次上游 API
            let key = (mount_id.to_string(), dir_id.to_string());
            let existing_rx = {
                let mut map = self
                    .dir_in_flight
                    .lock()
                    .map_err(|_| VfsError::Internal("dir_in_flight 锁已中毒".to_string()))?;
                if let Some(tx) = map.get(&key) {
                    Some(tx.subscribe())
                } else {
                    let (tx, _rx) = broadcast::channel(1);
                    map.insert(key.clone(), tx);
                    None
                }
            };

            if let Some(mut rx) = existing_rx {
                let res = rx
                    .recv()
                    .await
                    .map_err(|e| VfsError::Internal(format!("等待并发目录列举失败: {e}")))?;
                return res.map_err(VfsError::Provider);
            }

            let _guard = DirInFlightGuard {
                map: Arc::clone(&self.dir_in_flight),
                key: key.clone(),
            };
            let fetch_res = async {
                let upstream = match provider.list_dir(dir_id, options).await {
                    Ok(list) => list,
                    Err(err) => {
                        if matches!(err, VfsError::NotFound(_)) && dir_virtual_path != "/" {
                            self.evict_missing_dir_locally(mount_id, dir_virtual_path, Some(dir_id))
                                .await;
                        }
                        return Err(err);
                    }
                };
                let nodes = self
                    .meta_cache
                    .merge_recent_children(mount_id, dir_id, upstream)
                    .await;
                let max_meta_entries = self.perf_settings.read().await.max_meta_entries;
                let diff = self
                    .meta_cache
                    .put_dir_with_diff(mount_id, dir_id, dir_virtual_path, &nodes, max_meta_entries)
                    .await?;
                self.reconcile_dir_after_refresh(mount_id, diff).await;
                Ok::<Vec<VfsNode>, VfsError>(nodes)
            }
            .await;

            let broadcast_val = match &fetch_res {
                Ok(nodes) => Ok(nodes.clone()),
                Err(err) => Err(err.to_string()),
            };
            if let Ok(map) = self.dir_in_flight.lock() {
                if let Some(tx) = map.get(&key) {
                    let _ = tx.send(broadcast_val);
                }
            }
            return fetch_res;
        }

        let upstream = match provider.list_dir(dir_id, options).await {
            Ok(list) => list,
            Err(err) => {
                if matches!(err, VfsError::NotFound(_)) && dir_virtual_path != "/" {
                    self.evict_missing_dir_locally(mount_id, dir_virtual_path, Some(dir_id))
                        .await;
                }
                return Err(err);
            }
        };
        let max_meta_entries = self.perf_settings.read().await.max_meta_entries;
        let diff = self
            .meta_cache
            .put_dir_with_diff(mount_id, dir_id, dir_virtual_path, &upstream, max_meta_entries)
            .await?;
        self.reconcile_dir_after_refresh(mount_id, diff).await;
        Ok(upstream)
    }

    /// 目录刷新差集自动回收：同步清除远端已删除文件/子目录与被修改文件的本地 L1/L2-Hot/L2-Stream 缓存与子树元数据，
    /// 并对同目录改名与跨目录移动提供零误伤保护。
    async fn reconcile_dir_after_refresh(&self, mount_id: &str, diff: DirReconcileDiff) {
        if diff.removed_files.is_empty()
            && diff.removed_dirs.is_empty()
            && diff.modified_files.is_empty()
        {
            return;
        }

        let mut reclaimed = 0u64;

        // 1. 同 node_id 但体积或 mtime 变化（远端原地覆盖）：主动失效旧版本分块
        for (_, old_file) in diff.modified_files {
            reclaimed = reclaimed.saturating_add(
                self.chunk_cache.invalidate_node(mount_id, &old_file.id).await,
            );
        }

        // 2. 本目录消失的旧文件：先确认未因跨目录移动而存在于其他已刷新目录，再清理双池缓存
        for (_, old_file) in diff.removed_files {
            let moved_elsewhere = self
                .store
                .vfs_node_id_exists(mount_id, &old_file.id)
                .await
                .unwrap_or(false);
            if !moved_elsewhere {
                reclaimed = reclaimed.saturating_add(
                    self.chunk_cache.invalidate_node(mount_id, &old_file.id).await,
                );
            }
        }

        // 3. 本目录消失的旧子文件夹：先提取子树 ID 并清理子树元数据，再按全局存在性回收整棵子树磁盘缓存
        for (old_dir_path, old_dir) in diff.removed_dirs {
            let (subtree_file_ids, mut subtree_dir_ids) = self
                .store
                .list_vfs_subtree_ids(mount_id, &old_dir_path)
                .await
                .unwrap_or_default();
            if !subtree_dir_ids.iter().any(|id| id == &old_dir.id) {
                subtree_dir_ids.push(old_dir.id.clone());
            }

            let _ = self
                .meta_cache
                .purge_removed_subtree(mount_id, &old_dir_path, &subtree_dir_ids, None)
                .await;

            let dir_moved_elsewhere = self
                .store
                .vfs_node_id_exists(mount_id, &old_dir.id)
                .await
                .unwrap_or(false);
            if !dir_moved_elsewhere {
                reclaimed = reclaimed.saturating_add(
                    self.chunk_cache
                        .invalidate_path_prefix(mount_id, &old_dir_path)
                        .await,
                );
            }

            for fid in subtree_file_ids {
                let moved_elsewhere = self
                    .store
                    .vfs_node_id_exists(mount_id, &fid)
                    .await
                    .unwrap_or(false);
                if !moved_elsewhere {
                    reclaimed = reclaimed.saturating_add(
                        self.chunk_cache.invalidate_node(mount_id, &fid).await,
                    );
                }
            }
        }

        if reclaimed > 0 {
            debug!(
                mount_id = %mount_id,
                reclaimed_bytes = reclaimed,
                "目录刷新差集已自动回收远端删除/变更文件的本地缓存"
            );
            let _ = self.events.send(VfsEvent::CachePurged {
                reclaimed_bytes: reclaimed,
                scope: CachePurgeScope::All,
            });
        }
    }

    /// 当上游读取/解链明确返回 `VfsError::NotFound` 时，被动自愈清理该单文件的本地元数据与双池缓存
    pub async fn evict_missing_file_locally(
        &self,
        mount_id: &str,
        virtual_path: &str,
        node: &VfsNode,
    ) {
        let _ = self
            .meta_cache
            .remove_file_node(mount_id, &node.parent_id, virtual_path, &node.name)
            .await;
        self.meta_cache.invalidate_path(mount_id, virtual_path).await;
        let reclaimed = self.chunk_cache.invalidate_node(mount_id, &node.id).await;
        if reclaimed > 0 {
            let _ = self.events.send(VfsEvent::CachePurged {
                reclaimed_bytes: reclaimed,
                scope: CachePurgeScope::All,
            });
        }
    }

    /// 当上游列目录明确返回 `VfsError::NotFound` 时，被动自愈清理该目录整棵子树的元数据与双池缓存
    pub async fn evict_missing_dir_locally(
        &self,
        mount_id: &str,
        folder_path: &str,
        dir_id: Option<&str>,
    ) {
        let Ok(norm) = normalize_virtual_path(folder_path) else {
            return;
        };
        if norm == "/" {
            return;
        }

        let parent_entry = self
            .store
            .get_vfs_node_by_path(mount_id, &norm)
            .await
            .ok()
            .flatten()
            .map(|(n, _)| (n.parent_id, n.name));

        let (subtree_file_ids, mut subtree_dir_ids) = self
            .store
            .list_vfs_subtree_ids(mount_id, &norm)
            .await
            .unwrap_or_default();
        if let Some(did) = dir_id {
            if !subtree_dir_ids.iter().any(|id| id == did) {
                subtree_dir_ids.push(did.to_string());
            }
        }

        let _ = self
            .meta_cache
            .purge_removed_subtree(
                mount_id,
                &norm,
                &subtree_dir_ids,
                parent_entry
                    .as_ref()
                    .map(|(pid, name)| (pid.as_str(), name.as_str())),
            )
            .await;

        let mut reclaimed = self.chunk_cache.invalidate_path_prefix(mount_id, &norm).await;
        for fid in subtree_file_ids {
            let moved_elsewhere = self
                .store
                .vfs_node_id_exists(mount_id, &fid)
                .await
                .unwrap_or(false);
            if !moved_elsewhere {
                reclaimed = reclaimed.saturating_add(
                    self.chunk_cache.invalidate_node(mount_id, &fid).await,
                );
            }
        }
        if reclaimed > 0 {
            let _ = self.events.send(VfsEvent::CachePurged {
                reclaimed_bytes: reclaimed,
                scope: CachePurgeScope::All,
            });
        }
    }

    pub async fn resolve_download(
        &self,
        mount_id: &str,
        virtual_path: &str,
    ) -> VfsResult<(VfsNode, DownloadTarget)> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (_, provider) = self.active_mount(mount_id).await?;
        let node = self.stat(mount_id, &normalized).await?;
        if node.kind != NodeKind::File {
            return Err(VfsError::InvalidPath(format!(
                "目录不支持下载: {normalized}"
            )));
        }
        let target = match provider.resolve_download(&node.id).await {
            Ok(t) => t,
            Err(err) => {
                if matches!(err, VfsError::NotFound(_)) {
                    self.evict_missing_file_locally(mount_id, &normalized, &node)
                        .await;
                }
                return Err(err);
            }
        };
        Ok((node, target))
    }

    /// 判断 HTTP `/stream` 入口是否需要尝试 302 重定向；
    /// 走本机代理模式（如夸克原画、加密或 `ProxyOnly`）时返回 `false`，允许直接命中本地缓存做到 0 次上游解链 API
    pub async fn should_try_302_redirect(&self, mount_id: &str) -> VfsResult<bool> {
        let (cfg, _) = self.active_mount(mount_id).await?;
        if cfg.middlewares.crypto.enabled || cfg.middlewares.route_mode == RouteMode::ProxyOnly {
            return Ok(false);
        }
        if cfg.provider_type == "quark" {
            let prefer_transcode = cfg
                .config_json
                .get("prefer_transcode_302")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            return Ok(prefer_transcode);
        }
        if cfg.provider_type == "local" {
            return Ok(false);
        }
        Ok(true)
    }

    /// 一次性解析只读文件句柄（供 WebDAV / macFUSE / NFSv3 / HTTP 复用，消除高频分片读的重复 stat 与规则计算）
    pub async fn prepare_read_handle(
        &self,
        mount_id: &str,
        virtual_path: &str,
    ) -> VfsResult<ResolvedReadHandle> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (cfg, provider) = self.active_mount(mount_id).await?;
        let node = self.stat(mount_id, &normalized).await?;
        if node.kind != NodeKind::File {
            return Err(VfsError::InvalidPath(format!(
                "目录不支持字节流读取: {normalized}"
            )));
        }
        let allow_disk_cache = self
            .should_disk_cache_file(mount_id, &normalized, &node, &cfg.cache_policy)
            .await;
        Ok(ResolvedReadHandle {
            mount_id: mount_id.to_string(),
            virtual_path: normalized,
            node,
            policy: cfg.cache_policy,
            allow_disk_cache,
            provider,
        })
    }

    /// 基于已预解析的 `ResolvedReadHandle` 直接流式读取区间 `[start, end)`（0 次重复 stat 与规则查询；遇上游 `NotFound` 自动自愈）
    pub async fn read_range_stream_resolved(
        &self,
        handle: &ResolvedReadHandle,
        start: u64,
        end: u64,
    ) -> VfsResult<ByteStream> {
        let stream = match self
            .chunk_cache
            .read_range_stream_with_options(
                handle.mount_id.clone(),
                handle.virtual_path.clone(),
                Arc::clone(&handle.provider),
                handle.node.clone(),
                handle.policy.clone(),
                handle.allow_disk_cache,
                start,
                end,
            )
            .await
        {
            Ok(s) => s,
            Err(err) => {
                if matches!(err, VfsError::NotFound(_)) {
                    self.evict_missing_file_locally(
                        &handle.mount_id,
                        &handle.virtual_path,
                        &handle.node,
                    )
                    .await;
                }
                return Err(err);
            }
        };

        let meta_cache = self.meta_cache.clone();
        let chunk_cache = Arc::clone(&self.chunk_cache);
        let events = self.events.clone();
        let mount_id = handle.mount_id.clone();
        let virtual_path = handle.virtual_path.clone();
        let node = handle.node.clone();

        let guarded = stream.then(move |item| {
            let meta_cache = meta_cache.clone();
            let chunk_cache = Arc::clone(&chunk_cache);
            let events = events.clone();
            let mount_id = mount_id.clone();
            let virtual_path = virtual_path.clone();
            let node = node.clone();
            async move {
                if matches!(item, Err(VfsError::NotFound(_))) {
                    let _ = meta_cache
                        .remove_file_node(&mount_id, &node.parent_id, &virtual_path, &node.name)
                        .await;
                    meta_cache.invalidate_path(&mount_id, &virtual_path).await;
                    let reclaimed = chunk_cache.invalidate_node(&mount_id, &node.id).await;
                    if reclaimed > 0 {
                        let _ = events.send(VfsEvent::CachePurged {
                            reclaimed_bytes: reclaimed,
                            scope: CachePurgeScope::All,
                        });
                    }
                }
                item
            }
        });

        Ok(Box::pin(guarded))
    }

    /// 登记前台读取会话租约（供 WebDAV / macFUSE / NFSv3 通知预热引擎前台正在观影）
    pub fn acquire_foreground_lease(&self, ttl: Duration) -> u64 {
        self.chunk_cache.acquire_foreground_lease(ttl)
    }

    pub fn touch_foreground_lease(&self, lease_id: u64, ttl: Duration) {
        self.chunk_cache.touch_foreground_lease(lease_id, ttl);
    }

    pub fn release_foreground_lease(&self, lease_id: u64) {
        self.chunk_cache.release_foreground_lease(lease_id);
    }

    /// 流式读取指定文件的半开字节区间 `[start, end)`，透明经过物理双池与目录级分段磁盘缓存
    pub async fn read_range_stream(
        &self,
        mount_id: &str,
        virtual_path: &str,
        start: u64,
        end: u64,
    ) -> VfsResult<(VfsNode, ByteStream)> {
        let handle = self.prepare_read_handle(mount_id, virtual_path).await?;
        let stream = self.read_range_stream_resolved(&handle, start, end).await?;
        Ok((handle.node, stream))
    }

    pub async fn create_dir(&self, mount_id: &str, virtual_path: &str) -> VfsResult<VfsNode> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (parent_path, name) = split_parent_and_name(&normalized)
            .ok_or_else(|| VfsError::InvalidPath("不能创建根目录".to_string()))?;
        let (_, provider) = self.active_mount(mount_id).await?;
        let parent = self.stat(mount_id, &parent_path).await?;
        let created = provider.create_dir(&parent.id, &name).await?;
        self.meta_cache
            .upsert_child_node(mount_id, &parent.id, &normalized, &created)
            .await?;
        Ok(created)
    }

    pub async fn rename(
        &self,
        mount_id: &str,
        virtual_path: &str,
        new_name: &str,
    ) -> VfsResult<()> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (parent_path, old_name) = split_parent_and_name(&normalized)
            .ok_or_else(|| VfsError::InvalidPath("不能重命名根目录".to_string()))?;
        let (_, provider) = self.active_mount(mount_id).await?;
        let node = self.stat(mount_id, &normalized).await?;
        let parent = self.stat(mount_id, &parent_path).await?;
        provider.rename(&node.id, new_name).await?;

        let new_path = if parent_path == "/" {
            format!("/{new_name}")
        } else {
            format!("{parent_path}/{new_name}")
        };

        let mut updated = node.clone();
        updated.name = new_name.to_string();
        if provider.root_id() == "/" {
            updated.id = new_path.clone();
        }
        updated.parent_id = parent.id.clone();

        if node.kind == NodeKind::File {
            self.meta_cache
                .rename_file_node(
                    mount_id,
                    &parent.id,
                    &normalized,
                    &new_path,
                    &old_name,
                    new_name,
                    &updated,
                )
                .await?;
        } else {
            self.meta_cache
                .invalidate_folder_prefix(
                    mount_id,
                    Some(&parent.id),
                    &normalized,
                    Some(&old_name),
                    Some(&node.id),
                )
                .await?;
            self.meta_cache
                .upsert_child_node(mount_id, &parent.id, &new_path, &updated)
                .await?;
        }
        Ok(())
    }

    pub async fn delete(&self, mount_id: &str, virtual_path: &str) -> VfsResult<()> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (parent_path, name) = split_parent_and_name(&normalized)
            .ok_or_else(|| VfsError::InvalidPath("禁止删除根目录".to_string()))?;
        let (_, provider) = self.active_mount(mount_id).await?;
        let node = self.stat(mount_id, &normalized).await?;
        let parent = self.stat(mount_id, &parent_path).await?;
        provider.delete(&node.id).await?;

        if node.kind == NodeKind::File {
            let _ = self.chunk_cache.invalidate_node(mount_id, &node.id).await;
            self.meta_cache
                .remove_file_node(mount_id, &parent.id, &normalized, &name)
                .await?;
        } else {
            let _ = self
                .chunk_cache
                .invalidate_path_prefix(mount_id, &normalized)
                .await;
            self.meta_cache
                .invalidate_folder_prefix(
                    mount_id,
                    Some(&parent.id),
                    &normalized,
                    Some(&name),
                    Some(&node.id),
                )
                .await?;
        }
        Ok(())
    }

    /// 同步执行并追踪上传任务（写入 transfer_tasks 表、实时广播进度并即时回填目录元数据缓存）
    /// 主动向内部事件总线广播事件（供挂载暂存拒收引导、访达右键唤起等模块复用）
    pub fn emit_event(&self, event: VfsEvent) {
        let _ = self.events.send(event);
    }

    /// 同步执行并追踪统一零落盘载荷上传（支持纯内存直传与原文件流式，完成后即时回填目录元数据缓存）
    pub async fn upload_payload_tracked(
        &self,
        mount_id: &str,
        parent_virtual_path: &str,
        file_name: String,
        payload: UploadPayload,
    ) -> VfsResult<VfsNode> {
        let (_, provider) = self.active_mount(mount_id).await?;
        let parent_norm = normalize_virtual_path(parent_virtual_path)?;
        let parent = self.stat(mount_id, &parent_norm).await?;
        let dst = if parent_norm == "/" {
            format!("/{file_name}")
        } else {
            format!("{parent_norm}/{file_name}")
        };
        let old_node_id = self.stat(mount_id, &dst).await.ok().map(|n| n.id);
        let node = self
            .upload_queue
            .run_upload_payload_tracked_with_op(
                mount_id.to_string(),
                provider,
                parent.id.clone(),
                file_name,
                payload,
                dst.clone(),
                TransferOperatorType::MountWrite,
            )
            .await?;
        if let Some(old_id) = old_node_id {
            let _ = self.chunk_cache.invalidate_node(mount_id, &old_id).await;
        }
        let _ = self.chunk_cache.invalidate_node(mount_id, &node.id).await;
        self.meta_cache
            .upsert_child_node(mount_id, &parent.id, &dst, &node)
            .await?;
        Ok(node)
    }

    /// 同步执行并追踪本地文件上传（兼容旧调用方）
    pub async fn upload_file_tracked(
        &self,
        mount_id: &str,
        parent_virtual_path: &str,
        file_name: String,
        local_path: PathBuf,
    ) -> VfsResult<VfsNode> {
        self.upload_payload_tracked(
            mount_id,
            parent_virtual_path,
            file_name,
            UploadPayload::local_file(local_path),
        )
        .await
    }

    /// 异步入队统一零落盘载荷上传，完成后精准回填 `MetaCache` 并通过事件总线刷新前端目录
    pub async fn enqueue_upload_payload(
        &self,
        mount_id: &str,
        parent_virtual_path: &str,
        file_name: String,
        payload: UploadPayload,
        operator_type: TransferOperatorType,
    ) -> VfsResult<TransferTask> {
        let (_, provider) = self.active_mount(mount_id).await?;
        let parent_norm = normalize_virtual_path(parent_virtual_path)?;
        let parent = self.stat(mount_id, &parent_norm).await?;
        let dst = if parent_norm == "/" {
            format!("/{file_name}")
        } else {
            format!("{parent_norm}/{file_name}")
        };
        let old_node_id = self.stat(mount_id, &dst).await.ok().map(|n| n.id);
        let meta_cache = self.meta_cache.clone();
        let chunk_cache = Arc::clone(&self.chunk_cache);
        let cb_mount_id = mount_id.to_string();
        let cb_parent_id = parent.id.clone();
        let cb_dst = dst.clone();
        let on_complete: UploadCompleteCallback = Arc::new(move |node| {
            let meta = meta_cache.clone();
            let cache = Arc::clone(&chunk_cache);
            let mid = cb_mount_id.clone();
            let pid = cb_parent_id.clone();
            let path = cb_dst.clone();
            let old_id = old_node_id.clone();
            tokio::spawn(async move {
                if let Some(oid) = old_id {
                    let _ = cache.invalidate_node(&mid, &oid).await;
                }
                let _ = cache.invalidate_node(&mid, &node.id).await;
                let _ = meta.upsert_child_node(&mid, &pid, &path, &node).await;
            });
        });

        self.upload_queue
            .enqueue_upload_payload_with_op(
                mount_id.to_string(),
                provider,
                parent.id,
                file_name,
                payload,
                dst,
                operator_type,
                Some(on_complete),
            )
            .await
    }

    pub async fn enqueue_upload(
        &self,
        mount_id: &str,
        parent_virtual_path: &str,
        file_name: String,
        local_path: PathBuf,
    ) -> VfsResult<TransferTask> {
        self.enqueue_upload_payload(
            mount_id,
            parent_virtual_path,
            file_name,
            UploadPayload::local_file(local_path),
            TransferOperatorType::ManualUpload,
        )
        .await
    }

    /// 批量/递归入队本机文件与目录（零临时文件落盘、支持空目录创建、自动跳过系统隐藏垃圾与忽略后缀、防符号链接循环并遵守队列背压水位）
    pub async fn enqueue_upload_paths(
        &self,
        mount_id: &str,
        parent_virtual_path: &str,
        local_paths: Vec<PathBuf>,
    ) -> VfsResult<BatchUploadSummary> {
        if local_paths.is_empty() {
            return Ok(BatchUploadSummary::default());
        }
        let parent_norm = normalize_virtual_path(parent_virtual_path)?;
        // 预先校验目标挂载点与目标父目录存在
        let _ = self.stat(mount_id, &parent_norm).await?;
        let perf = self.get_performance_settings().await;
        let ignored_exts: HashSet<String> = perf
            .upload_ignored_extensions
            .iter()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        let high_water = perf.queue_high_water.max(64);
        let low_water = perf.queue_low_water.min(high_water.saturating_sub(1)).max(16);

        let mut summary = BatchUploadSummary::default();
        let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
        // 广度优先队列：(本机路径, 对应的云盘父虚拟目录)
        let mut queue: VecDeque<(PathBuf, String)> = VecDeque::new();
        for p in local_paths {
            queue.push_back((p, parent_norm.clone()));
        }

        while let Some((src_path, target_parent)) = queue.pop_front() {
            let meta = match tokio::fs::metadata(&src_path).await {
                Ok(m) => m,
                Err(_) => {
                    summary.skipped_items += 1;
                    continue;
                }
            };
            let Some(name_os) = src_path.file_name() else {
                summary.skipped_items += 1;
                continue;
            };
            let name = name_os.to_string_lossy().to_string();
            if should_skip_intake_name(&name, &ignored_exts, meta.is_dir()) {
                summary.skipped_items += 1;
                continue;
            }

            if meta.is_dir() {
                if let Ok(canon) = tokio::fs::canonicalize(&src_path).await {
                    if !visited_dirs.insert(canon) {
                        summary.skipped_items += 1;
                        continue;
                    }
                }
                let child_virtual = join_virtual(&target_parent, &name);
                // 若云盘目录已存在直接复用，否则新建（空目录也会保留）
                if self.stat(mount_id, &child_virtual).await.is_err() {
                    self.create_dir(mount_id, &child_virtual).await?;
                    summary.created_dirs += 1;
                }
                let mut entries = match tokio::fs::read_dir(&src_path).await {
                    Ok(rd) => rd,
                    Err(_) => {
                        summary.skipped_items += 1;
                        continue;
                    }
                };
                let mut children = Vec::new();
                while let Ok(Some(entry)) = entries.next_entry().await {
                    children.push(entry.path());
                }
                children.sort();
                for child in children {
                    queue.push_back((child, child_virtual.clone()));
                }
            } else if meta.is_file() {
                // 背压水位保护：活跃队列超过高水位时等待回落到低水位再继续排入
                if self.upload_queue.active_task_count() >= high_water {
                    while self.upload_queue.active_task_count() > low_water {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                let task = self
                    .enqueue_upload_payload(
                        mount_id,
                        &target_parent,
                        name,
                        UploadPayload::local_file(src_path),
                        TransferOperatorType::ManualUpload,
                    )
                    .await?;
                summary.accepted_files += 1;
                summary.task_ids.push(task.id);
            } else {
                summary.skipped_items += 1;
            }
        }

        Ok(summary)
    }

    // ==================== 性能策略、目录缓存/TTL规则、显式预读与高阶传输 ====================

    pub async fn get_performance_settings(&self) -> SystemPerformanceSettings {
        self.perf_settings.read().await.clone()
    }

    pub async fn update_performance_settings(
        &self,
        mut settings: SystemPerformanceSettings,
    ) -> VfsResult<SystemPerformanceSettings> {
        let default_cache_dir = self.default_cache_dir();
        let normalized_custom = settings
            .disk_cache_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let target_cache_dir = if let Some(ref custom_raw) = normalized_custom {
            let mount_dirs: Vec<PathBuf> = self
                .store
                .list_os_mounts()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|m| PathBuf::from(m.local_dir))
                .collect();
            let validated = validate_and_prepare_cache_dir(custom_raw, &mount_dirs)?;
            if validated == default_cache_dir {
                settings.disk_cache_dir = None;
            } else {
                settings.disk_cache_dir = Some(validated.to_string_lossy().to_string());
            }
            validated
        } else {
            settings.disk_cache_dir = None;
            default_cache_dir
        };

        let dir_changed = target_cache_dir != self.chunk_cache.cache_dir();
        if dir_changed {
            // 切换缓存目录前先中止在途预热任务，防止并发写向旧目录
            self.warmer.cancel_all(self);
            let report = self.chunk_cache.switch_cache_dir(target_cache_dir).await?;
            let _ = self.events.send(VfsEvent::CachePurged {
                reclaimed_bytes: report.reclaimed_bytes,
                scope: report.scope,
            });
        }

        self.store.save_system_settings(&settings).await?;
        self.download_throttle
            .set_limit_kbps(settings.max_download_speed_kbps);
        self.upload_throttle
            .set_limit_kbps(settings.max_upload_speed_kbps);
        self.chunk_cache.apply_tiered_policy(&settings);
        let mut auto_reclaimed = self.chunk_cache.enforce_pool_quotas().await.unwrap_or(0);
        if settings.stream_cache_idle_expire_days > 0 {
            auto_reclaimed = auto_reclaimed.saturating_add(
                self.chunk_cache
                    .evict_expired_stream_chunks(
                        settings.stream_cache_idle_expire_days.saturating_mul(86_400),
                    )
                    .await
                    .unwrap_or(0),
            );
        }
        if auto_reclaimed > 0 {
            let _ = self.events.send(VfsEvent::CachePurged {
                reclaimed_bytes: auto_reclaimed,
                scope: CachePurgeScope::All,
            });
        }
        let _ = self
            .store
            .prune_transfer_tasks(settings.transfer_history_retention_days, 500)
            .await;
        self.warmer
            .apply_settings(settings.warmup_concurrency, settings.warmup_speed_limit_kbps);
        self.upload_queue
            .apply_concurrency(settings.max_preprocess_tasks, settings.max_process_tasks);
        self.availability
            .set_grace_secs(settings.source_unavailable_grace_secs);
        *self.perf_settings.write().await = settings.clone();
        let _ = self.events.send(VfsEvent::SettingsUpdated);
        Ok(settings)
    }

    /// 定时后台维护：按闲置天数清理过期 `L2-Stream` 正片分片（绝不触碰 `L2-Hot`）并裁剪过期终态传输记录
    pub async fn run_periodic_maintenance(&self) -> VfsResult<(u64, u64)> {
        let perf = self.perf_settings.read().await.clone();
        let mut reclaimed = self.chunk_cache.enforce_pool_quotas().await?;
        if perf.stream_cache_idle_expire_days > 0 {
            reclaimed = reclaimed.saturating_add(
                self.chunk_cache
                    .evict_expired_stream_chunks(
                        perf.stream_cache_idle_expire_days.saturating_mul(86_400),
                    )
                    .await?,
            );
        }
        if reclaimed > 0 {
            let _ = self.events.send(VfsEvent::CachePurged {
                reclaimed_bytes: reclaimed,
                scope: CachePurgeScope::StreamOnly,
            });
        }
        let pruned_tasks = self
            .store
            .prune_transfer_tasks(perf.transfer_history_retention_days, 500)
            .await?;
        Ok((reclaimed, pruned_tasks))
    }

    /// 默认磁盘缓存根目录（`<data_dir>/cache`）
    pub fn default_cache_dir(&self) -> PathBuf {
        self.data_dir.join("cache")
    }

    pub async fn list_folder_cache_rules(
        &self,
        mount_id: Option<&str>,
    ) -> VfsResult<Vec<FolderCacheRule>> {
        self.store.list_folder_cache_rules(mount_id).await
    }

    pub async fn upsert_folder_cache_rule(
        &self,
        mut rule: FolderCacheRule,
    ) -> VfsResult<FolderCacheRule> {
        rule.folder_path = normalize_virtual_path(&rule.folder_path)?;
        rule.updated_at = Utc::now();
        self.store.upsert_folder_cache_rule(&rule).await?;
        self.folder_cache_rules
            .write()
            .await
            .insert((rule.mount_id.clone(), rule.folder_path.clone()), rule.clone());
        Ok(rule)
    }

    pub async fn delete_folder_cache_rule(
        &self,
        mount_id: &str,
        folder_path: &str,
    ) -> VfsResult<bool> {
        let norm = normalize_virtual_path(folder_path)?;
        let deleted = self.store.delete_folder_cache_rule(mount_id, &norm).await?;
        self.folder_cache_rules
            .write()
            .await
            .remove(&(mount_id.to_string(), norm));
        Ok(deleted)
    }

    /// 沿目录树最长前缀继承解析生效的目录缓存规则
    pub async fn resolve_effective_cache_rule(
        &self,
        mount_id: &str,
        folder_path: &str,
    ) -> Option<EffectiveFolderCacheRule> {
        let norm = normalize_virtual_path(folder_path).ok()?;
        let rules = self.folder_cache_rules.read().await;
        for ancestor in ancestor_paths(&norm) {
            if let Some(rule) = rules.get(&(mount_id.to_string(), ancestor.clone())) {
                let inherited_from = (ancestor != norm).then_some(ancestor);
                return Some(EffectiveFolderCacheRule {
                    rule: rule.clone(),
                    inherited_from,
                });
            }
        }
        None
    }

    async fn should_disk_cache_file(
        &self,
        mount_id: &str,
        virtual_path: &str,
        node: &VfsNode,
        mount_policy: &CachePolicy,
    ) -> bool {
        let folder = split_parent_and_name(virtual_path)
            .map(|(p, _)| p)
            .unwrap_or_else(|| "/".to_string());
        if let Some(eff) = self.resolve_effective_cache_rule(mount_id, &folder).await {
            return eff.rule.should_cache_file(&node.name, node.size);
        }
        mount_policy.should_cache_file(&node.name, node.size)
    }

    pub async fn list_folder_ttl_rules(
        &self,
        mount_id: Option<&str>,
    ) -> VfsResult<Vec<FolderTtlRule>> {
        self.store.list_folder_ttl_rules(mount_id).await
    }

    pub async fn upsert_folder_ttl_rule(
        &self,
        mut rule: FolderTtlRule,
    ) -> VfsResult<FolderTtlRule> {
        rule.folder_path = normalize_virtual_path(&rule.folder_path)?;
        rule.updated_at = Utc::now();
        self.store.upsert_folder_ttl_rule(&rule).await?;
        self.folder_ttl_rules.write().await.insert(
            (rule.mount_id.clone(), rule.folder_path.clone()),
            rule.dir_cache_ttl_secs,
        );
        Ok(rule)
    }

    pub async fn delete_folder_ttl_rule(
        &self,
        mount_id: &str,
        folder_path: &str,
    ) -> VfsResult<bool> {
        let norm = normalize_virtual_path(folder_path)?;
        let deleted = self.store.delete_folder_ttl_rule(mount_id, &norm).await?;
        self.folder_ttl_rules
            .write()
            .await
            .remove(&(mount_id.to_string(), norm));
        Ok(deleted)
    }

    async fn resolve_effective_meta_ttl(
        &self,
        mount_id: &str,
        folder_path: &str,
        fallback_ttl: u64,
    ) -> u64 {
        let rules = self.folder_ttl_rules.read().await;
        for ancestor in ancestor_paths(folder_path) {
            if let Some(&ttl) = rules.get(&(mount_id.to_string(), ancestor)) {
                return ttl;
            }
        }
        fallback_ttl
    }

    /// 手动过期指定挂载点或单个目录前缀的元数据缓存
    pub async fn expire_meta_cache(
        &self,
        mount_id: &str,
        folder_path: Option<&str>,
    ) -> VfsResult<()> {
        match folder_path {
            Some(path) if normalize_virtual_path(path)? != "/" => {
                self.meta_cache
                    .invalidate_folder_prefix(mount_id, None, path, None, None)
                    .await
            }
            _ => self.meta_cache.invalidate_mount(mount_id).await,
        }
    }

    pub async fn vacuum_meta_db(&self) -> VfsResult<()> {
        self.meta_cache.vacuum().await
    }

    /// 显式范围预读（供播放器或客户端按区间与 TTL 预热缓存，返回可撤销 `hint_id`）
    pub async fn submit_prefetch_hint(
        &self,
        mount_id: &str,
        virtual_path: &str,
        ranges: Vec<ByteRange>,
        ttl_secs: u64,
    ) -> VfsResult<PrefetchHintReply> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (cfg, provider) = self.active_mount(mount_id).await?;
        let node = self.stat(mount_id, &normalized).await?;
        if node.kind != NodeKind::File {
            return Err(VfsError::InvalidPath(format!(
                "目录不支持预读: {normalized}"
            )));
        }
        let allow_disk_cache = self
            .should_disk_cache_file(mount_id, &normalized, &node, &cfg.cache_policy)
            .await;
        Ok(self
            .chunk_cache
            .submit_prefetch_hint(
                mount_id.to_string(),
                normalized,
                provider,
                node,
                cfg.cache_policy,
                allow_disk_cache,
                ranges,
                ttl_secs,
            )
            .await)
    }

    pub fn cancel_prefetch_hint(&self, hint_id: &str) -> bool {
        self.chunk_cache.cancel_prefetch_hint(hint_id)
    }

    pub fn list_active_prefetch_hints(&self) -> Vec<ActivePrefetchHint> {
        self.chunk_cache.list_active_prefetch_hints()
    }

    /// 多线程断点续传并行下载云端文件到本地
    pub async fn enqueue_parallel_download(
        &self,
        mount_id: &str,
        virtual_path: &str,
        local_dest_path: PathBuf,
    ) -> VfsResult<TransferTask> {
        let normalized = normalize_virtual_path(virtual_path)?;
        let (cfg, provider) = self.active_mount(mount_id).await?;
        let node = self.stat(mount_id, &normalized).await?;
        if node.kind != NodeKind::File {
            return Err(VfsError::InvalidPath(format!(
                "暂不支持直接并行下载目录: {normalized}"
            )));
        }
        self.upload_queue
            .enqueue_parallel_download(
                mount_id.to_string(),
                normalized,
                provider,
                node,
                local_dest_path,
                cfg.cache_policy.max_download_threads,
                None,
            )
            .await
    }

    pub fn pause_transfer(&self, task_id: &str) -> bool {
        self.upload_queue.pause_task(task_id)
    }

    pub fn resume_transfer(&self, task_id: &str) -> bool {
        self.upload_queue.resume_task(task_id)
    }

    pub fn cancel_transfer(&self, task_id: &str) -> bool {
        self.upload_queue.cancel_task(task_id)
    }

    /// 跨云文件复制（`CopySpool`：单次下载至本地临时文件，再走目标云盘两阶段秒传/分片上传，省 50% 流量）
    pub async fn copy_between_mounts(
        &self,
        src_mount_id: &str,
        src_virtual_path: &str,
        dst_mount_id: &str,
        dst_parent_virtual_path: &str,
        dst_file_name: Option<String>,
    ) -> VfsResult<VfsNode> {
        let src_norm = normalize_virtual_path(src_virtual_path)?;
        let (_, src_provider) = self.active_mount(src_mount_id).await?;
        let src_node = self.stat(src_mount_id, &src_norm).await?;
        if src_node.kind != NodeKind::File {
            return Err(VfsError::InvalidPath("跨云复制暂仅支持单个文件".to_string()));
        }

        let (_, dst_provider) = self.active_mount(dst_mount_id).await?;
        let dst_parent_norm = normalize_virtual_path(dst_parent_virtual_path)?;
        let dst_parent = self.stat(dst_mount_id, &dst_parent_norm).await?;
        let final_name = dst_file_name.unwrap_or_else(|| src_node.name.clone());
        let dst_virtual = if dst_parent_norm == "/" {
            format!("/{final_name}")
        } else {
            format!("{dst_parent_norm}/{final_name}")
        };

        let uploaded = self
            .upload_queue
            .run_cross_cloud_copy_with_spool(
                src_provider,
                src_node,
                dst_mount_id.to_string(),
                dst_provider,
                dst_parent.id.clone(),
                final_name,
                dst_virtual.clone(),
            )
            .await?;

        self.meta_cache
            .upsert_child_node(dst_mount_id, &dst_parent.id, &dst_virtual, &uploaded)
            .await?;
        Ok(uploaded)
    }

    // ==================== 状态、凭据与缓存运维 ====================

    pub async fn list_transfers(&self) -> VfsResult<Vec<TransferTask>> {
        self.upload_queue.list_tasks().await
    }

    pub async fn list_credentials(&self) -> VfsResult<Vec<CredentialSummary>> {
        self.store.list_credentials().await
    }

    pub async fn list_os_mount_records(&self) -> VfsResult<Vec<OsMountRecord>> {
        self.store.list_os_mounts().await
    }

    pub async fn save_os_mount_record(&self, rec: &OsMountRecord) -> VfsResult<()> {
        self.store.upsert_os_mount(rec).await
    }

    pub async fn delete_os_mount_record(&self, id: &str) -> VfsResult<bool> {
        self.store.delete_os_mount(id).await
    }

    pub async fn purge_cache(&self) -> VfsResult<u64> {
        Ok(self.purge_cache_with_scope(CachePurgeScope::All).await?.reclaimed_bytes)
    }

    /// 按范围分池清理缓存（支持仅清正片滑动池保留媒体热区、仅重置热区或清空全部）
    pub async fn purge_cache_with_scope(
        &self,
        scope: CachePurgeScope,
    ) -> VfsResult<CachePurgeReport> {
        if matches!(scope, CachePurgeScope::HotOnly | CachePurgeScope::All) {
            self.warmer.cancel_all(self);
        }
        let report = self.chunk_cache.purge_with_scope(scope).await?;
        let _ = self.events.send(VfsEvent::CachePurged {
            reclaimed_bytes: report.reclaimed_bytes,
            scope: report.scope,
        });
        Ok(report)
    }

    // ==================== Infuse 影视库后台预热引擎接口 ====================

    pub async fn list_warmup_profiles(&self) -> VfsResult<Vec<WarmupProfile>> {
        self.store.list_warmup_profiles().await
    }

    pub async fn upsert_warmup_profile(
        &self,
        req: UpsertWarmupProfileRequest,
    ) -> VfsResult<WarmupProfile> {
        let folder_path = normalize_virtual_path(&req.folder_path)?;
        let dir_node = self.stat(&req.mount_id, &folder_path).await?;
        if dir_node.kind != NodeKind::Directory {
            return Err(VfsError::InvalidPath(format!(
                "预热目标必须是目录: {folder_path}"
            )));
        }

        let existing = self
            .store
            .find_warmup_profile_by_path(&req.mount_id, &folder_path)
            .await?;
        let profile = build_warmup_profile_record(
            existing.as_ref().map(|p| p.id.clone()),
            existing.as_ref().map(|p| p.created_at),
            req.mount_id.clone(),
            folder_path.clone(),
            req.mode,
            req.schedule,
            req.pin_meta_ttl_zero,
            req.enabled,
        );
        self.store.upsert_warmup_profile(&profile).await?;

        if req.pin_meta_ttl_zero {
            let _ = self
                .upsert_folder_ttl_rule(FolderTtlRule {
                    mount_id: req.mount_id,
                    folder_path,
                    dir_cache_ttl_secs: 0,
                    updated_at: Utc::now(),
                })
                .await;
        }

        Ok(self
            .store
            .get_warmup_profile(&profile.id)
            .await?
            .unwrap_or(profile))
    }

    pub async fn delete_warmup_profile(&self, id: &str) -> VfsResult<bool> {
        self.store.delete_warmup_profile(id).await
    }

    pub async fn start_warmup(
        self: &Arc<Self>,
        req: StartWarmupRequest,
    ) -> VfsResult<WarmupJobSnapshot> {
        self.warmer.start_job(Arc::clone(self), req).await
    }

    pub fn list_warmup_jobs(&self) -> Vec<WarmupJobSnapshot> {
        self.warmer.list_jobs()
    }

    pub fn pause_warmup_job(&self, job_id: &str) -> bool {
        self.warmer.pause_job(self, job_id)
    }

    pub fn resume_warmup_job(&self, job_id: &str) -> bool {
        self.warmer.resume_job(self, job_id)
    }

    pub fn cancel_warmup_job(&self, job_id: &str) -> bool {
        self.warmer.cancel_job(self, job_id)
    }

    pub fn set_warmup_quiet_grace_for_test(&self, grace: Duration) {
        self.warmer.set_quiet_grace_for_test(grace);
    }

    pub(crate) async fn active_mount_pair(
        &self,
        mount_id: &str,
    ) -> VfsResult<(MountConfig, Arc<dyn StorageProvider>)> {
        self.active_mount(mount_id).await
    }

    pub(crate) fn chunk_cache(&self) -> &Arc<ChunkCache> {
        &self.chunk_cache
    }

    pub(crate) fn store(&self) -> &MetadataStore {
        &self.store
    }

    pub(crate) fn event_sender(&self) -> &broadcast::Sender<VfsEvent> {
        &self.events
    }

    /// 获取全链路实时上下行速率与累计字节快照（无锁零开销，覆盖流式播放、挂载、预热与全部传输任务）
    pub fn bandwidth_snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.upload_throttle.current_speed_bps(),
            self.download_throttle.current_speed_bps(),
            self.upload_throttle.total_bytes(),
            self.download_throttle.total_bytes(),
        )
    }

    pub async fn status(&self) -> VfsResult<RuntimeStatus> {
        let total_mounts = self.store.list_mounts().await?.len();
        let active_mounts = self.mounts.read().await.len();
        let meta_entries = self.meta_cache.entry_count().await;
        let mut cache = self.chunk_cache.stats(meta_entries);
        cache.default_cache_dir = self.default_cache_dir().to_string_lossy().to_string();
        let endpoints = self.endpoints.read().await.clone();
        let (upload_speed_bps, download_speed_bps, upload_total_bytes, download_total_bytes) =
            self.bandwidth_snapshot();

        Ok(RuntimeStatus {
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            active_mounts,
            total_mounts,
            http_endpoint: endpoints.http_endpoint,
            webdav_endpoint: endpoints.webdav_endpoint,
            grpc_endpoint: endpoints.grpc_endpoint,
            upload_speed_bps,
            download_speed_bps,
            upload_total_bytes,
            download_total_bytes,
            cache,
        })
    }
}

/// 启动时清扫跨云复制崩溃遗留的 `spool/copy_*.tmp` 临时文件
async fn cleanup_stale_spool_files(spool_dir: &std::path::Path) {
    let Ok(mut rd) = tokio::fs::read_dir(spool_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = rd.next_entry().await {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with("copy_") && name.ends_with(".tmp") {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

fn join_virtual(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", parent.trim_end_matches('/'))
    }
}

fn should_skip_intake_name(name: &str, ignored_exts: &HashSet<String>, is_dir: bool) -> bool {
    if name == ".DS_Store"
        || name.starts_with("._")
        || name == ".Spotlight-V100"
        || name == ".Trashes"
        || name == ".fseventsd"
        || name == ".TemporaryItems"
    {
        return true;
    }
    if !is_dir {
        if let Some((_, ext)) = name.rsplit_once('.') {
            if ignored_exts.contains(&ext.to_ascii_lowercase()) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TransferStatus;
    use async_trait::async_trait;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    /// 模拟夸克这类 ID 型网盘：支持含尾随空格的目录名，且可模拟上传后列表短暂最终一致性延迟
    struct EventualIdProvider {
        dirs: Mutex<HashMap<String, Vec<VfsNode>>>,
        lag_upload_in_list: bool,
    }

    impl EventualIdProvider {
        fn new(lag_upload_in_list: bool) -> Self {
            let mut dirs = HashMap::new();
            dirs.insert(
                "0".to_string(),
                vec![VfsNode {
                    id: "dir_space".to_string(),
                    parent_id: "0".to_string(),
                    name: "资料 ".to_string(),
                    kind: NodeKind::Directory,
                    size: 0,
                    modified_at: Some(Utc::now()),
                    hash: None,
                    extra: HashMap::new(),
                }],
            );
            dirs.insert(
                "dir_space".to_string(),
                vec![VfsNode {
                    id: "f_old".to_string(),
                    parent_id: "dir_space".to_string(),
                    name: "旧文件.txt".to_string(),
                    kind: NodeKind::File,
                    size: 5,
                    modified_at: Some(Utc::now()),
                    hash: None,
                    extra: HashMap::new(),
                }],
            );
            Self {
                dirs: Mutex::new(dirs),
                lag_upload_in_list,
            }
        }
    }

    #[async_trait]
    impl StorageProvider for EventualIdProvider {
        fn provider_type(&self) -> &'static str {
            "mock_id"
        }

        fn root_id(&self) -> &str {
            "0"
        }

        async fn health_check(&self) -> VfsResult<ProviderHealth> {
            Ok(ProviderHealth {
                ok: true,
                message: "ok".to_string(),
                total_bytes: None,
                used_bytes: None,
            })
        }

        async fn list_dir(&self, dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            let guard = self.dirs.lock().expect("lock");
            Ok(guard.get(dir_id).cloned().unwrap_or_default())
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            let guard = self.dirs.lock().expect("lock");
            for list in guard.values() {
                if let Some(found) = list.iter().find(|n| n.id == node_id) {
                    return Ok(found.clone());
                }
            }
            Err(VfsError::NotFound(node_id.to_string()))
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("unused".to_string()))
        }

        async fn read_range(&self, _node_id: &str, _start: u64, _end: u64) -> VfsResult<ByteStream> {
            Ok(Box::pin(futures_util::stream::empty()))
        }

        async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
            let node = VfsNode {
                id: format!("dir_{name}"),
                parent_id: parent_id.to_string(),
                name: name.to_string(),
                kind: NodeKind::Directory,
                size: 0,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            };
            let mut guard = self.dirs.lock().expect("lock");
            guard.entry(parent_id.to_string()).or_default().push(node.clone());
            guard.entry(node.id.clone()).or_default();
            Ok(node)
        }

        async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn delete(&self, node_id: &str) -> VfsResult<()> {
            let mut guard = self.dirs.lock().expect("lock");
            for list in guard.values_mut() {
                list.retain(|n| n.id != node_id);
            }
            Ok(())
        }

        async fn upload_file(
            &self,
            parent_id: &str,
            file_name: &str,
            local_path: &Path,
            progress_tx: mpsc::Sender<u64>,
        ) -> VfsResult<VfsNode> {
            let size = tokio::fs::metadata(local_path).await?.len();
            let _ = progress_tx.send(size).await;
            let node = VfsNode {
                id: format!("fid_{file_name}"),
                parent_id: parent_id.to_string(),
                name: file_name.to_string(),
                kind: NodeKind::File,
                size,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            };
            if !self.lag_upload_in_list {
                let mut guard = self.dirs.lock().expect("lock");
                guard
                    .entry(parent_id.to_string())
                    .or_default()
                    .push(node.clone());
            }
            Ok(node)
        }
    }

    struct EventualIdFactory {
        lag_upload_in_list: bool,
    }

    impl ProviderFactory for EventualIdFactory {
        fn provider_type(&self) -> &'static str {
            "mock_id"
        }

        fn create(&self, _config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
            Ok(Arc::new(EventualIdProvider::new(self.lag_upload_in_list)))
        }
    }

    #[tokio::test]
    async fn trailing_space_dir_and_upload_meta_reseed_survive_eventual_consistency() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = VfsEngine::open_in_memory(tmp.path().to_path_buf())
            .await
            .expect("open_in_memory");
        engine
            .register_factory(Arc::new(EventualIdFactory {
                lag_upload_in_list: true,
            }))
            .await;

        let mount = engine
            .create_mount(CreateMountRequest {
                name: "测试网盘".to_string(),
                mount_path: " /mock ".to_string(),
                provider_type: "mock_id".to_string(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy::default(),
                meta_ttl_secs: 120,
            })
            .await
            .expect("create_mount");
        assert_eq!(mount.mount_path, "/mock");

        // 1. 含尾随空格的目录可正常 stat 与 list_dir
        let dir_node = engine.stat(&mount.id, "/资料 ").await.expect("stat space dir");
        assert_eq!(dir_node.id, "dir_space");
        let before = engine
            .list_dir(&mount.id, "/资料 ", &ListOptions::default())
            .await
            .expect("list space dir");
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].name, "旧文件.txt");

        // 2. 上传文件后即便上游列表尚未刷新（最终一致性延迟），stat 与 list_dir 均立即可见且不丢失兄弟节点
        let local_file = tmp.path().join("upload.md");
        tokio::fs::write(&local_file, b"hello quark world")
            .await
            .expect("write local");
        let uploaded = engine
            .upload_file_tracked(&mount.id, "/资料 ", "新文档.md".to_string(), local_file)
            .await
            .expect("upload_file_tracked");
        assert_eq!(uploaded.id, "fid_新文档.md");

        let statted = engine
            .stat(&mount.id, "/资料 /新文档.md")
            .await
            .expect("immediate stat after upload");
        assert_eq!(statted.id, "fid_新文档.md");
        assert_eq!(statted.size, 17);

        let after = engine
            .list_dir(&mount.id, "/资料 ", &ListOptions::default())
            .await
            .expect("immediate list_dir after upload");
        assert_eq!(after.len(), 2);
        assert!(after.iter().any(|n| n.name == "旧文件.txt"));
        assert!(after.iter().any(|n| n.name == "新文档.md"));

        // 3. 删除后失效缓存，不再从 recent_children 复活
        engine
            .delete(&mount.id, "/资料 /新文档.md")
            .await
            .expect("delete uploaded");
        assert!(matches!(
            engine.stat(&mount.id, "/资料 /新文档.md").await,
            Err(VfsError::NotFound(_))
        ));
        let after_del = engine
            .list_dir(&mount.id, "/资料 ", &ListOptions::default())
            .await
            .expect("list_dir after delete");
        assert_eq!(after_del.len(), 1);
        assert_eq!(after_del[0].name, "旧文件.txt");
    }

    #[tokio::test]
    async fn folder_cache_inheritance_localized_delete_and_cross_cloud_copy_spool() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TrackingIdProvider {
            dirs: Mutex<HashMap<String, Vec<VfsNode>>>,
            blobs: Mutex<HashMap<String, Vec<u8>>>,
            list_calls: Arc<AtomicUsize>,
            read_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl StorageProvider for TrackingIdProvider {
            fn provider_type(&self) -> &'static str {
                "track_id"
            }

            fn root_id(&self) -> &str {
                "0"
            }

            async fn list_dir(&self, dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(self
                    .dirs
                    .lock()
                    .expect("lock")
                    .get(dir_id)
                    .cloned()
                    .unwrap_or_default())
            }

            async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
                let guard = self.dirs.lock().expect("lock");
                for list in guard.values() {
                    if let Some(found) = list.iter().find(|n| n.id == node_id) {
                        return Ok(found.clone());
                    }
                }
                Err(VfsError::NotFound(node_id.to_string()))
            }

            async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
                Err(VfsError::Unsupported("unused".into()))
            }

            async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
                self.read_calls.fetch_add(1, Ordering::SeqCst);
                let data = self
                    .blobs
                    .lock()
                    .expect("lock")
                    .get(node_id)
                    .cloned()
                    .ok_or_else(|| VfsError::NotFound(node_id.to_string()))?;
                let slice = bytes::Bytes::copy_from_slice(&data[start as usize..end as usize]);
                Ok(Box::pin(futures_util::stream::once(async move { Ok(slice) })))
            }

            async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
                Ok(())
            }

            async fn delete(&self, node_id: &str) -> VfsResult<()> {
                let mut guard = self.dirs.lock().expect("lock");
                for list in guard.values_mut() {
                    list.retain(|n| n.id != node_id);
                }
                Ok(())
            }

            async fn upload_file(
                &self,
                parent_id: &str,
                file_name: &str,
                local_path: &Path,
                progress_tx: mpsc::Sender<u64>,
            ) -> VfsResult<VfsNode> {
                let raw = tokio::fs::read(local_path).await?;
                let size = raw.len() as u64;
                let _ = progress_tx.send(size).await;
                let fid = format!("up_{file_name}");
                let node = VfsNode {
                    id: fid.clone(),
                    parent_id: parent_id.to_string(),
                    name: file_name.to_string(),
                    kind: NodeKind::File,
                    size,
                    modified_at: Some(Utc::now()),
                    hash: None,
                    extra: HashMap::new(),
                };
                self.blobs.lock().expect("lock").insert(fid, raw);
                self.dirs
                    .lock()
                    .expect("lock")
                    .entry(parent_id.to_string())
                    .or_default()
                    .push(node.clone());
                Ok(node)
            }
        }

        struct TrackingFactory {
            list_calls: Arc<AtomicUsize>,
            read_calls: Arc<AtomicUsize>,
        }

        impl ProviderFactory for TrackingFactory {
            fn provider_type(&self) -> &'static str {
                "track_id"
            }

            fn create(&self, _config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
                let mut dirs = HashMap::new();
                dirs.insert(
                    "0".to_string(),
                    vec![
                        VfsNode {
                            id: "d_a".into(),
                            parent_id: "0".into(),
                            name: "dirA".into(),
                            kind: NodeKind::Directory,
                            size: 0,
                            modified_at: Some(Utc::now()),
                            hash: None,
                            extra: HashMap::new(),
                        },
                        VfsNode {
                            id: "d_b".into(),
                            parent_id: "0".into(),
                            name: "dirB".into(),
                            kind: NodeKind::Directory,
                            size: 0,
                            modified_at: Some(Utc::now()),
                            hash: None,
                            extra: HashMap::new(),
                        },
                    ],
                );
                dirs.insert(
                    "d_a".into(),
                    vec![VfsNode {
                        id: "f_a1".into(),
                        parent_id: "d_a".into(),
                        name: "demo.mp4".into(),
                        kind: NodeKind::File,
                        size: 16,
                        modified_at: Some(Utc::now()),
                        hash: None,
                        extra: HashMap::new(),
                    }],
                );
                dirs.insert(
                    "d_b".into(),
                    vec![VfsNode {
                        id: "f_b1".into(),
                        parent_id: "d_b".into(),
                        name: "keep.txt".into(),
                        kind: NodeKind::File,
                        size: 4,
                        modified_at: Some(Utc::now()),
                        hash: None,
                        extra: HashMap::new(),
                    }],
                );
                let mut blobs = HashMap::new();
                blobs.insert("f_a1".into(), b"0123456789abcdef".to_vec());
                blobs.insert("f_b1".into(), b"keep".to_vec());
                Ok(Arc::new(TrackingIdProvider {
                    dirs: Mutex::new(dirs),
                    blobs: Mutex::new(blobs),
                    list_calls: Arc::clone(&self.list_calls),
                    read_calls: Arc::clone(&self.read_calls),
                }))
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = VfsEngine::open_in_memory(tmp.path().to_path_buf())
            .await
            .expect("open");
        let list_calls = Arc::new(AtomicUsize::new(0));
        let read_calls = Arc::new(AtomicUsize::new(0));
        engine
            .register_factory(Arc::new(TrackingFactory {
                list_calls: Arc::clone(&list_calls),
                read_calls: Arc::clone(&read_calls),
            }))
            .await;

        let mount_a = engine
            .create_mount(CreateMountRequest {
                name: "源盘A".into(),
                mount_path: "/cloud-a".into(),
                provider_type: "track_id".into(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy::default(),
                meta_ttl_secs: 60,
            })
            .await
            .expect("mount_a");
        let mount_b = engine
            .create_mount(CreateMountRequest {
                name: "目标盘B".into(),
                mount_path: "/cloud-b".into(),
                provider_type: "track_id".into(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy::default(),
                meta_ttl_secs: 60,
            })
            .await
            .expect("mount_b");

        // 1. 验证目录磁盘缓存规则最长前缀继承
        engine
            .upsert_folder_cache_rule(FolderCacheRule {
                mount_id: mount_a.id.clone(),
                folder_path: "/影视".into(),
                enabled: true,
                min_file_size_bytes: 0,
                max_file_size_bytes: 0,
                extension_filter_mode: crate::model::ExtensionFilterMode::Include,
                extensions: vec!["mp4".into(), "mkv".into()],
                updated_at: Utc::now(),
            })
            .await
            .expect("rule 1");
        engine
            .upsert_folder_cache_rule(FolderCacheRule {
                mount_id: mount_a.id.clone(),
                folder_path: "/影视/临时".into(),
                enabled: false,
                min_file_size_bytes: 0,
                max_file_size_bytes: 0,
                extension_filter_mode: crate::model::ExtensionFilterMode::Disabled,
                extensions: Vec::new(),
                updated_at: Utc::now(),
            })
            .await
            .expect("rule 2");

        let eff_child = engine
            .resolve_effective_cache_rule(&mount_a.id, "/影视/动作")
            .await
            .expect("inherit");
        assert_eq!(eff_child.inherited_from.as_deref(), Some("/影视"));
        assert!(eff_child.rule.should_cache_file("hero.mp4", 100));
        assert!(!eff_child.rule.should_cache_file("readme.txt", 100));

        let eff_override = engine
            .resolve_effective_cache_rule(&mount_a.id, "/影视/临时/草稿")
            .await
            .expect("override");
        assert_eq!(eff_override.inherited_from.as_deref(), Some("/影视/临时"));
        assert!(!eff_override.rule.should_cache_file("hero.mp4", 100));

        // 2. 验证按目录 TTL=0 永不过期 + 删单文件不清空兄弟目录缓存
        engine
            .upsert_folder_ttl_rule(FolderTtlRule {
                mount_id: mount_a.id.clone(),
                folder_path: "/dirB".into(),
                dir_cache_ttl_secs: 0,
                updated_at: Utc::now(),
            })
            .await
            .expect("ttl 0");

        let _ = engine
            .list_dir(&mount_a.id, "/dirA", &ListOptions::default())
            .await
            .expect("list A");
        let _ = engine
            .list_dir(&mount_a.id, "/dirB", &ListOptions::default())
            .await
            .expect("list B");
        let calls_before_delete = list_calls.load(Ordering::SeqCst);

        // 跨云 CopySpool：从 mount_a 复制 /dirA/demo.mp4 到 mount_b:/dirB
        let copied = engine
            .copy_between_mounts(&mount_a.id, "/dirA/demo.mp4", &mount_b.id, "/dirB", None)
            .await
            .expect("cross cloud copy");
        assert_eq!(copied.name, "demo.mp4");
        assert_eq!(copied.size, 16);
        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            1,
            "CopySpool 应仅从源云盘下载 1 次"
        );

        // 删除 mount_a 的 /dirA/demo.mp4 后，复查 mount_a 的 /dirB 应依然命中缓存，不再回源 list_dir
        engine
            .delete(&mount_a.id, "/dirA/demo.mp4")
            .await
            .expect("delete A file");
        let before_b_recheck = list_calls.load(Ordering::SeqCst);
        let dir_b_nodes = engine
            .list_dir(&mount_a.id, "/dirB", &ListOptions::default())
            .await
            .expect("cached dirB");
        assert_eq!(dir_b_nodes.len(), 1);
        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            before_b_recheck,
            "删除 dirA 中单个文件不得清空兄弟目录 dirB 的元数据缓存"
        );
        assert!(calls_before_delete >= 3);
    }

    #[tokio::test]
    async fn enqueue_upload_paths_recursively_uploads_dirs_skips_junk_and_emits_live_events() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = VfsEngine::open_in_memory(tmp.path().join("cache"))
            .await
            .expect("engine");
        engine
            .register_factory(Arc::new(EventualIdFactory {
                lag_upload_in_list: false,
            }))
            .await;

        let mount = engine
            .create_mount(CreateMountRequest {
                name: "MockQuark".into(),
                mount_path: "/quark".into(),
                provider_type: "mock_id".into(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy::default(),
                meta_ttl_secs: 60,
            })
            .await
            .expect("mount");

        // 构造嵌套测试目录：包含普通文件、空目录、.DS_Store、._junk 与 .tmp 临时后缀
        let src_root = tmp.path().join("album");
        let nested = src_root.join("sub");
        let empty_dir = src_root.join("empty_sub");
        tokio::fs::create_dir_all(&nested).await.expect("mkdir sub");
        tokio::fs::create_dir_all(&empty_dir)
            .await
            .expect("mkdir empty");
        tokio::fs::write(src_root.join("a.txt"), b"hello-a")
            .await
            .expect("a");
        tokio::fs::write(nested.join("b.txt"), b"hello-b-long")
            .await
            .expect("b");
        tokio::fs::write(src_root.join(".DS_Store"), b"junk")
            .await
            .expect("ds");
        tokio::fs::write(src_root.join("._a.txt"), b"junk2")
            .await
            .expect("ad");
        tokio::fs::write(src_root.join("partial.tmp"), b"temp")
            .await
            .expect("tmp");

        let mut rx = engine.subscribe_events();
        let summary = engine
            .enqueue_upload_paths(&mount.id, "/", vec![src_root])
            .await
            .expect("enqueue_upload_paths");

        assert_eq!(summary.accepted_files, 2, "仅应上传 a.txt 和 sub/b.txt");
        assert_eq!(summary.created_dirs, 3, "应递归创建 album / sub / empty_sub");
        assert_eq!(summary.skipped_items, 3, "应过滤 .DS_Store / ._a.txt / partial.tmp");
        assert_eq!(summary.task_ids.len(), 2);

        // 等待后台异步上传完成并验证实时广播事件
        tokio::time::sleep(Duration::from_millis(200)).await;
        let tasks = engine.list_transfers().await.expect("transfers");
        assert_eq!(tasks.len(), 2);
        assert!(tasks
            .iter()
            .all(|t| t.status == crate::model::TransferStatus::Completed));

        let mut saw_completed_event = 0;
        while let Ok(ev) = rx.try_recv() {
            if let VfsEvent::TransferUpdated { task } = ev {
                if task.status == crate::model::TransferStatus::Completed {
                    saw_completed_event += 1;
                }
            }
        }
        assert!(saw_completed_event >= 2);
    }

    struct WarmupMockProvider {
        list_calls: Arc<std::sync::atomic::AtomicUsize>,
        batch_sizes: Arc<std::sync::Mutex<Vec<usize>>>,
        read_calls: Arc<std::sync::atomic::AtomicUsize>,
        file_count: usize,
    }

    #[async_trait]
    impl StorageProvider for WarmupMockProvider {
        fn provider_type(&self) -> &'static str {
            "warmup_mock"
        }

        fn root_id(&self) -> &str {
            "0"
        }

        async fn list_dir(&self, dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            if dir_id == "0" {
                let mut out = vec![VfsNode {
                    id: "empty_dir_id".to_string(),
                    parent_id: "0".to_string(),
                    name: "EmptyFolder".to_string(),
                    kind: NodeKind::Directory,
                    size: 0,
                    modified_at: Some(Utc::now()),
                    hash: None,
                    extra: HashMap::new(),
                }];
                for i in 0..self.file_count {
                    out.push(VfsNode {
                        id: format!("poster_{i}"),
                        parent_id: "0".to_string(),
                        name: format!("poster_{i:03}.jpg"),
                        kind: NodeKind::File,
                        size: 32 * 1024,
                        modified_at: chrono::DateTime::from_timestamp(1_735_000_000, 0),
                        hash: None,
                        extra: HashMap::new(),
                    });
                }
                Ok(out)
            } else {
                Ok(Vec::new())
            }
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            Ok(VfsNode {
                id: node_id.to_string(),
                parent_id: "0".to_string(),
                name: node_id.to_string(),
                kind: NodeKind::Directory,
                size: 0,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            })
        }

        async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
            Ok(DownloadTarget {
                url: format!("http://mock/{node_id}"),
                headers: HashMap::new(),
                allow_302: false,
                expires_at: Utc::now() + chrono::Duration::minutes(10),
            })
        }

        async fn resolve_downloads_batch(
            &self,
            node_ids: &[String],
        ) -> VfsResult<HashMap<String, DownloadTarget>> {
            self.batch_sizes
                .lock()
                .expect("lock")
                .push(node_ids.len());
            let mut map = HashMap::new();
            for id in node_ids {
                map.insert(id.clone(), self.resolve_download(id).await?);
            }
            Ok(map)
        }

        async fn read_range(&self, _node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            let len = end.saturating_sub(start) as usize;
            let data = bytes::Bytes::from(vec![0x5A_u8; len]);
            Ok(Box::pin(futures_util::stream::once(async move { Ok(data) })))
        }

        async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn delete(&self, _node_id: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn upload_file(
            &self,
            _parent_id: &str,
            _file_name: &str,
            _local_path: &Path,
            _progress_tx: mpsc::Sender<u64>,
        ) -> VfsResult<VfsNode> {
            Err(VfsError::Unsupported("mock".to_string()))
        }
    }

    struct WarmupMockFactory {
        list_calls: Arc<AtomicUsize>,
        batch_sizes: Arc<std::sync::Mutex<Vec<usize>>>,
        read_calls: Arc<AtomicUsize>,
        file_count: usize,
    }

    impl ProviderFactory for WarmupMockFactory {
        fn provider_type(&self) -> &'static str {
            "warmup_mock"
        }

        fn create(&self, _config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
            Ok(Arc::new(WarmupMockProvider {
                list_calls: Arc::clone(&self.list_calls),
                batch_sizes: Arc::clone(&self.batch_sizes),
                read_calls: Arc::clone(&self.read_calls),
                file_count: self.file_count,
            }))
        }
    }

    #[tokio::test]
    async fn singleflight_empty_dir_cache_and_library_warmer_batch_yield_closed_loop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = VfsEngine::open_in_memory(tmp.path().to_path_buf())
            .await
            .expect("engine");
        let mut perf = engine.get_performance_settings().await;
        perf.min_free_disk_bytes = 0;
        engine
            .update_performance_settings(perf)
            .await
            .expect("update perf");
        engine.set_warmup_quiet_grace_for_test(Duration::from_millis(60));

        let list_calls = Arc::new(AtomicUsize::new(0));
        let batch_sizes = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let read_calls = Arc::new(AtomicUsize::new(0));
        engine
            .register_factory(Arc::new(WarmupMockFactory {
                list_calls: Arc::clone(&list_calls),
                batch_sizes: Arc::clone(&batch_sizes),
                read_calls: Arc::clone(&read_calls),
                file_count: 65,
            }))
            .await;

        let mount = engine
            .create_mount(CreateMountRequest {
                name: "影视测试盘".into(),
                mount_path: "/cinema".into(),
                provider_type: "warmup_mock".into(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy::default(),
                meta_ttl_secs: 600,
            })
            .await
            .expect("mount");

        // 1. 验证目录列举 Singleflight：10 并发 list_dir 仅触发 1 次上游调用
        let mut futs = Vec::new();
        for _ in 0..10 {
            let eng = Arc::clone(&engine);
            let mid = mount.id.clone();
            futs.push(tokio::spawn(async move {
                eng.list_dir(&mid, "/", &ListOptions::default()).await
            }));
        }
        for f in futs {
            let nodes = f.await.expect("join").expect("list");
            assert_eq!(nodes.len(), 66);
        }
        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            1,
            "10 个并发 list_dir 应经 Singleflight 合并为 1 次上游调用"
        );

        // 2. 验证空目录缓存：首次列举空目录调 1 次上游，二次列举 0 穿透
        let empty1 = engine
            .list_dir(&mount.id, "/EmptyFolder", &ListOptions::default())
            .await
            .expect("empty1");
        assert!(empty1.is_empty());
        assert_eq!(list_calls.load(Ordering::SeqCst), 2);
        let empty2 = engine
            .list_dir(&mount.id, "/EmptyFolder", &ListOptions::default())
            .await
            .expect("empty2");
        assert!(empty2.is_empty());
        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            2,
            "空目录二次访问应命中 folder_sync_state，0 次上游穿透"
        );

        // 3. 验证前台观影绝对优先让路 + 65 个文件按 30/30/5 批量解链预热至 L2-Hot
        let lease_id = engine.acquire_foreground_lease(Duration::from_secs(10));
        let mut rx = engine.subscribe_events();
        let job1 = engine
            .start_warmup(StartWarmupRequest {
                profile_id: None,
                mount_id: Some(mount.id.clone()),
                folder_path: Some("/".to_string()),
                mode: Some(crate::model::WarmupMode::MediaHot),
                pin_meta_ttl_zero: Some(true),
            })
            .await
            .expect("start warmup 1");

        // 等待观察到 YieldedForPlayback 事件，且此时 0 次批量解链/读流发生
        let mut saw_yielded = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Ok(VfsEvent::WarmupUpdated { job })) =
                tokio::time::timeout(Duration::from_millis(80), rx.recv()).await
            {
                if job.id == job1.id && job.status == crate::model::WarmupJobStatus::YieldedForPlayback {
                    saw_yielded = true;
                    break;
                }
            }
        }
        assert!(saw_yielded, "前台有活跃观影租约时预热任务应立即进入 YieldedForPlayback");
        assert_eq!(read_calls.load(Ordering::SeqCst), 0);

        // 释放前台租约，等待预热自动恢复并完成全部 65 个媒体小文件
        engine.release_foreground_lease(lease_id);
        let mut completed_job = None;
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline2 {
            if let Some(j) = engine
                .list_warmup_jobs()
                .into_iter()
                .find(|j| j.id == job1.id && j.status == crate::model::WarmupJobStatus::Completed)
            {
                completed_job = Some(j);
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let j1 = completed_job.expect("warmup 1 should complete after foreground yields");
        assert_eq!(j1.warmed_small_files, 65);
        assert_eq!(*batch_sizes.lock().expect("lock"), vec![30, 30, 5]);
        assert_eq!(read_calls.load(Ordering::SeqCst), 65);

        // 4. 二次启动同一目录预热：全部 65 个文件均被断点跳过，0 次额外批量解链与读流
        let job2 = engine
            .start_warmup(StartWarmupRequest {
                profile_id: None,
                mount_id: Some(mount.id.clone()),
                folder_path: Some("/".to_string()),
                mode: Some(crate::model::WarmupMode::MediaHot),
                pin_meta_ttl_zero: Some(false),
            })
            .await
            .expect("start warmup 2");
        let mut completed2 = None;
        let deadline3 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline3 {
            if let Some(j) = engine
                .list_warmup_jobs()
                .into_iter()
                .find(|j| j.id == job2.id && j.status == crate::model::WarmupJobStatus::Completed)
            {
                completed2 = Some(j);
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let j2 = completed2.expect("warmup 2 should complete");
        assert_eq!(j2.skipped_cached, 65, "二次预热应全量断点跳过已缓存文件");
        assert_eq!(j2.warmed_small_files, 0);
        assert_eq!(read_calls.load(Ordering::SeqCst), 65);
    }

    #[tokio::test]
    async fn custom_disk_cache_dir_hot_switch_clears_managed_subdirs_preserves_user_files_and_guards_paths(
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().join("app_data");
        let dir_a = tmp.path().join("custom_cache_a");
        let dir_b = tmp.path().join("custom_cache_b");
        let mount_dir = tmp.path().join("os_mount_quark");
        std::fs::create_dir_all(&dir_a).expect("dir_a");
        std::fs::create_dir_all(&mount_dir).expect("mount_dir");

        // 1. 路径安全守卫：拦截系统关键目录、相对路径与挂载目录重叠
        assert!(validate_and_prepare_cache_dir("/", &[]).is_err());
        assert!(validate_and_prepare_cache_dir("/System", &[]).is_err());
        assert!(validate_and_prepare_cache_dir("./relative_cache", &[]).is_err());
        assert!(
            validate_and_prepare_cache_dir(&mount_dir.to_string_lossy(), &[mount_dir.clone()])
                .is_err()
        );
        assert!(validate_and_prepare_cache_dir(
            &mount_dir.join("sub").to_string_lossy(),
            &[mount_dir.clone()]
        )
        .is_err());

        // 2. 启动引擎并切换至自定义目录 A，写入缓存并放置同级用户无关文件
        let engine = VfsEngine::open(data_dir.clone(), GatewayEndpoints::default())
            .await
            .expect("open engine");
        let mut perf = engine.get_performance_settings().await;
        perf.disk_cache_dir = Some(dir_a.to_string_lossy().to_string());
        let updated = engine
            .update_performance_settings(perf)
            .await
            .expect("switch to dir_a");
        assert_eq!(
            updated.disk_cache_dir.as_deref(),
            Some(dir_a.to_string_lossy().as_ref())
        );

        let st_a = engine.status().await.expect("status a");
        assert_eq!(st_a.cache.active_cache_dir, dir_a.to_string_lossy());
        assert_eq!(
            st_a.cache.default_cache_dir,
            data_dir.join("cache").to_string_lossy()
        );

        // 在目录 A 写入模拟热区/正片文件以及一个用户自己的无关文件
        let user_keep_file = dir_a.join("user_important_notes.txt");
        std::fs::write(&user_keep_file, b"do not delete me").expect("write user file");
        std::fs::write(dir_a.join("hot").join("sample.chunk"), b"hotdata").expect("write hot");
        std::fs::write(dir_a.join("stream").join("sample.chunk"), b"streamdata")
            .expect("write stream");

        // 3. 热切换至自定义目录 B：必须清空目录 A 的 hot/ 与 stream/，同时完好保留用户同级文件
        let mut perf_b = engine.get_performance_settings().await;
        perf_b.disk_cache_dir = Some(dir_b.to_string_lossy().to_string());
        engine
            .update_performance_settings(perf_b)
            .await
            .expect("switch to dir_b");

        assert!(!dir_a.join("hot").exists(), "旧目录 hot/ 应已被清空");
        assert!(!dir_a.join("stream").exists(), "旧目录 stream/ 应已被清空");
        assert!(
            user_keep_file.exists(),
            "安全保护：绝不得误删用户同目录下的其他个人文件"
        );
        assert!(dir_b.join("hot").is_dir(), "新目录应自动初始化 hot/");
        assert!(dir_b.join("stream").is_dir(), "新目录应自动初始化 stream/");

        let st_b = engine.status().await.expect("status b");
        assert_eq!(st_b.cache.active_cache_dir, dir_b.to_string_lossy());

        // 4. 恢复默认目录（None）
        let mut perf_def = engine.get_performance_settings().await;
        perf_def.disk_cache_dir = None;
        let updated_def = engine
            .update_performance_settings(perf_def)
            .await
            .expect("reset default");
        assert!(updated_def.disk_cache_dir.is_none());
        let st_def = engine.status().await.expect("status def");
        assert_eq!(
            st_def.cache.active_cache_dir,
            data_dir.join("cache").to_string_lossy()
        );
    }

    #[tokio::test]
    async fn startup_cleans_stale_spool_files_and_prunes_terminal_transfer_tasks_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().join("app_data");
        let spool_dir = data_dir.join("spool");
        std::fs::create_dir_all(&spool_dir).expect("create spool");

        // 1. 准备崩溃残留的 copy_*.tmp 与无关文件
        let stale_spool = spool_dir.join("copy_crash_123.tmp");
        let keep_spool = spool_dir.join("keep_other.dat");
        std::fs::write(&stale_spool, b"partial cross cloud copy").expect("write stale spool");
        std::fs::write(&keep_spool, b"keep").expect("write keep spool");

        // 2. 预写入多条终态（过期/未过期）与非终态（running/paused/pending）传输记录
        let pre_store = MetadataStore::open(&data_dir.join("clouddrive.db"))
            .await
            .expect("open pre db");
        let now = Utc::now();
        let make_task = |id: &str, status: TransferStatus, days_ago: i64| TransferTask {
            id: id.to_string(),
            task_type: "upload".to_string(),
            mount_id: "m1".to_string(),
            src_path: format!("/local/{id}"),
            dst_path: format!("/cloud/{id}"),
            total_bytes: 1024,
            done_bytes: 1024,
            status,
            error: None,
            operator_type: crate::model::TransferOperatorType::ManualUpload,
            priority: 100,
            stage: crate::model::TransferStage::Completed,
            source_mode: crate::model::TransferSourceMode::LocalStream,
            speed_bps: 0,
            eta_secs: None,
            part_index: None,
            part_total: None,
            rapid_uploaded: false,
            created_at: now - chrono::Duration::days(days_ago),
            updated_at: now - chrono::Duration::days(days_ago),
        };

        for task in [
            make_task("old_completed", TransferStatus::Completed, 45),
            make_task("old_failed", TransferStatus::Failed, 40),
            make_task("recent_completed", TransferStatus::Completed, 5),
            make_task("old_running", TransferStatus::Running, 60),
            make_task("old_paused", TransferStatus::Paused, 60),
            make_task("old_pending", TransferStatus::Pending, 60),
        ] {
            pre_store.upsert_transfer_task(&task).await.expect("seed task");
        }
        drop(pre_store);

        // 3. 启动 VfsEngine 并触发维护：应清理 copy_*.tmp 与过期终态任务，绝不触碰活跃/暂停与无关文件
        let engine = VfsEngine::open(data_dir.clone(), GatewayEndpoints::default())
            .await
            .expect("open engine");
        // 等待后台启动初始化完成，并主动执行一次周期维护确保同步收敛
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = engine.run_periodic_maintenance().await.expect("maintenance");

        assert!(!stale_spool.exists(), "启动时应自动清扫 copy_*.tmp 崩溃残留");
        assert!(keep_spool.exists(), "不得误删非 copy_*.tmp 文件");

        let remaining: HashSet<String> = engine
            .list_transfers()
            .await
            .expect("list transfers")
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert!(!remaining.contains("old_completed"), "超期 completed 记录应被裁剪");
        assert!(!remaining.contains("old_failed"), "超期 failed 记录应被裁剪");
        assert!(remaining.contains("recent_completed"), "保留期内的 completed 记录应保留");
        assert!(remaining.contains("old_running"), "running 活跃任务绝不可被裁剪");
        assert!(remaining.contains("old_paused"), "paused 暂停任务绝不可被裁剪");
        assert!(remaining.contains("old_pending"), "pending 排队任务绝不可被裁剪");

        // 4. 验证按终态最大保留条数（max_keep_terminal）裁剪逻辑
        for idx in 1..=5_i64 {
            let mut t = make_task(&format!("cap_{idx}"), TransferStatus::Completed, 0);
            t.updated_at = now - chrono::Duration::seconds(60 - idx);
            engine.store.upsert_transfer_task(&t).await.expect("seed cap");
        }
        let pruned_by_cap = engine
            .store
            .prune_transfer_tasks(0, 3)
            .await
            .expect("prune by cap");
        assert!(pruned_by_cap >= 3, "超出 3 条终态上限的旧记录应被裁剪");

        let after_cap = engine.list_transfers().await.expect("list after cap");
        let terminal_count = after_cap
            .iter()
            .filter(|t| matches!(t.status, TransferStatus::Completed | TransferStatus::Failed))
            .count();
        let active_count = after_cap
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TransferStatus::Running | TransferStatus::Paused | TransferStatus::Pending
                )
            })
            .count();
        assert_eq!(terminal_count, 3, "终态记录应严格裁剪至上限 3 条");
        assert_eq!(active_count, 3, "非终态活跃/暂停任务应全部完好保留");
    }

    #[tokio::test]
    async fn remote_deletion_reconciliation_protects_renames_moves_and_self_heals_on_not_found() {
        #[derive(Default)]
        struct RemoteState {
            dirs: HashMap<String, Vec<VfsNode>>,
            blobs: HashMap<String, Vec<u8>>,
            read_calls: HashMap<String, usize>,
        }

        struct MutableRemoteProvider {
            state: Arc<Mutex<RemoteState>>,
        }

        #[async_trait]
        impl StorageProvider for MutableRemoteProvider {
            fn provider_type(&self) -> &'static str {
                "mutable_remote"
            }

            fn root_id(&self) -> &str {
                "0"
            }

            async fn list_dir(
                &self,
                dir_id: &str,
                _options: &ListOptions,
            ) -> VfsResult<Vec<VfsNode>> {
                let guard = self.state.lock().expect("lock");
                guard
                    .dirs
                    .get(dir_id)
                    .cloned()
                    .ok_or_else(|| VfsError::NotFound(format!("remote dir gone: {dir_id}")))
            }

            async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
                let guard = self.state.lock().expect("lock");
                for list in guard.dirs.values() {
                    if let Some(found) = list.iter().find(|n| n.id == node_id) {
                        return Ok(found.clone());
                    }
                }
                Err(VfsError::NotFound(node_id.to_string()))
            }

            async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
                let guard = self.state.lock().expect("lock");
                if !guard.blobs.contains_key(node_id) {
                    return Err(VfsError::NotFound(format!("remote file gone: {node_id}")));
                }
                Ok(DownloadTarget {
                    url: format!("http://mock/{node_id}"),
                    headers: HashMap::new(),
                    allow_302: false,
                    expires_at: Utc::now() + chrono::Duration::minutes(10),
                })
            }

            async fn read_range(
                &self,
                node_id: &str,
                start: u64,
                end: u64,
            ) -> VfsResult<ByteStream> {
                let mut guard = self.state.lock().expect("lock");
                *guard.read_calls.entry(node_id.to_string()).or_insert(0) += 1;
                let Some(blob) = guard.blobs.get(node_id) else {
                    return Err(VfsError::NotFound(format!("remote blob gone: {node_id}")));
                };
                let clamped_end = (end as usize).min(blob.len());
                let slice = bytes::Bytes::copy_from_slice(&blob[start as usize..clamped_end]);
                Ok(Box::pin(futures_util::stream::once(async move { Ok(slice) })))
            }

            async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
                Ok(())
            }

            async fn delete(&self, _node_id: &str) -> VfsResult<()> {
                Ok(())
            }

            async fn upload_file(
                &self,
                _parent_id: &str,
                _file_name: &str,
                _local_path: &Path,
                _progress_tx: mpsc::Sender<u64>,
            ) -> VfsResult<VfsNode> {
                Err(VfsError::Unsupported("unused".to_string()))
            }
        }

        struct MutableRemoteFactory {
            state: Arc<Mutex<RemoteState>>,
        }

        impl ProviderFactory for MutableRemoteFactory {
            fn provider_type(&self) -> &'static str {
                "mutable_remote"
            }

            fn create(&self, _config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
                Ok(Arc::new(MutableRemoteProvider {
                    state: Arc::clone(&self.state),
                }))
            }
        }

        let t1 = chrono::DateTime::from_timestamp(1_735_000_000, 0);
        let t2 = chrono::DateTime::from_timestamp(1_735_003_600, 0);
        let mk_file = |id: &str, parent: &str, name: &str, size: u64, mtime| VfsNode {
            id: id.to_string(),
            parent_id: parent.to_string(),
            name: name.to_string(),
            kind: NodeKind::File,
            size,
            modified_at: mtime,
            hash: None,
            extra: HashMap::new(),
        };
        let mk_dir = |id: &str, parent: &str, name: &str| VfsNode {
            id: id.to_string(),
            parent_id: parent.to_string(),
            name: name.to_string(),
            kind: NodeKind::Directory,
            size: 0,
            modified_at: t1,
            hash: None,
            extra: HashMap::new(),
        };

        let remote = Arc::new(Mutex::new(RemoteState::default()));
        {
            let mut st = remote.lock().expect("lock");
            st.dirs.insert(
                "0".to_string(),
                vec![
                    mk_file("f_ren", "0", "keep_rename.jpg", 128 * 1024, t1),
                    mk_file("f_del", "0", "del_poster.jpg", 128 * 1024, t1),
                    mk_file("f_mod", "0", "overwrite.jpg", 128 * 1024, t1),
                    mk_dir("d_msrc", "0", "move_src"),
                    mk_dir("d_mdst", "0", "move_dst"),
                    mk_dir("d_series", "0", "del_series"),
                    mk_dir("d_ttl0", "0", "ttl0_cinema"),
                ],
            );
            st.dirs.insert(
                "d_msrc".to_string(),
                vec![mk_file("f_mov", "d_msrc", "moved.jpg", 128 * 1024, t1)],
            );
            st.dirs.insert("d_mdst".to_string(), vec![]);
            st.dirs.insert(
                "d_series".to_string(),
                vec![mk_dir("d_s1", "d_series", "season1")],
            );
            st.dirs.insert(
                "d_s1".to_string(),
                vec![
                    mk_file("f_sub_hot", "d_s1", "ep1_poster.jpg", 128 * 1024, t1),
                    mk_file("f_sub_stream", "d_s1", "ep1_data.bin", 2 * 1024 * 1024, t1),
                ],
            );
            st.dirs.insert(
                "d_ttl0".to_string(),
                vec![mk_file("f_ghost", "d_ttl0", "ghost_movie.bin", 2 * 1024 * 1024, t1)],
            );

            st.blobs.insert("f_ren".into(), vec![0x11_u8; 128 * 1024]);
            st.blobs.insert("f_del".into(), vec![0x22_u8; 128 * 1024]);
            st.blobs.insert("f_mod".into(), vec![0x33_u8; 128 * 1024]);
            st.blobs.insert("f_mov".into(), vec![0x44_u8; 128 * 1024]);
            st.blobs.insert("f_sub_hot".into(), vec![0x55_u8; 128 * 1024]);
            st.blobs.insert("f_sub_stream".into(), vec![0x66_u8; 2 * 1024 * 1024]);
            st.blobs.insert("f_ghost".into(), vec![0x77_u8; 2 * 1024 * 1024]);
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = VfsEngine::open(tmp.path().join("data"), GatewayEndpoints::default())
            .await
            .expect("open engine");
        let mut perf = engine.get_performance_settings().await;
        perf.min_free_disk_bytes = 0;
        engine
            .update_performance_settings(perf)
            .await
            .expect("update perf");
        engine
            .register_factory(Arc::new(MutableRemoteFactory {
                state: Arc::clone(&remote),
            }))
            .await;

        let mount = engine
            .create_mount(CreateMountRequest {
                name: "远端同步测试盘".into(),
                mount_path: "/remote-sync".into(),
                provider_type: "mutable_remote".into(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy {
                    chunk_size_bytes: 256 * 1024,
                    min_read_length_bytes: 256 * 1024,
                    default_read_length_bytes: 256 * 1024,
                    read_ahead_chunks: 0,
                    ..CachePolicy::default()
                },
                meta_ttl_secs: 600,
            })
            .await
            .expect("create mount");

        // 给 /ttl0_cinema 设置目录 TTL = 0（模拟 Infuse 影视库永不过期）
        engine
            .upsert_folder_ttl_rule(FolderTtlRule {
                mount_id: mount.id.clone(),
                folder_path: "/ttl0_cinema".to_string(),
                dir_cache_ttl_secs: 0,
                updated_at: Utc::now(),
            })
            .await
            .expect("set ttl0");

        let read_all = |eng: Arc<VfsEngine>, mid: String, path: &'static str, s: u64, e: u64| async move {
            let (_, mut stream) = eng.read_range_stream(&mid, path, s, e).await?;
            let mut buf = Vec::new();
            while let Some(chunk) = stream.next().await {
                buf.extend_from_slice(&chunk?);
            }
            Ok::<Vec<u8>, VfsError>(buf)
        };

        // Step A：热身写入所有文件的元数据与 L2-Hot / L2-Stream 缓存
        read_all(Arc::clone(&engine), mount.id.clone(), "/keep_rename.jpg", 0, 128 * 1024)
            .await
            .expect("warm ren");
        read_all(Arc::clone(&engine), mount.id.clone(), "/del_poster.jpg", 0, 128 * 1024)
            .await
            .expect("warm del");
        read_all(Arc::clone(&engine), mount.id.clone(), "/overwrite.jpg", 0, 128 * 1024)
            .await
            .expect("warm mod");
        read_all(Arc::clone(&engine), mount.id.clone(), "/move_src/moved.jpg", 0, 128 * 1024)
            .await
            .expect("warm mov");
        read_all(
            Arc::clone(&engine),
            mount.id.clone(),
            "/del_series/season1/ep1_poster.jpg",
            0,
            128 * 1024,
        )
        .await
        .expect("warm sub hot");
        read_all(
            Arc::clone(&engine),
            mount.id.clone(),
            "/del_series/season1/ep1_data.bin",
            0,
            256 * 1024,
        )
        .await
        .expect("warm sub stream");
        read_all(
            Arc::clone(&engine),
            mount.id.clone(),
            "/ttl0_cinema/ghost_movie.bin",
            0,
            256 * 1024,
        )
        .await
        .expect("warm ghost chunk 0");

        let st_initial = engine.status().await.expect("status");
        assert_eq!(st_initial.cache.hot_disk_files, 5);
        assert_eq!(st_initial.cache.stream_disk_files, 2);

        // Step B：在网盘外部删除 del_poster.jpg、同目录改名 keep_rename.jpg、原地覆盖 overwrite.jpg
        {
            let mut st = remote.lock().expect("lock");
            st.dirs.get_mut("0").unwrap().retain(|n| n.id != "f_del");
            st.blobs.remove("f_del");
            for n in st.dirs.get_mut("0").unwrap().iter_mut() {
                if n.id == "f_ren" {
                    n.name = "renamed_poster.jpg".to_string();
                } else if n.id == "f_mod" {
                    n.size = 140 * 1024;
                    n.modified_at = t2;
                }
            }
            st.blobs.insert("f_mod".into(), vec![0x99_u8; 140 * 1024]);
        }

        engine
            .list_dir(
                &mount.id,
                "/",
                &ListOptions {
                    force_refresh: true,
                    ..ListOptions::default()
                },
            )
            .await
            .expect("refresh root");

        // B1：外部删除的文件立刻从 path_cache 与 L2-Hot 彻底消失
        assert!(matches!(
            engine.stat(&mount.id, "/del_poster.jpg").await,
            Err(VfsError::NotFound(_))
        ));
        assert_eq!(
            engine.status().await.expect("st").cache.hot_disk_files,
            3,
            "f_del 被删且 f_mod 变更被失效后，L2-Hot 应由 5 降为 3（保留 f_ren/f_mov/f_sub_hot）"
        );

        // B2：同目录改名后旧路径立刻消失，新路径读取 0 次回源（完全保护 L2-Hot 缓存）
        assert!(matches!(
            engine.stat(&mount.id, "/keep_rename.jpg").await,
            Err(VfsError::NotFound(_))
        ));
        let ren_calls_before = *remote
            .lock()
            .expect("lock")
            .read_calls
            .get("f_ren")
            .unwrap_or(&0);
        let ren_bytes = read_all(
            Arc::clone(&engine),
            mount.id.clone(),
            "/renamed_poster.jpg",
            0,
            128 * 1024,
        )
        .await
        .expect("read renamed");
        assert_eq!(ren_bytes, vec![0x11_u8; 128 * 1024]);
        assert_eq!(
            *remote.lock().expect("lock").read_calls.get("f_ren").unwrap_or(&0),
            ren_calls_before,
            "同目录改名不应误清 L2-Hot 磁盘块缓存，重读应 0 回源"
        );

        // B3：原地修改后的文件拉取新版本数据
        let mod_bytes = read_all(
            Arc::clone(&engine),
            mount.id.clone(),
            "/overwrite.jpg",
            0,
            140 * 1024,
        )
        .await
        .expect("read overwritten");
        assert_eq!(mod_bytes, vec![0x99_u8; 140 * 1024]);

        // Step C：在网盘外部把 f_mov 从 /move_src 移动到 /move_dst（先刷目标再刷源）
        {
            let mut st = remote.lock().expect("lock");
            st.dirs.get_mut("d_msrc").unwrap().clear();
            st.dirs
                .get_mut("d_mdst")
                .unwrap()
                .push(mk_file("f_mov", "d_mdst", "moved.jpg", 128 * 1024, t1));
        }
        let refresh = ListOptions {
            force_refresh: true,
            ..ListOptions::default()
        };
        engine
            .list_dir(&mount.id, "/move_dst", &refresh)
            .await
            .expect("refresh dst");
        engine
            .list_dir(&mount.id, "/move_src", &refresh)
            .await
            .expect("refresh src");

        let mov_calls_before = *remote
            .lock()
            .expect("lock")
            .read_calls
            .get("f_mov")
            .unwrap_or(&0);
        let mov_bytes = read_all(
            Arc::clone(&engine),
            mount.id.clone(),
            "/move_dst/moved.jpg",
            0,
            128 * 1024,
        )
        .await
        .expect("read moved");
        assert_eq!(mov_bytes, vec![0x44_u8; 128 * 1024]);
        assert_eq!(
            *remote.lock().expect("lock").read_calls.get("f_mov").unwrap_or(&0),
            mov_calls_before,
            "跨目录移动（新目录已刷新）不应误清 L2-Hot 磁盘块缓存"
        );

        // Step D：在网盘外部删除整个嵌套目录 /del_series -> 刷新 / 后级联清理整棵子树元数据与双池缓存
        {
            let mut st = remote.lock().expect("lock");
            st.dirs.get_mut("0").unwrap().retain(|n| n.id != "d_series");
            st.dirs.remove("d_series");
            st.dirs.remove("d_s1");
            st.blobs.remove("f_sub_hot");
            st.blobs.remove("f_sub_stream");
        }
        engine
            .list_dir(&mount.id, "/", &refresh)
            .await
            .expect("refresh root after dir delete");

        assert!(matches!(
            engine.stat(&mount.id, "/del_series").await,
            Err(VfsError::NotFound(_))
        ));
        assert!(matches!(
            engine
                .stat(&mount.id, "/del_series/season1/ep1_poster.jpg")
                .await,
            Err(VfsError::NotFound(_))
        ));
        let st_after_dir_del = engine.status().await.expect("st dir del");
        assert_eq!(
            st_after_dir_del.cache.hot_disk_files, 3,
            "级联删除 /del_series 后 f_sub_hot 应被回收（仅剩 f_ren/f_mod/f_mov）"
        );
        assert_eq!(
            st_after_dir_del.cache.stream_disk_files, 1,
            "级联删除 /del_series 后 f_sub_stream 应被回收（仅剩 f_ghost）"
        );

        // Step E：TTL = 0 永不过期目录中，文件被外部删除且未刷新目录，读未命中块遇到 NotFound 立即原地自愈
        {
            let mut st = remote.lock().expect("lock");
            st.dirs.get_mut("d_ttl0").unwrap().clear();
            st.blobs.remove("f_ghost");
        }
        let read_ghost = read_all(
            Arc::clone(&engine),
            mount.id.clone(),
            "/ttl0_cinema/ghost_movie.bin",
            256 * 1024,
            512 * 1024,
        )
        .await;
        assert!(
            matches!(read_ghost, Err(VfsError::NotFound(_))),
            "上游已删文件读取未缓存块应返回 VfsError::NotFound，实际={read_ghost:?}"
        );
        assert!(
            matches!(
                engine.stat(&mount.id, "/ttl0_cinema/ghost_movie.bin").await,
                Err(VfsError::NotFound(_))
            ),
            "TTL=0 目录下遇 NotFound 后应立即自愈清除元数据鬼影"
        );
        let ttl0_list = engine
            .list_dir(&mount.id, "/ttl0_cinema", &ListOptions::default())
            .await
            .expect("ttl0 list");
        assert!(ttl0_list.is_empty(), "父目录 dir_cache 中的幽灵条目应已即时移除");
        assert_eq!(
            engine.status().await.expect("st final").cache.stream_disk_files,
            0,
            "f_ghost 此前缓存的 chunk 0 应被 NotFound 自愈同步回收"
        );
    }
}
