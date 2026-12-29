use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::bandwidth::BandwidthThrottle;
use crate::chunk_cache::{
    is_hot_small_file, is_video_file_name, WarmRangeOutcome, HOT_VIDEO_CHUNK_SIZE,
};
use crate::engine::VfsEngine;
use crate::error::{VfsError, VfsResult};
use crate::model::{
    normalize_virtual_path, FolderTtlRule, ListOptions, NodeKind, StartWarmupRequest, VfsEvent,
    VfsNode, WarmupJobSnapshot, WarmupJobStatus, WarmupMode, WarmupProfile, WarmupSchedule,
    WarmupSummary,
};

/// 预热批量解链批次大小（对齐夸克 `/file/download` 30 fid/批）
const WARMUP_BATCH_RESOLVE_SIZE: usize = 30;
/// 最多保留的近期预热任务快照数
const MAX_RETAINED_WARMUP_JOBS: usize = 24;
/// 前台观影结束后默认安静等待 5 秒再自动恢复预热
const DEFAULT_FOREGROUND_QUIET_GRACE: Duration = Duration::from_secs(5);

struct WarmupJobControl {
    snapshot: WarmupJobSnapshot,
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    abort_handle: Option<AbortHandle>,
}

#[derive(Clone)]
struct CandidateFile {
    virtual_path: String,
    node: VfsNode,
    is_video: bool,
}

/// Infuse 影视库后台预热引擎：递归建目录树 + 批量解链 + 断点跳过 + 前台观影绝对优先让路
pub struct LibraryWarmer {
    jobs: Arc<Mutex<HashMap<String, WarmupJobControl>>>,
    warmup_throttle: Arc<BandwidthThrottle>,
    concurrency: AtomicUsize,
    quiet_grace: Mutex<Duration>,
}

impl LibraryWarmer {
    pub fn new(concurrency: usize, speed_limit_kbps: u64) -> Self {
        Self {
            jobs: Arc::new(Mutex::new(HashMap::new())),
            warmup_throttle: BandwidthThrottle::new(speed_limit_kbps),
            concurrency: AtomicUsize::new(concurrency.clamp(1, 3)),
            quiet_grace: Mutex::new(DEFAULT_FOREGROUND_QUIET_GRACE),
        }
    }

    /// 热更新后台预热并发与独立限速
    pub fn apply_settings(&self, concurrency: usize, speed_limit_kbps: u64) {
        self.concurrency
            .store(concurrency.clamp(1, 3), Ordering::Relaxed);
        self.warmup_throttle.set_limit_kbps(speed_limit_kbps);
    }

    /// 供单元测试缩短前台安静恢复宽限窗口
    pub fn set_quiet_grace_for_test(&self, grace: Duration) {
        if let Ok(mut g) = self.quiet_grace.lock() {
            *g = grace;
        }
    }

    fn quiet_grace(&self) -> Duration {
        self.quiet_grace
            .lock()
            .map(|g| *g)
            .unwrap_or(DEFAULT_FOREGROUND_QUIET_GRACE)
    }

    /// 列出全部活跃及近期预热任务快照（按启动时间倒序）
    pub fn list_jobs(&self) -> Vec<WarmupJobSnapshot> {
        let mut out: Vec<WarmupJobSnapshot> = self
            .jobs
            .lock()
            .map(|g| g.values().map(|c| c.snapshot.clone()).collect())
            .unwrap_or_default();
        out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        out
    }

    pub fn pause_job(&self, engine: &VfsEngine, job_id: &str) -> bool {
        let updated = self.jobs.lock().ok().and_then(|mut map| {
            let ctrl = map.get_mut(job_id)?;
            if !is_active_status(ctrl.snapshot.status) {
                return None;
            }
            ctrl.paused.store(true, Ordering::SeqCst);
            ctrl.snapshot.status = WarmupJobStatus::Paused;
            ctrl.snapshot.speed_bps = 0;
            ctrl.snapshot.updated_at = Utc::now();
            Some(ctrl.snapshot.clone())
        });
        if let Some(job) = updated {
            let _ = engine.event_sender().send(VfsEvent::WarmupUpdated { job });
            true
        } else {
            false
        }
    }

