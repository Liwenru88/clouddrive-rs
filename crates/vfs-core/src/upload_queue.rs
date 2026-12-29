use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::{broadcast, mpsc, oneshot, Semaphore};
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::bandwidth::BandwidthThrottle;
use crate::db::MetadataStore;
use crate::error::{VfsError, VfsResult};
use crate::model::{
    SystemPerformanceSettings, TransferOperatorType, TransferSourceMode, TransferStage,
    TransferStatus, TransferTask, VfsEvent, VfsNode,
};
use crate::provider::{StorageProvider, UploadContext, UploadPayload, UploadProgressUpdate};

/// 并行下载默认分片大小（8 MiB）
const DEFAULT_PARALLEL_DOWNLOAD_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
/// SQLite 进度低频落盘节流间隔（避免 64 KiB 回调高频写库）
const DB_PERSIST_INTERVAL: Duration = Duration::from_secs(2);
/// 前端事件广播节流间隔（保持丝滑进度条同时避免事件洪峰）
const EVENT_EMIT_INTERVAL: Duration = Duration::from_millis(150);

/// 任务完成回调（例如用于在后台异步上传完成后精准回填 `MetaCache`）
pub type UploadCompleteCallback = Arc<dyn Fn(VfsNode) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParallelProgressSidecar {
    file_size: u64,
    chunk_size: u64,
    num_chunks: u64,
    completed_chunks: Vec<u64>,
}

/// EWMA 平滑速率与 ETA 估算器
#[derive(Debug)]
struct SpeedEstimator {
    last_sample_at: Instant,
    last_bytes: u64,
    ewma_bps: f64,
    has_sample: bool,
}

impl SpeedEstimator {
    fn new(initial_bytes: u64) -> Self {
        Self {
            last_sample_at: Instant::now(),
            last_bytes: initial_bytes,
            ewma_bps: 0.0,
            has_sample: false,
        }
    }

    fn reset(&mut self, bytes: u64) {
        self.last_sample_at = Instant::now();
        self.last_bytes = bytes;
        self.ewma_bps = 0.0;
        self.has_sample = false;
    }

    fn update(&mut self, current_bytes: u64, total_bytes: u64) -> (u64, Option<u64>) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_sample_at).as_secs_f64();
        if current_bytes < self.last_bytes {
            // 阶段切换（如 Hashing -> Uploading）重置基线
            self.reset(current_bytes);
            return (0, None);
        }
        if dt >= 0.2 {
            let delta = current_bytes.saturating_sub(self.last_bytes) as f64;
            let inst = delta / dt;
            self.ewma_bps = if self.has_sample {
                0.3 * inst + 0.7 * self.ewma_bps
            } else {
                self.has_sample = true;
                inst
            };
            self.last_sample_at = now;
            self.last_bytes = current_bytes;
        }
        let speed = self.ewma_bps.max(0.0) as u64;
        let eta = if speed > 0 && total_bytes > current_bytes {
            Some((total_bytes - current_bytes).div_ceil(speed))
        } else {
            None
        };
        (speed, eta)
    }
}

struct PriorityWaiter {
    priority: u8,
    seq: u64,
    tx: oneshot::Sender<()>,
}

impl PartialEq for PriorityWaiter {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.seq == other.seq
    }
}
impl Eq for PriorityWaiter {}

impl PartialOrd for PriorityWaiter {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for PriorityWaiter {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // BinaryHeap 为大顶堆：priority 越小（如 MountWrite=0）优先级越高，同优先级 seq 越小越先出队
        other
            .priority
            .cmp(&self.priority)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// 支持来源优先级插队的异步并发槽位池（前台挂载写入永远优先于后台备份/手动上传）
struct PrioritySlotPool {
    max_slots: usize,
    in_use: usize,
    seq: u64,
    waiters: BinaryHeap<PriorityWaiter>,
}

struct PriorityPermit {
    pool: Arc<Mutex<PrioritySlotPool>>,
}

impl Drop for PriorityPermit {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pool.lock() {
            guard.in_use = guard.in_use.saturating_sub(1);
            while guard.in_use < guard.max_slots {
                let Some(next) = guard.waiters.pop() else {
                    break;
                };
                if next.tx.send(()).is_ok() {
                    guard.in_use += 1;
                }
            }
        }
    }
}

struct TaskControl {
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    abort_handle: Option<AbortHandle>,
}

/// 两阶段解耦上传管线（Stage 1 哈希/秒传预处理池 + Stage 2 优先级网络上传池）、
/// 内存态实时进度/EWMA 速率注册表、并行断点续传下载器与跨云 `CopySpool` 调度中心
pub struct UploadQueue {
    store: MetadataStore,
    events: broadcast::Sender<VfsEvent>,
    preprocess_sem: RwLock<Arc<Semaphore>>,
    process_pool: Arc<Mutex<PrioritySlotPool>>,
    download_throttle: Arc<BandwidthThrottle>,
    upload_throttle: Arc<BandwidthThrottle>,
    controls: Arc<Mutex<HashMap<String, TaskControl>>>,
    /// 内存实时快照表（承载 64 KiB 级进度、阶段、EWMA 速率与 ETA，避免高频写 SQLite）
    live_tasks: Arc<RwLock<HashMap<String, TransferTask>>>,
    spool_dir: PathBuf,
}

impl UploadQueue {
    pub fn new(
        store: MetadataStore,
        events: broadcast::Sender<VfsEvent>,
        download_throttle: Arc<BandwidthThrottle>,
        upload_throttle: Arc<BandwidthThrottle>,
        spool_dir: PathBuf,
    ) -> Self {
        let defaults = SystemPerformanceSettings::default();
        Self {
            store,
            events,
            preprocess_sem: RwLock::new(Arc::new(Semaphore::new(
                defaults.max_preprocess_tasks.max(1),
            ))),
            process_pool: Arc::new(Mutex::new(PrioritySlotPool {
                max_slots: defaults.max_process_tasks.max(1),
                in_use: 0,
                seq: 0,
                waiters: BinaryHeap::new(),
            })),
            download_throttle,
            upload_throttle,
            controls: Arc::new(Mutex::new(HashMap::new())),
            live_tasks: Arc::new(RwLock::new(HashMap::new())),
            spool_dir,
        }
    }