    pub fn resume_job(&self, engine: &VfsEngine, job_id: &str) -> bool {
        let updated = self.jobs.lock().ok().and_then(|mut map| {
            let ctrl = map.get_mut(job_id)?;
            if ctrl.snapshot.status != WarmupJobStatus::Paused {
                return None;
            }
            ctrl.paused.store(false, Ordering::SeqCst);
            ctrl.snapshot.status = WarmupJobStatus::Running;
            ctrl.snapshot.updated_at = Utc::now();
            Some(ctrl.snapshot.clone())
        });
        if let Some(job) = updated {
            let _ = engine.event_sender().send(VfsEvent::WarmupUpdated { job });
            true
        } else {
            false
        }
    }

    pub fn cancel_job(&self, engine: &VfsEngine, job_id: &str) -> bool {
        let updated = self.jobs.lock().ok().and_then(|mut map| {
            let ctrl = map.get_mut(job_id)?;
            if !is_active_status(ctrl.snapshot.status) {
                return None;
            }
            ctrl.cancelled.store(true, Ordering::SeqCst);
            if let Some(h) = ctrl.abort_handle.take() {
                h.abort();
            }
            ctrl.snapshot.status = WarmupJobStatus::Cancelled;
            ctrl.snapshot.speed_bps = 0;
            ctrl.snapshot.updated_at = Utc::now();
            Some(ctrl.snapshot.clone())
        });
        if let Some(job) = updated {
            let _ = engine.event_sender().send(VfsEvent::WarmupUpdated { job });
            true
        } else {
            false
        }
    }

    /// 取消全部运行中的预热任务（在清空热区或删除全部缓存时调用）
    pub fn cancel_all(&self, engine: &VfsEngine) {
        let snapshots: Vec<WarmupJobSnapshot> = self
            .jobs
            .lock()
            .map(|mut map| {
                let mut changed = Vec::new();
                for ctrl in map.values_mut() {
                    if is_active_status(ctrl.snapshot.status) {
                        ctrl.cancelled.store(true, Ordering::SeqCst);
                        if let Some(h) = ctrl.abort_handle.take() {
                            h.abort();
                        }
                        ctrl.snapshot.status = WarmupJobStatus::Cancelled;
                        ctrl.snapshot.speed_bps = 0;
                        ctrl.snapshot.updated_at = Utc::now();
                        changed.push(ctrl.snapshot.clone());
                    }
                }
                changed
            })
            .unwrap_or_default();
        for job in snapshots {
            let _ = engine.event_sender().send(VfsEvent::WarmupUpdated { job });
        }
    }

    /// 启动单个影视目录预热任务（防同目录并发重复启动）
    pub async fn start_job(
        &self,
        engine: Arc<VfsEngine>,
        req: StartWarmupRequest,
    ) -> VfsResult<WarmupJobSnapshot> {
        let (profile_id, mount_id, folder_path, mode, pin_ttl) =
            if let Some(pid) = req.profile_id.clone() {
                let profile = engine
                    .store()
                    .get_warmup_profile(&pid)
                    .await?
                    .ok_or_else(|| VfsError::NotFound(format!("未找到预热方案: {pid}")))?;
                (
                    Some(profile.id),
                    profile.mount_id,
                    profile.folder_path,
                    req.mode.unwrap_or(profile.mode),
                    req.pin_meta_ttl_zero.unwrap_or(profile.pin_meta_ttl_zero),
                )
            } else {
                let mount_id = req
                    .mount_id
                    .ok_or_else(|| VfsError::Config("启动预热必须指定 mount_id 或 profile_id".to_string()))?;
                let raw_path = req.folder_path.unwrap_or_else(|| "/".to_string());
                let folder_path = normalize_virtual_path(&raw_path)?;
                (
                    None,
                    mount_id,
                    folder_path,
                    req.mode.unwrap_or(WarmupMode::MediaHot),
                    req.pin_meta_ttl_zero.unwrap_or(true),
                )
            };

        // 预先校验挂载点与目录存在
        let dir_node = engine.stat(&mount_id, &folder_path).await?;
        if dir_node.kind != NodeKind::Directory {
            return Err(VfsError::InvalidPath(format!(
                "预热目标必须是目录: {folder_path}"
            )));
        }

        // 若勾选了「元数据永不过期」，联动写入目录 TTL = 0 规则加速 Infuse 扫库
        if pin_ttl {
            let _ = engine
                .upsert_folder_ttl_rule(FolderTtlRule {
                    mount_id: mount_id.clone(),
                    folder_path: folder_path.clone(),
                    dir_cache_ttl_secs: 0,
                    updated_at: Utc::now(),
                })
                .await;
        }

        // 同挂载点同目录若已有活跃预热任务，直接返回当前快照防止重复扫描
        if let Ok(map) = self.jobs.lock() {
            if let Some(existing) = map.values().find(|c| {
                c.snapshot.mount_id == mount_id
                    && c.snapshot.folder_path == folder_path
                    && is_active_status(c.snapshot.status)
            }) {
                return Ok(existing.snapshot.clone());
            }
        }

        let job_id = Uuid::new_v4().to_string();
        let now = Utc::now();
        let snapshot = WarmupJobSnapshot {
            id: job_id.clone(),
            profile_id: profile_id.clone(),
            mount_id: mount_id.clone(),
            folder_path: folder_path.clone(),
            mode,
            status: WarmupJobStatus::Queued,
            current_item: None,
            scanned_dirs: 0,
            total_candidates: 0,
            processed_candidates: 0,
            warmed_videos: 0,
            warmed_small_files: 0,
            skipped_cached: 0,
            failed_items: 0,
            bytes_fetched: 0,
            speed_bps: 0,
            error: None,
            started_at: now,
            updated_at: now,
        };

        let paused = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));

        {
            let mut map = self
                .jobs
                .lock()
                .map_err(|_| VfsError::Internal("warmup jobs 锁已中毒".to_string()))?;
            prune_old_finished_jobs(&mut map);
            map.insert(
                job_id.clone(),
                WarmupJobControl {
                    snapshot: snapshot.clone(),
                    paused: Arc::clone(&paused),
                    cancelled: Arc::clone(&cancelled),
                    abort_handle: None,
                },
            );
        }

        let _ = engine
            .event_sender()
            .send(VfsEvent::WarmupUpdated {
                job: snapshot.clone(),
            });

        let jobs_ref = Arc::clone(&self.jobs);
        let throttle = Arc::clone(&self.warmup_throttle);
        let concurrency = self.concurrency.load(Ordering::Relaxed).clamp(1, 3);
        let quiet_grace = self.quiet_grace();
        let engine_task = Arc::clone(&engine);
        let job_id_task = job_id.clone();

        let handle = tokio::spawn(async move {
            run_warmup_job(
                engine_task,
                jobs_ref,
                job_id_task,
                profile_id,
                mount_id,
                folder_path,
                mode,
                paused,
                cancelled,
                throttle,
                concurrency,
                quiet_grace,
            )
            .await;
        });

        if let Ok(mut map) = self.jobs.lock() {
            if let Some(ctrl) = map.get_mut(&job_id) {
                ctrl.abort_handle = Some(handle.abort_handle());
            }
        }

        Ok(snapshot)
    }

    /// 定时调度检查：扫描启用的非手动预热方案，到期且前台空闲时自动触发增量预热
    pub async fn tick_scheduled_profiles(&self, engine: Arc<VfsEngine>) {
        if engine.chunk_cache().active_foreground_readers_total() > 0 {
            return;
        }
        let Ok(profiles) = engine.store().list_warmup_profiles().await else {
            return;
        };
        let now = Utc::now();
        for profile in profiles {
            if !profile.enabled {
                continue;
            }
            let Some(interval) = profile.schedule.interval_secs() else {
                continue;
            };
            let due = profile
                .last_run_at
                .map(|ts| now.signed_duration_since(ts).num_seconds() >= interval as i64)
                .unwrap_or(true);
            if !due {
                continue;
            }
            let mode = match profile.mode {
                WarmupMode::MetadataOnly => WarmupMode::MetadataOnly,
                WarmupMode::MediaHot | WarmupMode::Incremental => WarmupMode::Incremental,
            };
            if let Err(err) = self
                .start_job(
                    Arc::clone(&engine),
                    StartWarmupRequest {
                        profile_id: Some(profile.id.clone()),
                        mount_id: None,
                        folder_path: None,
                        mode: Some(mode),
                        pin_meta_ttl_zero: None,
                    },
                )
                .await
            {
                debug!(
                    profile_id = %profile.id,
                    folder = %profile.folder_path,
                    "定时预热跳过: {err}"
                );
            }
        }
    }
}