    /// 热更新两阶段并发上限
    pub fn apply_concurrency(&self, max_preprocess: usize, max_process: usize) {
        if let Ok(mut guard) = self.preprocess_sem.write() {
            *guard = Arc::new(Semaphore::new(max_preprocess.max(1)));
        }
        if let Ok(mut pool) = self.process_pool.lock() {
            pool.max_slots = max_process.max(1);
            while pool.in_use < pool.max_slots {
                let Some(next) = pool.waiters.pop() else {
                    break;
                };
                if next.tx.send(()).is_ok() {
                    pool.in_use += 1;
                }
            }
        }
    }

    /// 当前活跃（待处理/运行/暂停）任务数量，供批量目录扫描背压水位控制
    pub fn active_task_count(&self) -> usize {
        self.controls.lock().map(|g| g.len()).unwrap_or(0)
    }

    async fn acquire_preprocess(&self) -> VfsResult<tokio::sync::OwnedSemaphorePermit> {
        let sem = self
            .preprocess_sem
            .read()
            .map(|g| Arc::clone(&g))
            .map_err(|_| VfsError::Internal("preprocess_sem 锁已中毒".to_string()))?;
        sem.acquire_owned()
            .await
            .map_err(|_| VfsError::Internal("预处理信号量已关闭".to_string()))
    }

    async fn acquire_process_slot(
        pool: &Arc<Mutex<PrioritySlotPool>>,
        priority: u8,
    ) -> VfsResult<PriorityPermit> {
        let rx_opt = {
            let mut guard = pool
                .lock()
                .map_err(|_| VfsError::Internal("process_pool 锁已中毒".to_string()))?;
            if guard.in_use < guard.max_slots && guard.waiters.is_empty() {
                guard.in_use += 1;
                None
            } else {
                let seq = guard.seq;
                guard.seq = guard.seq.saturating_add(1);
                let (tx, rx) = oneshot::channel();
                guard.waiters.push(PriorityWaiter { priority, seq, tx });
                Some(rx)
            }
        };

        if let Some(rx) = rx_opt {
            rx.await
                .map_err(|_| VfsError::Internal("上传优先级调度队列已关闭".to_string()))?;
        }
        Ok(PriorityPermit {
            pool: Arc::clone(pool),
        })
    }

    /// 列出传输任务，并用内存 `live_tasks` 覆盖活跃任务的实时速率、阶段与字节进度
    pub async fn list_tasks(&self) -> VfsResult<Vec<TransferTask>> {
        let mut tasks = self.store.list_transfer_tasks().await?;
        let live_map: HashMap<String, TransferTask> = self
            .live_tasks
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        let mut seen = HashSet::with_capacity(tasks.len());
        for task in &mut tasks {
            seen.insert(task.id.clone());
            if let Some(live) = live_map.get(&task.id) {
                *task = live.clone();
            }
        }
        for (id, live) in live_map {
            if !seen.contains(&id) {
                tasks.insert(0, live);
            }
        }
        Ok(tasks)
    }