fn is_active_status(status: WarmupJobStatus) -> bool {
    matches!(
        status,
        WarmupJobStatus::Queued
            | WarmupJobStatus::Running
            | WarmupJobStatus::YieldedForPlayback
            | WarmupJobStatus::Paused
    )
}

fn prune_old_finished_jobs(map: &mut HashMap<String, WarmupJobControl>) {
    if map.len() < MAX_RETAINED_WARMUP_JOBS {
        return;
    }
    let mut finished: Vec<(String, chrono::DateTime<Utc>)> = map
        .iter()
        .filter(|(_, c)| !is_active_status(c.snapshot.status))
        .map(|(id, c)| (id.clone(), c.snapshot.updated_at))
        .collect();
    finished.sort_by_key(|(_, ts)| *ts);
    let remove_count = map
        .len()
        .saturating_sub(MAX_RETAINED_WARMUP_JOBS.saturating_sub(1));
    for (id, _) in finished.into_iter().take(remove_count) {
        map.remove(&id);
    }
}

fn update_and_emit(
    engine: &VfsEngine,
    jobs: &Arc<Mutex<HashMap<String, WarmupJobControl>>>,
    job_id: &str,
    emit: bool,
    f: impl FnOnce(&mut WarmupJobSnapshot),
) {
    let snap = jobs.lock().ok().and_then(|mut map| {
        let ctrl = map.get_mut(job_id)?;
        f(&mut ctrl.snapshot);
        ctrl.snapshot.updated_at = Utc::now();
        Some(ctrl.snapshot.clone())
    });
    if emit {
        if let Some(job) = snap {
            let _ = engine.event_sender().send(VfsEvent::WarmupUpdated { job });
        }
    }
}

/// 检查取消/手动暂停以及「前台观影绝对优先让路」
async fn wait_for_foreground_and_controls(
    engine: &VfsEngine,
    jobs: &Arc<Mutex<HashMap<String, WarmupJobControl>>>,
    job_id: &str,
    paused: &AtomicBool,
    cancelled: &AtomicBool,
    quiet_grace: Duration,
) -> VfsResult<()> {
    let mut yielded_once = false;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(VfsError::Cancelled("用户取消了影视库预热任务".to_string()));
        }

        if paused.load(Ordering::SeqCst) {
            update_and_emit(engine, jobs, job_id, true, |s| {
                s.status = WarmupJobStatus::Paused;
                s.speed_bps = 0;
            });
            tokio::time::sleep(Duration::from_millis(150)).await;
            continue;
        }

        if engine.chunk_cache().active_foreground_readers_total() > 0 {
            if !yielded_once {
                yielded_once = true;
                update_and_emit(engine, jobs, job_id, true, |s| {
                    s.status = WarmupJobStatus::YieldedForPlayback;
                    s.speed_bps = 0;
                });
            }
            let notify = engine.chunk_cache().foreground_idle_notify();
            let _ = tokio::time::timeout(Duration::from_millis(250), notify.notified()).await;
            continue;
        }

        if yielded_once {
            // 等待前台连续安静满 quiet_grace（默认 5 秒）后再平滑恢复，避免播放器换段或 seek 瞬间抢带宽
            let quiet_start = Instant::now();
            let mut interrupted = false;
            while quiet_start.elapsed() < quiet_grace {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(VfsError::Cancelled("用户取消了影视库预热任务".to_string()));
                }
                if paused.load(Ordering::SeqCst)
                    || engine.chunk_cache().active_foreground_readers_total() > 0
                {
                    interrupted = true;
                    break;
                }
                let remain = quiet_grace.saturating_sub(quiet_start.elapsed());
                tokio::time::sleep(remain.min(Duration::from_millis(120))).await;
            }
            if interrupted {
                continue;
            }
            update_and_emit(engine, jobs, job_id, true, |s| {
                s.status = WarmupJobStatus::Running;
            });
        }

        return Ok(());
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_warmup_job(
    engine: Arc<VfsEngine>,
    jobs: Arc<Mutex<HashMap<String, WarmupJobControl>>>,
    job_id: String,
    profile_id: Option<String>,
    mount_id: String,
    folder_path: String,
    mode: WarmupMode,
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    throttle: Arc<BandwidthThrottle>,
    concurrency: usize,
    quiet_grace: Duration,
) {
    let run_started = Instant::now();
    update_and_emit(&engine, &jobs, &job_id, true, |s| {
        s.status = WarmupJobStatus::Running;
    });

    let result = execute_warmup_pipeline(
        &engine,
        &jobs,
        &job_id,
        &mount_id,
        &folder_path,
        mode,
        &paused,
        &cancelled,
        &throttle,
        concurrency,
        quiet_grace,
        run_started,
    )
    .await;

    let final_snap = jobs.lock().ok().and_then(|mut map| {
        let ctrl = map.get_mut(&job_id)?;
        ctrl.abort_handle = None;
        ctrl.snapshot.speed_bps = 0;
        ctrl.snapshot.current_item = None;
        match &result {
            Ok(()) => {
                ctrl.snapshot.status = WarmupJobStatus::Completed;
            }
            Err(VfsError::Cancelled(_)) => {
                ctrl.snapshot.status = WarmupJobStatus::Cancelled;
            }
            Err(err) => {
                ctrl.snapshot.status = WarmupJobStatus::Failed;
                ctrl.snapshot.error = Some(err.to_string());
            }
        }
        ctrl.snapshot.updated_at = Utc::now();
        Some(ctrl.snapshot.clone())
    });

    if let Some(snap) = final_snap {
        info!(
            job_id = %snap.id,
            mount = %snap.mount_id,
            folder = %snap.folder_path,
            status = ?snap.status,
            dirs = snap.scanned_dirs,
            videos = snap.warmed_videos,
            small = snap.warmed_small_files,
            skipped = snap.skipped_cached,
            bytes = snap.bytes_fetched,
            "影视库预热任务结束"
        );
        if snap.status == WarmupJobStatus::Completed {
            if let Some(pid) = profile_id {
                let summary = WarmupSummary {
                    scanned_dirs: snap.scanned_dirs,
                    total_files: snap.total_candidates,
                    warmed_videos: snap.warmed_videos,
                    warmed_small_files: snap.warmed_small_files,
                    skipped_cached: snap.skipped_cached,
                    failed_items: snap.failed_items,
                    bytes_fetched: snap.bytes_fetched,
                };
                let _ = engine
                    .store()
                    .update_warmup_profile_run_result(&pid, Utc::now(), &summary)
                    .await;
            }
        }
        let _ = engine
            .event_sender()
            .send(VfsEvent::WarmupUpdated { job: snap });
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_warmup_pipeline(
    engine: &Arc<VfsEngine>,
    jobs: &Arc<Mutex<HashMap<String, WarmupJobControl>>>,
    job_id: &str,
    mount_id: &str,
    folder_path: &str,
    mode: WarmupMode,
    paused: &Arc<AtomicBool>,
    cancelled: &Arc<AtomicBool>,
    throttle: &Arc<BandwidthThrottle>,
    concurrency: usize,
    quiet_grace: Duration,
    run_started: Instant,
) -> VfsResult<()> {
    let (mount_cfg, provider) = engine.active_mount_pair(mount_id).await?;
    let tiered = engine.chunk_cache().tiered_config();
    let hot_chunk = HOT_VIDEO_CHUNK_SIZE.min(mount_cfg.cache_policy.chunk_size_bytes.max(1));

    // ==================== Stage A：BFS 递归扫描目录树写入 SQLite ====================
    let mut dir_queue: VecDeque<String> = VecDeque::new();
    dir_queue.push_back(folder_path.to_string());
    let mut candidates: Vec<CandidateFile> = Vec::new();
    let mut last_emit = Instant::now();

    while let Some(cur_dir) = dir_queue.pop_front() {
        wait_for_foreground_and_controls(engine, jobs, job_id, paused, cancelled, quiet_grace)
            .await?;

        let list_opts = ListOptions {
            force_refresh: mode == WarmupMode::Incremental,
            ..ListOptions::default()
        };
        let nodes = match engine.list_dir(mount_id, &cur_dir, &list_opts).await {
            Ok(nodes) => nodes,
            Err(VfsError::NotFound(_)) => {
                info!(dir = %cur_dir, "预热扫描发现目录已在远端删除，已自动回收本地残留缓存");
                engine.evict_missing_dir_locally(mount_id, &cur_dir, None).await;
                continue;
            }
            Err(VfsError::RateLimited(msg)) => {
                warn!(dir = %cur_dir, "预热扫目录触发限流，退避 15 秒重试: {msg}");
                tokio::time::sleep(Duration::from_secs(15)).await;
                engine.list_dir(mount_id, &cur_dir, &list_opts).await?
            }
            Err(err) => {
                warn!(dir = %cur_dir, "预热列目录失败，跳过该目录: {err}");
                update_and_emit(engine, jobs, job_id, false, |s| {
                    s.failed_items += 1;
                });
                continue;
            }
        };

        for node in nodes {
            let child_path = if cur_dir == "/" {
                format!("/{}", node.name)
            } else {
                format!("{}/{}", cur_dir.trim_end_matches('/'), node.name)
            };
            if node.kind == NodeKind::Directory {
                dir_queue.push_back(child_path);
            } else if mode != WarmupMode::MetadataOnly && node.size > 0 {
                let is_small =
                    is_hot_small_file(&node.name, node.size, tiered.hot_small_file_max_bytes);
                let is_video = is_video_file_name(&node.name) && node.size >= hot_chunk;
                if is_small || is_video {
                    candidates.push(CandidateFile {
                        virtual_path: child_path,
                        node,
                        is_video,
                    });
                }
            }
        }

        let should_emit = last_emit.elapsed() >= Duration::from_millis(250);
        if should_emit {
            last_emit = Instant::now();
        }
        update_and_emit(engine, jobs, job_id, should_emit, |s| {
            s.scanned_dirs += 1;
            s.total_candidates = candidates.len() as u64;
            s.current_item = Some(cur_dir);
        });
    }

    update_and_emit(engine, jobs, job_id, true, |s| {
        s.total_candidates = candidates.len() as u64;
    });

    if mode == WarmupMode::MetadataOnly || candidates.is_empty() {
        return Ok(());
    }

    // ==================== Stage B：断点预过滤已缓存热区 + 30-fid 批量解链 ====================
    let mut to_warm: Vec<CandidateFile> = Vec::new();
    let mut skipped_count = 0u64;

    for item in candidates {
        let already_cached = if item.is_video {
            let (head_end, tail_start) = compute_video_hot_bounds(
                item.node.size,
                hot_chunk,
                tiered.video_head_cache_bytes,
                tiered.video_tail_cache_bytes,
            );
            let head_ok = head_end == 0
                || engine
                    .chunk_cache()
                    .is_hot_range_cached(mount_id, &item.node, 0, head_end, hot_chunk);
            let tail_ok = tail_start >= item.node.size
                || engine.chunk_cache().is_hot_range_cached(
                    mount_id,
                    &item.node,
                    tail_start,
                    item.node.size,
                    hot_chunk,
                );
            head_ok && tail_ok
        } else {
            engine.chunk_cache().is_hot_range_cached(
                mount_id,
                &item.node,
                0,
                item.node.size,
                item.node.size.max(1),
            )
        };

        if already_cached {
            skipped_count += 1;
        } else {
            to_warm.push(item);
        }
    }

    if skipped_count > 0 {
        update_and_emit(engine, jobs, job_id, true, |s| {
            s.skipped_cached += skipped_count;
            s.processed_candidates += skipped_count;
        });
    }

    if to_warm.is_empty() {
        return Ok(());
    }

    // 按每批 30 个文件分批批量解链，再按受控并发写入 L2-Hot
    let sem = Arc::new(Semaphore::new(concurrency.clamp(1, 3)));
    let mut rate_limit_backoff_secs = 15_u64;

    for batch in to_warm.chunks(WARMUP_BATCH_RESOLVE_SIZE) {
        wait_for_foreground_and_controls(engine, jobs, job_id, paused, cancelled, quiet_grace)
            .await?;

        let fids: Vec<String> = batch.iter().map(|c| c.node.id.clone()).collect();
        match provider.resolve_downloads_batch(&fids).await {
            Ok(_) => {
                rate_limit_backoff_secs = 15;
            }
            Err(VfsError::AuthExpired(msg)) => return Err(VfsError::AuthExpired(msg)),
            Err(VfsError::RateLimited(msg)) => {
                warn!(
                    backoff_secs = rate_limit_backoff_secs,
                    "预热批量解链触发限流，指数退避后重试: {msg}"
                );
                tokio::time::sleep(Duration::from_secs(rate_limit_backoff_secs)).await;
                rate_limit_backoff_secs = (rate_limit_backoff_secs * 2).min(60);
                let _ = provider.resolve_downloads_batch(&fids).await;
            }
            Err(err) => {
                debug!("批量解链返回非致命异常（后续拉流将自动按需回退）: {err}");
            }
        }

        let mut handles = Vec::with_capacity(batch.len());
        for item in batch.iter().cloned() {
            wait_for_foreground_and_controls(engine, jobs, job_id, paused, cancelled, quiet_grace)
                .await?;
            let permit = Arc::clone(&sem)
                .acquire_owned()
                .await
                .map_err(|_| VfsError::Internal("预热并发信号量已关闭".to_string()))?;
            let engine_c = Arc::clone(engine);
            let jobs_c = Arc::clone(jobs);
            let job_id_c = job_id.to_string();
            let mount_id_c = mount_id.to_string();
            let provider_c = Arc::clone(&provider);
            let policy_c = mount_cfg.cache_policy.clone();
            let throttle_c = Arc::clone(throttle);
            let paused_c = Arc::clone(paused);
            let cancelled_c = Arc::clone(cancelled);

            handles.push(tokio::spawn(async move {
                let _permit = permit;
                if let Err(err) = wait_for_foreground_and_controls(
                    &engine_c,
                    &jobs_c,
                    &job_id_c,
                    &paused_c,
                    &cancelled_c,
                    quiet_grace,
                )
                .await
                {
                    return Err(err);
                }

                update_and_emit(&engine_c, &jobs_c, &job_id_c, false, |s| {
                    s.current_item = Some(item.virtual_path.clone());
                });

                let mut fetched_total = 0u64;
                let mut any_fetched = false;
                let warm_res: VfsResult<()> = async {
                    if item.is_video {
                        let (head_end, tail_start) = compute_video_hot_bounds(
                            item.node.size,
                            hot_chunk,
                            tiered.video_head_cache_bytes,
                            tiered.video_tail_cache_bytes,
                        );
                        if head_end > 0 {
                            match engine_c
                                .chunk_cache()
                                .warm_hot_range(
                                    &mount_id_c,
                                    &item.virtual_path,
                                    Arc::clone(&provider_c),
                                    &item.node,
                                    &policy_c,
                                    0,
                                    head_end,
                                    hot_chunk,
                                    &throttle_c,
                                )
                                .await?
                            {
                                WarmRangeOutcome::FetchedBytes(n) => {
                                    fetched_total += n;
                                    any_fetched = true;
                                }
                                WarmRangeOutcome::SkippedCached => {}
                            }
                        }

                        wait_for_foreground_and_controls(
                            &engine_c,
                            &jobs_c,
                            &job_id_c,
                            &paused_c,
                            &cancelled_c,
                            quiet_grace,
                        )
                        .await?;

                        if tail_start < item.node.size {
                            match engine_c
                                .chunk_cache()
                                .warm_hot_range(
                                    &mount_id_c,
                                    &item.virtual_path,
                                    provider_c,
                                    &item.node,
                                    &policy_c,
                                    tail_start,
                                    item.node.size,
                                    hot_chunk,
                                    &throttle_c,
                                )
                                .await?
                            {
                                WarmRangeOutcome::FetchedBytes(n) => {
                                    fetched_total += n;
                                    any_fetched = true;
                                }
                                WarmRangeOutcome::SkippedCached => {}
                            }
                        }
                        Ok(())
                    } else {
                        match engine_c
                            .chunk_cache()
                            .warm_hot_range(
                                &mount_id_c,
                                &item.virtual_path,
                                provider_c,
                                &item.node,
                                &policy_c,
                                0,
                                item.node.size,
                                item.node.size.max(1),
                                &throttle_c,
                            )
                            .await?
                        {
                            WarmRangeOutcome::FetchedBytes(n) => {
                                fetched_total += n;
                                any_fetched = true;
                            }
                            WarmRangeOutcome::SkippedCached => {}
                        }
                        Ok(())
                    }
                }
                .await;

                let elapsed_secs = run_started.elapsed().as_secs_f64().max(0.2);
                match warm_res {
                    Ok(()) => {
                        update_and_emit(&engine_c, &jobs_c, &job_id_c, true, |s| {
                            s.processed_candidates += 1;
                            s.bytes_fetched = s.bytes_fetched.saturating_add(fetched_total);
                            s.speed_bps = (s.bytes_fetched as f64 / elapsed_secs) as u64;
                            if any_fetched {
                                if item.is_video {
                                    s.warmed_videos += 1;
                                } else {
                                    s.warmed_small_files += 1;
                                }
                            } else {
                                s.skipped_cached += 1;
                            }
                        });
                        Ok(())
                    }
                    Err(VfsError::Cancelled(msg)) => Err(VfsError::Cancelled(msg)),
                    Err(VfsError::NotFound(_)) => {
                        info!(
                            path = %item.virtual_path,
                            "预热时检测到文件已在远端删除，已自动回收本地残留缓存"
                        );
                        engine_c
                            .evict_missing_file_locally(
                                &mount_id_c,
                                &item.virtual_path,
                                &item.node,
                            )
                            .await;
                        update_and_emit(&engine_c, &jobs_c, &job_id_c, true, |s| {
                            s.processed_candidates += 1;
                        });
                        Ok(())
                    }
                    Err(err) => {
                        warn!(path = %item.virtual_path, "预热文件失败，已跳过: {err}");
                        update_and_emit(&engine_c, &jobs_c, &job_id_c, true, |s| {
                            s.processed_candidates += 1;
                            s.failed_items += 1;
                        });
                        Ok(())
                    }
                }
            }));
        }

        for h in handles {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(VfsError::Cancelled(msg))) => return Err(VfsError::Cancelled(msg)),
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err(VfsError::Cancelled("预热任务已中止".to_string())),
            }
        }
    }

    Ok(())
}