    pub fn pause_task(&self, task_id: &str) -> bool {
        let changed = if let Ok(guard) = self.controls.lock() {
            if let Some(ctrl) = guard.get(task_id) {
                ctrl.paused.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            if let Ok(mut live) = self.live_tasks.write() {
                if let Some(t) = live.get_mut(task_id) {
                    t.status = TransferStatus::Paused;
                    t.speed_bps = 0;
                    t.eta_secs = None;
                    t.updated_at = Utc::now();
                    let _ = self.events.send(VfsEvent::TransferUpdated {
                        task: t.clone(),
                    });
                }
            }
        }
        changed
    }

    pub fn resume_task(&self, task_id: &str) -> bool {
        let changed = if let Ok(guard) = self.controls.lock() {
            if let Some(ctrl) = guard.get(task_id) {
                ctrl.paused.store(false, Ordering::SeqCst);
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            if let Ok(mut live) = self.live_tasks.write() {
                if let Some(t) = live.get_mut(task_id) {
                    if t.status == TransferStatus::Paused {
                        t.status = TransferStatus::Running;
                        t.updated_at = Utc::now();
                        let _ = self.events.send(VfsEvent::TransferUpdated {
                            task: t.clone(),
                        });
                    }
                }
            }
        }
        changed
    }

    pub fn cancel_task(&self, task_id: &str) -> bool {
        let handle = if let Ok(mut guard) = self.controls.lock() {
            if let Some(ctrl) = guard.get_mut(task_id) {
                ctrl.cancelled.store(true, Ordering::SeqCst);
                ctrl.abort_handle.take()
            } else {
                return false;
            }
        } else {
            return false;
        };
        if let Some(h) = handle {
            h.abort();
        }
        if let Ok(mut live) = self.live_tasks.write() {
            if let Some(t) = live.get_mut(task_id) {
                t.status = TransferStatus::Failed;
                t.stage = TransferStage::Cancelled;
                t.speed_bps = 0;
                t.eta_secs = None;
                t.error = Some("用户取消了传输任务".to_string());
                t.updated_at = Utc::now();
                let snapshot = t.clone();
                let _ = self.events.send(VfsEvent::TransferUpdated {
                    task: snapshot.clone(),
                });
                let store = self.store.clone();
                tokio::spawn(async move {
                    let _ = store.upsert_transfer_task(&snapshot).await;
                });
            }
        }
        true
    }

    fn publish_live_task(
        live_tasks: &Arc<RwLock<HashMap<String, TransferTask>>>,
        events: &broadcast::Sender<VfsEvent>,
        task: &TransferTask,
    ) {
        if let Ok(mut guard) = live_tasks.write() {
            guard.insert(task.id.clone(), task.clone());
        }
        let _ = events.send(VfsEvent::TransferUpdated {
            task: task.clone(),
        });
    }

    /// 兼容旧签名：同步追踪本地文件上传
    pub async fn run_upload_tracked(
        &self,
        mount_id: String,
        provider: Arc<dyn StorageProvider>,
        parent_id: String,
        file_name: String,
        local_path: PathBuf,
        dst_virtual_path: String,
    ) -> VfsResult<VfsNode> {
        self.run_upload_payload_tracked_with_op(
            mount_id,
            provider,
            parent_id,
            file_name,
            UploadPayload::local_file(local_path),
            dst_virtual_path,
            TransferOperatorType::MountWrite,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_upload_tracked_with_op(
        &self,
        mount_id: String,
        provider: Arc<dyn StorageProvider>,
        parent_id: String,
        file_name: String,
        local_path: PathBuf,
        dst_virtual_path: String,
        operator_type: TransferOperatorType,
    ) -> VfsResult<VfsNode> {
        self.run_upload_payload_tracked_with_op(
            mount_id,
            provider,
            parent_id,
            file_name,
            UploadPayload::local_file(local_path),
            dst_virtual_path,
            operator_type,
        )
        .await
    }

    /// 同步执行并追踪统一零落盘载荷上传（支持纯内存直传与原文件流式，并注册到 `controls`/`live_tasks` 可暂停取消）
    #[allow(clippy::too_many_arguments)]
    pub async fn run_upload_payload_tracked_with_op(
        &self,
        mount_id: String,
        provider: Arc<dyn StorageProvider>,
        parent_id: String,
        file_name: String,
        payload: UploadPayload,
        dst_virtual_path: String,
        operator_type: TransferOperatorType,
    ) -> VfsResult<VfsNode> {
        let total_bytes = payload.byte_len().await.unwrap_or(0);
        let source_mode = payload.source_mode();
        let src_path = payload.display_source(&file_name);
        let now = Utc::now();
        let priority = operator_type.default_priority();
        let task_type = match operator_type {
            TransferOperatorType::MountWrite => "mount_write",
            TransferOperatorType::Copy => "copy",
            TransferOperatorType::Backup => "backup",
            TransferOperatorType::Download => "download",
            TransferOperatorType::ManualUpload => "upload",
        }
        .to_string();

        let mut task = TransferTask {
            id: Uuid::new_v4().to_string(),
            task_type,
            mount_id,
            src_path,
            dst_path: dst_virtual_path,
            total_bytes,
            done_bytes: 0,
            status: TransferStatus::Pending,
            error: None,
            operator_type,
            priority,
            stage: TransferStage::Queued,
            source_mode,
            speed_bps: 0,
            eta_secs: None,
            part_index: None,
            part_total: None,
            rapid_uploaded: false,
            created_at: now,
            updated_at: now,
        };
        let task_id = task.id.clone();

        let paused = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        if let Ok(mut map) = self.controls.lock() {
            map.insert(
                task_id.clone(),
                TaskControl {
                    paused: Arc::clone(&paused),
                    cancelled: Arc::clone(&cancelled),
                    abort_handle: None,
                },
            );
        }

        self.store.upsert_transfer_task(&task).await?;
        Self::publish_live_task(&self.live_tasks, &self.events, &task);

        let res = self
            .execute_two_stage_payload(
                &mut task,
                provider,
                &parent_id,
                &file_name,
                payload,
                paused,
                cancelled,
            )
            .await;

        if let Ok(mut map) = self.controls.lock() {
            map.remove(&task_id);
        }

        match res {
            Ok((node, rapid)) => {
                task.done_bytes = node.size.max(task.total_bytes);
                task.total_bytes = task.total_bytes.max(node.size);
                task.status = TransferStatus::Completed;
                task.stage = TransferStage::Completed;
                task.speed_bps = 0;
                task.eta_secs = Some(0);
                task.rapid_uploaded = rapid;
                task.error = None;
                task.updated_at = Utc::now();
                let _ = self.store.upsert_transfer_task(&task).await;
                Self::publish_live_task(&self.live_tasks, &self.events, &task);
                Ok(node)
            }
            Err(err) => {
                let is_cancelled = matches!(err, VfsError::Cancelled(_));
                task.status = TransferStatus::Failed;
                task.stage = if is_cancelled {
                    TransferStage::Cancelled
                } else {
                    TransferStage::Failed
                };
                task.speed_bps = 0;
                task.eta_secs = None;
                task.error = Some(err.to_string());
                task.updated_at = Utc::now();
                let _ = self.store.upsert_transfer_task(&task).await;
                Self::publish_live_task(&self.live_tasks, &self.events, &task);
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_two_stage_payload(
        &self,
        task: &mut TransferTask,
        provider: Arc<dyn StorageProvider>,
        parent_id: &str,
        file_name: &str,
        mut payload: UploadPayload,
        paused: Arc<AtomicBool>,
        cancelled: Arc<AtomicBool>,
    ) -> VfsResult<(VfsNode, bool)> {
        let (tx, rx) = mpsc::channel::<UploadProgressUpdate>(64);
        let ctx = UploadContext::new(
            tx,
            Arc::clone(&self.upload_throttle),
            Arc::clone(&paused),
            Arc::clone(&cancelled),
        );

        let progress_handle = spawn_progress_aggregator(
            task.clone(),
            rx,
            self.store.clone(),
            self.events.clone(),
            Arc::clone(&self.live_tasks),
            Arc::clone(&paused),
        );

        let outcome = async {
            ctx.wait_if_paused().await?;

            // Stage 1: 独立预处理槽位（算哈希与秒传预检，命中即秒级完成，未命中将预计算哈希缓存进 payload 供 Stage 2 复用）
            {
                let _pre_permit = self.acquire_preprocess().await?;
                ctx.wait_if_paused().await?;
                ctx.report_reliable(UploadProgressUpdate {
                    stage: if payload.precomputed_hash().is_some() {
                        TransferStage::RapidCheck
                    } else {
                        TransferStage::Hashing
                    },
                    done_bytes: 0,
                    total_bytes: task.total_bytes,
                    part_index: None,
                    part_total: None,
                })
                .await;

                if let Some(rapid_node) = provider
                    .try_rapid_upload_payload(parent_id, file_name, &mut payload, &ctx)
                    .await?
                {
                    debug!(
                        task_id = %task.id,
                        file = %file_name,
                        "Stage 1 预处理命中秒传，跳过 Stage 2 网络上传池"
                    );
                    return Ok((rapid_node, true));
                }
            }

            // Stage 2: 按来源优先级排队进入真实网络上传槽位
            ctx.report_reliable(UploadProgressUpdate {
                stage: TransferStage::Queued,
                done_bytes: 0,
                total_bytes: task.total_bytes,
                part_index: None,
                part_total: None,
            })
            .await;
            let _proc_permit = Self::acquire_process_slot(&self.process_pool, task.priority).await?;
            ctx.wait_if_paused().await?;
            ctx.report_reliable(UploadProgressUpdate {
                stage: TransferStage::Uploading,
                done_bytes: 0,
                total_bytes: task.total_bytes,
                part_index: None,
                part_total: None,
            })
            .await;

            let node = provider
                .upload_payload(parent_id, file_name, payload, ctx.clone())
                .await?;
            Ok((node, false))
        }
        .await;

        drop(ctx);
        let _ = progress_handle.await;
        outcome
    }

    /// 兼容旧签名：创建并异步调度本地文件上传任务
    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_upload(
        &self,
        mount_id: String,
        provider: Arc<dyn StorageProvider>,
        parent_id: String,
        file_name: String,
        local_path: PathBuf,
        dst_virtual_path: String,
    ) -> VfsResult<TransferTask> {
        self.enqueue_upload_payload_with_op(
            mount_id,
            provider,
            parent_id,
            file_name,
            UploadPayload::local_file(local_path),
            dst_virtual_path,
            TransferOperatorType::ManualUpload,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_upload_with_op(
        &self,
        mount_id: String,
        provider: Arc<dyn StorageProvider>,
        parent_id: String,
        file_name: String,
        local_path: PathBuf,
        dst_virtual_path: String,
        operator_type: TransferOperatorType,
    ) -> VfsResult<TransferTask> {
        self.enqueue_upload_payload_with_op(
            mount_id,
            provider,
            parent_id,
            file_name,
            UploadPayload::local_file(local_path),
            dst_virtual_path,
            operator_type,
            None,
        )
        .await
    }

    /// 异步调度零落盘载荷上传（支持纯内存与原文件流式，实时 64 KiB 进度/速率/ETA 与暂停/取消）
    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_upload_payload_with_op(
        &self,
        mount_id: String,
        provider: Arc<dyn StorageProvider>,
        parent_id: String,
        file_name: String,
        mut payload: UploadPayload,
        dst_virtual_path: String,
        operator_type: TransferOperatorType,
        on_complete: Option<UploadCompleteCallback>,
    ) -> VfsResult<TransferTask> {
        let total_bytes = payload.byte_len().await.unwrap_or(0);
        let source_mode = payload.source_mode();
        let src_path = payload.display_source(&file_name);
        let now = Utc::now();
        let priority = operator_type.default_priority();
        let task_type = match operator_type {
            TransferOperatorType::MountWrite => "mount_write",
            TransferOperatorType::Copy => "copy",
            TransferOperatorType::Backup => "backup",
            TransferOperatorType::Download => "download",
            TransferOperatorType::ManualUpload => "upload",
        }
        .to_string();

        let task = TransferTask {
            id: Uuid::new_v4().to_string(),
            task_type,
            mount_id,
            src_path,
            dst_path: dst_virtual_path,
            total_bytes,
            done_bytes: 0,
            status: TransferStatus::Pending,
            error: None,
            operator_type,
            priority,
            stage: TransferStage::Queued,
            source_mode,
            speed_bps: 0,
            eta_secs: None,
            part_index: None,
            part_total: None,
            rapid_uploaded: false,
            created_at: now,
            updated_at: now,
        };

        self.store.upsert_transfer_task(&task).await?;
        Self::publish_live_task(&self.live_tasks, &self.events, &task);

        let store = self.store.clone();
        let events = self.events.clone();
        let live_tasks = Arc::clone(&self.live_tasks);
        let pre_sem = self
            .preprocess_sem
            .read()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|_| Arc::new(Semaphore::new(2)));
        let proc_pool = Arc::clone(&self.process_pool);
        let upload_throttle = Arc::clone(&self.upload_throttle);
        let controls = Arc::clone(&self.controls);
        let task_id = task.id.clone();
        let paused = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let paused_bg = Arc::clone(&paused);
        let cancelled_bg = Arc::clone(&cancelled);
        let mut bg_task = task.clone();

        let handle = tokio::spawn(async move {
            let (tx, rx) = mpsc::channel::<UploadProgressUpdate>(64);
            let ctx = UploadContext::new(
                tx,
                upload_throttle,
                Arc::clone(&paused_bg),
                Arc::clone(&cancelled_bg),
            );
            let progress_handle = spawn_progress_aggregator(
                bg_task.clone(),
                rx,
                store.clone(),
                events.clone(),
                Arc::clone(&live_tasks),
                Arc::clone(&paused_bg),
            );

            let run_res = async {
                ctx.wait_if_paused().await?;

                // Stage 1: 哈希与秒传预检
                {
                    let _pre = pre_sem
                        .acquire_owned()
                        .await
                        .map_err(|_| VfsError::Internal("预处理池关闭".to_string()))?;
                    ctx.wait_if_paused().await?;
                    ctx.report_reliable(UploadProgressUpdate {
                        stage: if payload.precomputed_hash().is_some() {
                            TransferStage::RapidCheck
                        } else {
                            TransferStage::Hashing
                        },
                        done_bytes: 0,
                        total_bytes: bg_task.total_bytes,
                        part_index: None,
                        part_total: None,
                    })
                    .await;

                    if let Some(rapid) = provider
                        .try_rapid_upload_payload(&parent_id, &file_name, &mut payload, &ctx)
                        .await?
                    {
                        return Ok((rapid, true));
                    }
                }

                // Stage 2: 优先级网络上传
                ctx.report_reliable(UploadProgressUpdate {
                    stage: TransferStage::Queued,
                    done_bytes: 0,
                    total_bytes: bg_task.total_bytes,
                    part_index: None,
                    part_total: None,
                })
                .await;
                let _slot = Self::acquire_process_slot(&proc_pool, bg_task.priority).await?;
                ctx.wait_if_paused().await?;
                ctx.report_reliable(UploadProgressUpdate {
                    stage: TransferStage::Uploading,
                    done_bytes: 0,
                    total_bytes: bg_task.total_bytes,
                    part_index: None,
                    part_total: None,
                })
                .await;

                let node = provider
                    .upload_payload(&parent_id, &file_name, payload, ctx.clone())
                    .await?;
                Ok((node, false))
            }
            .await;

            drop(ctx);
            let _ = progress_handle.await;

            match run_res {
                Ok((node, rapid)) => {
                    bg_task.done_bytes = node.size.max(bg_task.total_bytes);
                    bg_task.total_bytes = bg_task.total_bytes.max(node.size);
                    bg_task.status = TransferStatus::Completed;
                    bg_task.stage = TransferStage::Completed;
                    bg_task.speed_bps = 0;
                    bg_task.eta_secs = Some(0);
                    bg_task.rapid_uploaded = rapid;
                    bg_task.error = None;
                    if let Some(cb) = on_complete {
                        cb(node);
                    }
                }
                Err(err) => {
                    let is_cancelled = matches!(err, VfsError::Cancelled(_));
                    bg_task.status = TransferStatus::Failed;
                    bg_task.stage = if is_cancelled {
                        TransferStage::Cancelled
                    } else {
                        TransferStage::Failed
                    };
                    bg_task.speed_bps = 0;
                    bg_task.eta_secs = None;
                    bg_task.error = Some(err.to_string());
                }
            }

            bg_task.updated_at = Utc::now();
            let _ = store.upsert_transfer_task(&bg_task).await;
            Self::publish_live_task(&live_tasks, &events, &bg_task);
            if let Ok(mut map) = controls.lock() {
                map.remove(&task_id);
            }
        });

        if let Ok(mut map) = self.controls.lock() {
            map.insert(
                task.id.clone(),
                TaskControl {
                    paused,
                    cancelled,
                    abort_handle: Some(handle.abort_handle()),
                },
            );
        }

        Ok(task)
    }

    /// 多线程分片并行下载到本地文件，带 `.cdprogress` sidecar 断点续传与实时速率/ETA/暂停/取消支持
    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_parallel_download(
        &self,
        mount_id: String,
        virtual_path: String,
        provider: Arc<dyn StorageProvider>,
        node: VfsNode,
        local_dest_path: PathBuf,
        max_threads: usize,
        chunk_size_bytes: Option<u64>,
    ) -> VfsResult<TransferTask> {
        if let Some(parent) = local_dest_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let total_bytes = node.size;
        let now = Utc::now();
        let task = TransferTask {
            id: Uuid::new_v4().to_string(),
            task_type: "download".to_string(),
            mount_id,
            src_path: virtual_path,
            dst_path: local_dest_path.display().to_string(),
            total_bytes,
            done_bytes: 0,
            status: TransferStatus::Pending,
            error: None,
            operator_type: TransferOperatorType::Download,
            priority: TransferOperatorType::Download.default_priority(),
            stage: TransferStage::Queued,
            source_mode: TransferSourceMode::LocalStream,
            speed_bps: 0,
            eta_secs: None,
            part_index: None,
            part_total: None,
            rapid_uploaded: false,
            created_at: now,
            updated_at: now,
        };
        self.store.upsert_transfer_task(&task).await?;
        Self::publish_live_task(&self.live_tasks, &self.events, &task);

        let store = self.store.clone();
        let events = self.events.clone();
        let live_tasks = Arc::clone(&self.live_tasks);
        let throttle = Arc::clone(&self.download_throttle);
        let controls = Arc::clone(&self.controls);
        let paused = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let paused_bg = Arc::clone(&paused);
        let cancelled_bg = Arc::clone(&cancelled);
        let task_id = task.id.clone();
        let mut bg_task = task.clone();
        let chunk_size = chunk_size_bytes
            .unwrap_or(DEFAULT_PARALLEL_DOWNLOAD_CHUNK_BYTES)
            .max(64 * 1024);
        let threads = max_threads.clamp(1, 16);

        let handle = tokio::spawn(async move {
            bg_task.status = TransferStatus::Running;
            bg_task.stage = TransferStage::Downloading;
            bg_task.updated_at = Utc::now();
            let _ = store.upsert_transfer_task(&bg_task).await;
            Self::publish_live_task(&live_tasks, &events, &bg_task);

            let res = run_parallel_download_with_sidecar(
                provider,
                &node,
                &local_dest_path,
                threads,
                chunk_size,
                throttle,
                paused_bg,
                cancelled_bg,
                &store,
                &events,
                &live_tasks,
                &mut bg_task,
            )
            .await;

            match res {
                Ok(()) => {
                    bg_task.done_bytes = total_bytes;
                    bg_task.status = TransferStatus::Completed;
                    bg_task.stage = TransferStage::Completed;
                    bg_task.speed_bps = 0;
                    bg_task.eta_secs = Some(0);
                    bg_task.error = None;
                }
                Err(err) => {
                    let is_cancelled = matches!(err, VfsError::Cancelled(_));
                    bg_task.status = TransferStatus::Failed;
                    bg_task.stage = if is_cancelled {
                        TransferStage::Cancelled
                    } else {
                        TransferStage::Failed
                    };
                    bg_task.speed_bps = 0;
                    bg_task.eta_secs = None;
                    bg_task.error = Some(err.to_string());
                }
            }
            bg_task.updated_at = Utc::now();
            let _ = store.upsert_transfer_task(&bg_task).await;
            Self::publish_live_task(&live_tasks, &events, &bg_task);
            if let Ok(mut map) = controls.lock() {
                map.remove(&task_id);
            }
        });

        if let Ok(mut map) = self.controls.lock() {
            map.insert(
                task.id.clone(),
                TaskControl {
                    paused,
                    cancelled,
                    abort_handle: Some(handle.abort_handle()),
                },
            );
        }

        Ok(task)
    }

    /// 跨云复制 `CopySpool`：先从源网盘流式落盘到本地临时文件（仅下载一次），再走两阶段管线上传到目标网盘，完成后清理临时文件
    #[allow(clippy::too_many_arguments)]
    pub async fn run_cross_cloud_copy_with_spool(
        &self,
        src_provider: Arc<dyn StorageProvider>,
        src_node: VfsNode,
        dst_mount_id: String,
        dst_provider: Arc<dyn StorageProvider>,
        dst_parent_id: String,
        dst_file_name: String,
        dst_virtual_path: String,
    ) -> VfsResult<VfsNode> {
        tokio::fs::create_dir_all(&self.spool_dir).await?;
        let spool_path = self.spool_dir.join(format!("copy_{}.tmp", Uuid::new_v4()));

        let download_res = async {
            let mut file = tokio::fs::File::create(&spool_path).await?;
            if src_node.size > 0 {
                let mut stream = src_provider.read_range(&src_node.id, 0, src_node.size).await?;
                while let Some(chunk) = stream.next().await {
                    let bytes = chunk?;
                    self.download_throttle.consume(bytes.len() as u64).await;
                    file.write_all(&bytes).await?;
                }
                file.flush().await?;
            }
            Ok::<(), VfsError>(())
        }
        .await;

        if let Err(err) = download_res {
            let _ = tokio::fs::remove_file(&spool_path).await;
            return Err(err);
        }

        info!(
            src = %src_node.name,
            dst = %dst_virtual_path,
            size = src_node.size,
            "跨云 CopySpool 源文件已单次落盘，开始向目标云盘执行两阶段上传"
        );
        let upload_res = self
            .run_upload_tracked_with_op(
                dst_mount_id,
                dst_provider,
                dst_parent_id,
                dst_file_name,
                spool_path.clone(),
                dst_virtual_path,
                TransferOperatorType::Copy,
            )
            .await;

        let _ = tokio::fs::remove_file(&spool_path).await;
        upload_res
    }
}

/// 聚合 64 KiB 级进度事件：实时计算 EWMA 速率/ETA、按 150ms 推送事件、按 ≥2s 或阶段切换低频落盘 SQLite
fn spawn_progress_aggregator(
    mut task: TransferTask,
    mut rx: mpsc::Receiver<UploadProgressUpdate>,
    store: MetadataStore,
    events: broadcast::Sender<VfsEvent>,
    live_tasks: Arc<RwLock<HashMap<String, TransferTask>>>,
    paused: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut speed_est = SpeedEstimator::new(0);
        let mut last_emit = Instant::now() - EVENT_EMIT_INTERVAL;
        let mut last_persist = Instant::now() - DB_PERSIST_INTERVAL;

        while let Some(update) = rx.recv().await {
            let stage_changed = task.stage != update.stage;
            if stage_changed {
                speed_est.reset(update.done_bytes);
            }

            let is_paused = paused.load(Ordering::SeqCst);
            task.status = if is_paused {
                TransferStatus::Paused
            } else if update.stage == TransferStage::Queued {
                TransferStatus::Pending
            } else {
                TransferStatus::Running
            };
            task.stage = update.stage;
            task.done_bytes = update.done_bytes;
            if update.total_bytes > 0 {
                task.total_bytes = update.total_bytes;
            }
            if update.part_index.is_some() {
                task.part_index = update.part_index;
            }
            if update.part_total.is_some() {
                task.part_total = update.part_total;
            }

            if is_paused || matches!(update.stage, TransferStage::Queued | TransferStage::RapidCheck) {
                task.speed_bps = 0;
                task.eta_secs = None;
            } else {
                let (spd, eta) = speed_est.update(task.done_bytes, task.total_bytes);
                task.speed_bps = spd;
                task.eta_secs = eta;
            }
            task.updated_at = Utc::now();

            let now = Instant::now();
            let done_hit = task.total_bytes > 0 && task.done_bytes >= task.total_bytes;
            if stage_changed || done_hit || now.duration_since(last_emit) >= EVENT_EMIT_INTERVAL {
                last_emit = now;
                UploadQueue::publish_live_task(&live_tasks, &events, &task);
            }
            if stage_changed || done_hit || now.duration_since(last_persist) >= DB_PERSIST_INTERVAL {
                last_persist = now;
                let _ = store.upsert_transfer_task(&task).await;
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_parallel_download_with_sidecar(
    provider: Arc<dyn StorageProvider>,
    node: &VfsNode,
    dest_path: &Path,
    max_threads: usize,
    chunk_size: u64,
    throttle: Arc<BandwidthThrottle>,
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    store: &MetadataStore,
    events: &broadcast::Sender<VfsEvent>,
    live_tasks: &Arc<RwLock<HashMap<String, TransferTask>>>,
    task: &mut TransferTask,
) -> VfsResult<()> {
    let total = node.size;
    if total == 0 {
        tokio::fs::File::create(dest_path).await?;
        return Ok(());
    }

    let sidecar_path = PathBuf::from(format!("{}.cdprogress", dest_path.display()));
    let num_chunks = total.div_ceil(chunk_size);
    let mut completed_set: HashSet<u64> = HashSet::new();

    // 若目标文件与 sidecar 均存在且元信息一致，自动断点续传跳过已完成分片
    if dest_path.exists() && sidecar_path.exists() {
        if let Ok(raw) = tokio::fs::read_to_string(&sidecar_path).await {
            if let Ok(prev) = serde_json::from_str::<ParallelProgressSidecar>(&raw) {
                if prev.file_size == total && prev.chunk_size == chunk_size {
                    for c in prev.completed_chunks {
                        if c < num_chunks {
                            completed_set.insert(c);
                        }
                    }
                    info!(
                        dest = %dest_path.display(),
                        resumed_chunks = completed_set.len(),
                        total_chunks = num_chunks,
                        "检测到并行下载断点记录，跳过已完成分片继续下载"
                    );
                }
            }
        }
    }

    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dest_path)
        .await?;
    file.set_len(total).await?;
    drop(file);

    let initial_done: u64 = completed_set
        .iter()
        .map(|&idx| {
            let start = idx * chunk_size;
            let end = (start + chunk_size).min(total);
            end - start
        })
        .sum();
    let done_bytes = Arc::new(AtomicU64::new(initial_done));
    let completed = Arc::new(Mutex::new(completed_set));
    let speed_est = Arc::new(Mutex::new(SpeedEstimator::new(initial_done)));
    let sem = Arc::new(Semaphore::new(max_threads));
    let pending: Vec<u64> = {
        let guard = completed
            .lock()
            .map_err(|_| VfsError::Internal("completed 锁中毒".to_string()))?;
        (0..num_chunks).filter(|idx| !guard.contains(idx)).collect()
    };

    let mut handles = Vec::with_capacity(pending.len());
    for chunk_idx in pending {
        let permit = sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| VfsError::Internal("下载并发信号量已关闭".to_string()))?;
        let provider = Arc::clone(&provider);
        let node_id = node.id.clone();
        let dest = dest_path.to_path_buf();
        let sidecar = sidecar_path.clone();
        let throttle = Arc::clone(&throttle);
        let paused = Arc::clone(&paused);
        let cancelled = Arc::clone(&cancelled);
        let done_bytes = Arc::clone(&done_bytes);
        let completed = Arc::clone(&completed);
        let speed_est = Arc::clone(&speed_est);
        let store = store.clone();
        let events = events.clone();
        let live_tasks = Arc::clone(live_tasks);
        let mut task_snap = task.clone();

        handles.push(tokio::spawn(async move {
            let _permit = permit;
            while paused.load(Ordering::SeqCst) {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(VfsError::Cancelled("并行下载任务已取消".to_string()));
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if cancelled.load(Ordering::SeqCst) {
                return Err(VfsError::Cancelled("并行下载任务已取消".to_string()));
            }

            let start = chunk_idx * chunk_size;
            let end = (start + chunk_size).min(total);
            let mut stream = provider.read_range(&node_id, start, end).await?;
            let mut buf = Vec::with_capacity((end - start) as usize);
            let mut last_emit = Instant::now();
            while let Some(part) = stream.next().await {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(VfsError::Cancelled("并行下载任务已取消".to_string()));
                }
                while paused.load(Ordering::SeqCst) {
                    if cancelled.load(Ordering::SeqCst) {
                        return Err(VfsError::Cancelled("并行下载任务已取消".to_string()));
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                let bytes = part?;
                let len = bytes.len() as u64;
                throttle.consume(len).await;
                buf.extend_from_slice(&bytes);

                let cur = done_bytes.fetch_add(len, Ordering::SeqCst) + len;
                if last_emit.elapsed() >= EVENT_EMIT_INTERVAL {
                    last_emit = Instant::now();
                    let (spd, eta) = speed_est
                        .lock()
                        .map(|mut est| est.update(cur.min(total), total))
                        .unwrap_or((0, None));
                    task_snap.done_bytes = cur.min(total);
                    task_snap.stage = TransferStage::Downloading;
                    task_snap.speed_bps = spd;
                    task_snap.eta_secs = eta;
                    task_snap.part_index = Some((chunk_idx + 1) as u32);
                    task_snap.part_total = Some(num_chunks as u32);
                    task_snap.updated_at = Utc::now();
                    UploadQueue::publish_live_task(&live_tasks, &events, &task_snap);
                }
            }
            if buf.len() as u64 != end - start {
                return Err(VfsError::Provider(format!(
                    "并行下载分片 {chunk_idx} 长度不匹配 (expected={}, got={})",
                    end - start,
                    buf.len()
                )));
            }

            let mut out = tokio::fs::OpenOptions::new().write(true).open(&dest).await?;
            out.seek(SeekFrom::Start(start)).await?;
            out.write_all(&buf).await?;
            out.flush().await?;

            let sidecar_json = {
                let mut guard = completed
                    .lock()
                    .map_err(|_| VfsError::Internal("completed 锁中毒".to_string()))?;
                guard.insert(chunk_idx);
                let mut sorted: Vec<u64> = guard.iter().copied().collect();
                sorted.sort_unstable();
                serde_json::to_string(&ParallelProgressSidecar {
                    file_size: total,
                    chunk_size,
                    num_chunks,
                    completed_chunks: sorted,
                })?
            };
            if let Err(err) = tokio::fs::write(&sidecar, sidecar_json).await {
                warn!(sidecar = %sidecar.display(), "刷新并行下载断点文件失败: {err}");
            }

            let cur = done_bytes.load(Ordering::SeqCst).min(total);
            let (spd, eta) = speed_est
                .lock()
                .map(|mut est| est.update(cur, total))
                .unwrap_or((0, None));
            task_snap.done_bytes = cur;
            task_snap.stage = TransferStage::Downloading;
            task_snap.speed_bps = spd;
            task_snap.eta_secs = eta;
            task_snap.part_index = Some((chunk_idx + 1) as u32);
            task_snap.part_total = Some(num_chunks as u32);
            task_snap.updated_at = Utc::now();
            let _ = store.upsert_transfer_task(&task_snap).await;
            UploadQueue::publish_live_task(&live_tasks, &events, &task_snap);
            Ok::<(), VfsError>(())
        }));
    }

    for h in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(join_err) => {
                return Err(VfsError::Internal(format!("并行下载协程异常: {join_err}")))
            }
        }
    }

    task.done_bytes = total;
    let _ = tokio::fs::remove_file(&sidecar_path).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DownloadTarget, ListOptions, NodeKind};
    use crate::provider::ByteStream;
    use async_trait::async_trait;
    use bytes::Bytes;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::AtomicUsize;

    struct TwoStageMockProvider {
        rapid_files: HashSet<String>,
        slow_upload_ms: u64,
        payload: Bytes,
        range_calls: AtomicUsize,
        fail_chunk_once: AtomicBool,
    }

    #[async_trait]
    impl StorageProvider for TwoStageMockProvider {
        fn provider_type(&self) -> &'static str {
            "mock_two_stage"
        }

        async fn list_dir(&self, _dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            Ok(Vec::new())
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            Ok(VfsNode {
                id: node_id.to_string(),
                parent_id: "0".to_string(),
                name: "movie.bin".to_string(),
                kind: NodeKind::File,
                size: self.payload.len() as u64,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            })
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("mock".into()))
        }

        async fn read_range(&self, _node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
            self.range_calls.fetch_add(1, Ordering::SeqCst);
            // 模拟第 2 个分片首次失败以验证断点续传
            if start >= 64 * 1024 && self.fail_chunk_once.swap(false, Ordering::SeqCst) {
                return Err(VfsError::Provider("simulated mid-download error".into()));
            }
            let slice = self.payload.slice(start as usize..end as usize);
            Ok(Box::pin(futures_util::stream::once(async move { Ok(slice) })))
        }

        async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn delete(&self, _node_id: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn try_rapid_upload(
            &self,
            parent_id: &str,
            file_name: &str,
            local_path: &Path,
        ) -> VfsResult<Option<VfsNode>> {
            if self.rapid_files.contains(file_name) {
                let size = tokio::fs::metadata(local_path).await?.len();
                return Ok(Some(VfsNode {
                    id: format!("rapid_{file_name}"),
                    parent_id: parent_id.to_string(),
                    name: file_name.to_string(),
                    kind: NodeKind::File,
                    size,
                    modified_at: Some(Utc::now()),
                    hash: None,
                    extra: HashMap::new(),
                }));
            }
            Ok(None)
        }

        async fn upload_file(
            &self,
            parent_id: &str,
            file_name: &str,
            local_path: &Path,
            progress_tx: mpsc::Sender<u64>,
        ) -> VfsResult<VfsNode> {
            tokio::time::sleep(Duration::from_millis(self.slow_upload_ms)).await;
            let size = tokio::fs::metadata(local_path).await?.len();
            let _ = progress_tx.send(size).await;
            Ok(VfsNode {
                id: format!("slow_{file_name}"),
                parent_id: parent_id.to_string(),
                name: file_name.to_string(),
                kind: NodeKind::File,
                size,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            })
        }
    }

    #[tokio::test]
    async fn rapid_upload_bypasses_blocked_stage2_and_parallel_download_resumes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = MetadataStore::open_in_memory().await.expect("db");
        let (tx, _rx) = broadcast::channel(64);
        let queue = Arc::new(UploadQueue::new(
            store,
            tx,
            BandwidthThrottle::new(0),
            BandwidthThrottle::new(0),
            tmp.path().join("spool"),
        ));
        // 仅允许 1 个 Stage 2 网络上传并发，但预处理池允许 2 个
        queue.apply_concurrency(2, 1);

        let raw: Vec<u8> = (0..(192 * 1024_usize)).map(|i| (i % 251) as u8).collect();
        let mut rapid_set = HashSet::new();
        rapid_set.insert("instant.bin".to_string());
        let provider = Arc::new(TwoStageMockProvider {
            rapid_files: rapid_set,
            slow_upload_ms: 400,
            payload: Bytes::from(raw.clone()),
            range_calls: AtomicUsize::new(0),
            fail_chunk_once: AtomicBool::new(true),
        });

        let slow_file = tmp.path().join("slow.bin");
        let rapid_file = tmp.path().join("instant.bin");
        tokio::fs::write(&slow_file, b"slow-data").await.expect("w1");
        tokio::fs::write(&rapid_file, b"fast-data").await.expect("w2");

        // 先占满唯一的 Stage 2 上传槽位（耗时 400ms）
        let q1 = Arc::clone(&queue);
        let p1 = provider.clone();
        let slow_handle = tokio::spawn(async move {
            q1.run_upload_tracked_with_op(
                "m1".into(),
                p1,
                "0".into(),
                "slow.bin".into(),
                slow_file,
                "/slow.bin".into(),
                TransferOperatorType::ManualUpload,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 此时提交可秒传文件，应在 Stage 1 立即完成（<< 400ms），不被 Stage 2 阻塞
        let start = std::time::Instant::now();
        let rapid_node = queue
            .run_upload_tracked_with_op(
                "m1".into(),
                provider.clone(),
                "0".into(),
                "instant.bin".into(),
                rapid_file,
                "/instant.bin".into(),
                TransferOperatorType::MountWrite,
            )
            .await
            .expect("rapid upload");
        assert_eq!(rapid_node.id, "rapid_instant.bin");
        assert!(
            start.elapsed() < Duration::from_millis(250),
            "秒传任务不应被 Stage 2 慢上传阻塞，耗时={:?}",
            start.elapsed()
        );
        slow_handle.await.expect("join").expect("slow ok");

        // 并行下载断点续传：3 个 64KiB 分片，首次第 2 片失败留下 sidecar，第二次仅重拉缺失分片且 SHA-256 一致
        let dest = tmp.path().join("out_movie.bin");
        let node = provider.stat("f1").await.expect("stat");
        let t1 = queue
            .enqueue_parallel_download(
                "m1".into(),
                "/movie.bin".into(),
                provider.clone(),
                node.clone(),
                dest.clone(),
                2,
                Some(64 * 1024),
            )
            .await
            .expect("dl1");
        for _ in 0..100 {
            let tasks = queue.list_tasks().await.expect("list");
            if tasks
                .iter()
                .any(|t| t.id == t1.id && t.status == TransferStatus::Failed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let calls_after_fail = provider.range_calls.load(Ordering::SeqCst);

        let t2 = queue
            .enqueue_parallel_download(
                "m1".into(),
                "/movie.bin".into(),
                provider.clone(),
                node,
                dest.clone(),
                2,
                Some(64 * 1024),
            )
            .await
            .expect("dl2");
        for _ in 0..100 {
            let tasks = queue.list_tasks().await.expect("list");
            if tasks
                .iter()
                .any(|t| t.id == t2.id && t.status == TransferStatus::Completed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let calls_after_resume = provider.range_calls.load(Ordering::SeqCst);
        assert!(
            calls_after_resume - calls_after_fail < 3,
            "断点续传应跳过已完成分片，实际新增拉取次数={}",
            calls_after_resume - calls_after_fail
        );
        let downloaded = tokio::fs::read(&dest).await.expect("read out");
        assert_eq!(Sha256::digest(&downloaded), Sha256::digest(&raw));
    }
}