fn compute_video_hot_bounds(
    file_size: u64,
    hot_chunk: u64,
    head_bytes: u64,
    tail_bytes: u64,
) -> (u64, u64) {
    let head_end = if head_bytes > 0 {
        head_bytes
            .div_ceil(hot_chunk)
            .saturating_mul(hot_chunk)
            .min(file_size)
    } else {
        0
    };
    let tail_start = if tail_bytes > 0 {
        let raw = file_size.saturating_sub(tail_bytes);
        ((raw / hot_chunk) * hot_chunk).max(head_end)
    } else {
        file_size
    };
    (head_end, tail_start)
}

/// 根据请求构造持久化预热方案记录
pub fn build_warmup_profile_record(
    existing_id: Option<String>,
    existing_created: Option<chrono::DateTime<Utc>>,
    mount_id: String,
    folder_path: String,
    mode: WarmupMode,
    schedule: WarmupSchedule,
    pin_meta_ttl_zero: bool,
    enabled: bool,
) -> WarmupProfile {
    let now = Utc::now();
    WarmupProfile {
        id: existing_id.unwrap_or_else(|| Uuid::new_v4().to_string()),
        mount_id,
        folder_path,
        mode,
        schedule,
        pin_meta_ttl_zero,
        enabled,
        last_run_at: None,
        last_summary: None,
        created_at: existing_created.unwrap_or(now),
        updated_at: now,
    }
}
