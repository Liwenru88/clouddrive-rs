use std::path::PathBuf;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use bytes::{Bytes, BytesMut};
use chrono::Utc;
use http_body_util::BodyExt;
use mount::{BackendProbe, CreateOsMountRequest, LanNfsStatus, MountBackendKind, OsMountSession};
use provider_quark::{QuarkQrPollReply, QuarkQrSessionReply};
use serde::{Deserialize, Serialize};
use serde_json::json;
use vfs_core::{
    ActivePrefetchHint, BatchUploadSummary, CachePurgeReport, CachePurgeScope, CreateMountRequest,
    CredentialSummary, EffectiveFolderCacheRule, ExtensionFilterMode, FinderQuickActionStatus,
    FinderUploadMode, FolderCacheRule, FolderTtlRule, ListOptions, MountConfig, PrefetchHintReply,
    PrefetchHintRequest, ProviderHealth, RuntimeStatus, StartWarmupRequest,
    SystemPerformanceSettings, TransferOperatorType, TransferTask, UpdateMountRequest,
    UploadPayload, UpsertWarmupProfileRequest, VfsError, VfsEvent, VfsNode, WarmupJobSnapshot,
    WarmupProfile,
};

use crate::finder_action;
use crate::state::{ApiError, GatewayState};

#[derive(Debug, Serialize)]
struct StatusEnvelope {
    #[serde(flatten)]
    runtime: RuntimeStatus,
    mount_backends: Vec<MountBackendKind>,
}

#[derive(Debug, Deserialize)]
struct FsQuery {
    mount_id: String,
    #[serde(default = "default_root_path")]
    path: String,
    #[serde(default)]
    refresh: bool,
}

fn default_root_path() -> String {
    "/".to_string()
}

#[derive(Debug, Deserialize)]
struct MkdirBody {
    mount_id: String,
    path: String,
}

#[derive(Debug, Deserialize)]
struct RenameBody {
    mount_id: String,
    path: String,
    new_name: String,
}

#[derive(Debug, Deserialize)]
struct UploadLocalBody {
    mount_id: String,
    parent_path: String,
    file_name: String,
    local_path: String,
}

#[derive(Debug, Deserialize)]
struct UploadPathsBody {
    mount_id: String,
    #[serde(default = "default_root_path")]
    parent_path: String,
    local_paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct UploadStreamQuery {
    mount_id: String,
    #[serde(default = "default_root_path")]
    parent_path: String,
    file_name: String,
}

#[derive(Debug, Deserialize)]
struct FinderIntakeBody {
    local_paths: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct OpenConsoleBody {
    route: Option<String>,
}

#[derive(Debug, Serialize)]
struct FinderIntakeReply {
    mode: FinderUploadMode,
    message: String,
    summary: Option<BatchUploadSummary>,
}

#[derive(Debug, Deserialize)]
struct MountFilterQuery {
    mount_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FolderTargetQuery {
    mount_id: String,
    folder_path: String,
}

#[derive(Debug, Deserialize)]
struct UpsertFolderCacheRuleBody {
    mount_id: String,
    folder_path: String,
    enabled: bool,
    #[serde(default)]
    min_file_size_bytes: u64,
    #[serde(default)]
    max_file_size_bytes: u64,
    #[serde(default)]
    extension_filter_mode: ExtensionFilterMode,
    #[serde(default)]
    extensions: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct UpsertFolderTtlBody {
    mount_id: String,
    folder_path: String,
    dir_cache_ttl_secs: u64,
}

#[derive(Debug, Deserialize)]
struct ExpireMetaBody {
    mount_id: String,
    folder_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DownloadLocalBody {
    mount_id: String,
    virtual_path: String,
    local_dest_path: String,
}

#[derive(Debug, Deserialize)]
struct CopyBetweenBody {
    src_mount_id: String,
    src_path: String,
    dst_mount_id: String,
    dst_parent_path: String,
    dst_file_name: Option<String>,
}

/// 构建 `/api/v1` 管理与文件操作路由
pub fn api_router() -> Router<GatewayState> {
    Router::new()
        .route("/status", get(get_status))
        .route(
            "/settings/performance",
            get(get_performance_settings).put(update_performance_settings),
        )
        .route("/mounts", get(list_mounts).post(create_mount))
        .route("/mounts/{id}", get(get_mount).patch(update_mount).delete(delete_mount))
        .route("/mounts/{id}/health", post(check_mount_health))
        .route("/providers/quark/qr-login", post(start_quark_qr_login))
        .route(
            "/providers/quark/qr-login/{session_id}",
            get(poll_quark_qr_login),
        )
        .route("/fs/list", get(list_dir))
        .route("/fs/stat", get(stat_node))
        .route("/fs/mkdir", post(create_dir))
        .route("/fs/rename", post(rename_node))
        .route("/fs", delete(delete_node))
        .route("/fs/upload-local", post(upload_local_file))
        .route("/transfers", get(list_transfers))
        .route("/transfers/upload-paths", post(upload_local_paths))
        .route("/transfers/upload-stream", post(upload_stream_file))
        .route("/transfers/download-local", post(download_local_file))
        .route("/transfers/copy-between", post(copy_between_mounts))
        .route("/transfers/{id}/pause", post(pause_transfer))
        .route("/transfers/{id}/resume", post(resume_transfer))
        .route("/transfers/{id}/cancel", post(cancel_transfer))
        .route(
            "/integrations/finder-quick-action",
            get(get_finder_quick_action).delete(uninstall_finder_quick_action),
        )
        .route(
            "/integrations/finder-quick-action/install",
            post(install_finder_quick_action),
        )
        .route("/integrations/finder-intake", post(finder_intake))
        .route("/runtime/open-console", post(open_console))
        .route("/credentials", get(list_credentials))
        .route("/cache/purge", post(purge_cache))
        .route(
            "/cache/warmup/profiles",
            get(list_warmup_profiles).put(upsert_warmup_profile),
        )
        .route("/cache/warmup/profiles/{id}", delete(delete_warmup_profile))
        .route("/cache/warmup/run", post(start_warmup))
        .route("/cache/warmup/jobs", get(list_warmup_jobs))
        .route("/cache/warmup/jobs/{id}/pause", post(pause_warmup_job))
        .route("/cache/warmup/jobs/{id}/resume", post(resume_warmup_job))
        .route("/cache/warmup/jobs/{id}/cancel", post(cancel_warmup_job))
        .route(
            "/cache/folder-rules",
            get(list_folder_cache_rules)
                .put(upsert_folder_cache_rule)
                .delete(delete_folder_cache_rule),
        )
        .route(
            "/cache/folder-rules/effective",
            get(get_effective_folder_cache_rule),
        )
        .route(
            "/meta/folder-ttl",
            get(list_folder_ttl_rules)
                .put(upsert_folder_ttl_rule)
                .delete(delete_folder_ttl_rule),
        )
        .route("/meta/expire", post(expire_meta_cache))
        .route("/meta/vacuum", post(vacuum_meta_db))
        .route(
            "/prefetch",
            get(list_prefetch_hints).post(submit_prefetch_hint),
        )
        .route("/prefetch/{hint_id}", delete(cancel_prefetch_hint))
        .route("/os-mounts/backends", get(probe_os_mount_backends))
        .route("/os-mounts/lan-nfs", get(get_lan_nfs_status))
        .route("/os-mounts", get(list_os_mounts).post(create_os_mount))
        .route("/os-mounts/{id}", delete(delete_os_mount))
        .route("/events", get(ws_events))
}

async fn get_status(State(state): State<GatewayState>) -> Result<Json<StatusEnvelope>, ApiError> {
    let runtime = state.engine.status().await?;
    Ok(Json(StatusEnvelope {
        runtime,
        mount_backends: mount::available_backends(),
    }))
}

async fn list_mounts(State(state): State<GatewayState>) -> Result<Json<Vec<MountConfig>>, ApiError> {
    Ok(Json(state.engine.list_mounts_sanitized().await?))
}

async fn get_mount(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Result<Json<MountConfig>, ApiError> {
    Ok(Json(state.engine.get_mount_sanitized(&id).await?))
}

async fn create_mount(
    State(state): State<GatewayState>,
    Json(req): Json<CreateMountRequest>,
) -> Result<Json<MountConfig>, ApiError> {
    Ok(Json(state.engine.create_mount(req).await?.sanitized()))
}

async fn update_mount(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateMountRequest>,
) -> Result<Json<MountConfig>, ApiError> {
    Ok(Json(state.engine.update_mount(&id, req).await?.sanitized()))
}

async fn delete_mount(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.engine.delete_mount(&id).await?;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

async fn check_mount_health(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Result<Json<ProviderHealth>, ApiError> {
    Ok(Json(state.engine.check_mount_health(&id).await?))
}

async fn start_quark_qr_login(
    State(state): State<GatewayState>,
) -> Result<Json<QuarkQrSessionReply>, ApiError> {
    Ok(Json(state.quark_qr.start_session().await?))
}

async fn poll_quark_qr_login(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
) -> Result<Json<QuarkQrPollReply>, ApiError> {
    Ok(Json(state.quark_qr.poll_session(&session_id).await?))
}

async fn list_dir(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> Result<Json<Vec<VfsNode>>, ApiError> {
    let opts = ListOptions {
        force_refresh: query.refresh,
        ..ListOptions::default()
    };
    let nodes = state
        .engine
        .list_dir(&query.mount_id, &query.path, &opts)
        .await?;
    Ok(Json(nodes))
}

async fn stat_node(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> Result<Json<VfsNode>, ApiError> {
    let node = state.engine.stat(&query.mount_id, &query.path).await?;
    Ok(Json(node))
}

async fn create_dir(
    State(state): State<GatewayState>,
    Json(body): Json<MkdirBody>,
) -> Result<Json<VfsNode>, ApiError> {
    let created = state.engine.create_dir(&body.mount_id, &body.path).await?;
    Ok(Json(created))
}

async fn rename_node(
    State(state): State<GatewayState>,
    Json(body): Json<RenameBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .engine
        .rename(&body.mount_id, &body.path, &body.new_name)
        .await?;
    Ok(Json(json!({ "ok": true })))
}

async fn delete_node(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.engine.delete(&query.mount_id, &query.path).await?;
    Ok(Json(json!({ "deleted": true })))
}

async fn upload_local_file(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<UploadLocalBody>,
) -> Result<Json<TransferTask>, ApiError> {
    finder_action::verify_local_request(&state.local_token, &headers)?;
    let task = state
        .engine
        .enqueue_upload(
            &body.mount_id,
            &body.parent_path,
            body.file_name,
            PathBuf::from(body.local_path),
        )
        .await?;
    Ok(Json(task))
}

async fn upload_local_paths(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<UploadPathsBody>,
) -> Result<Json<BatchUploadSummary>, ApiError> {
    finder_action::verify_local_request(&state.local_token, &headers)?;
    let paths: Vec<PathBuf> = body.local_paths.into_iter().map(PathBuf::from).collect();
    let summary = state
        .engine
        .enqueue_upload_paths(&body.mount_id, &body.parent_path, paths)
        .await?;
    Ok(Json(summary))
}

/// Web 无头模式单文件内存流式直传接口（严格按 `mount_upload_max_file_bytes` 限制内存峰值，超限即返回 HTTP 413）
async fn upload_stream_file(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Query(query): Query<UploadStreamQuery>,
    mut body: Body,
) -> Result<Json<TransferTask>, ApiError> {
    let file_name = query.file_name.trim().to_string();
    if file_name.is_empty() || file_name.contains('/') || file_name.contains('\\') {
        return Err(ApiError(VfsError::InvalidPath(format!(
            "非法上传文件名: {file_name}"
        ))));
    }
    let perf = state.engine.get_performance_settings().await;
    let max_bytes = perf.mount_upload_max_file_bytes.max(1024 * 1024);

    if let Some(cl) = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    {
        if cl > max_bytes {
            return Err(ApiError(VfsError::PayloadTooLarge {
                file_name,
                observed_bytes: cl,
                limit_bytes: max_bytes,
                reason: format!(
                    "浏览器上传超过单文件内存上限（{} MiB），请使用桌面端原生拖放或访达右键流式上传",
                    max_bytes / (1024 * 1024)
                ),
            }));
        }
    }

    let mut buf = BytesMut::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|e| ApiError(VfsError::Internal(format!("读取上传流失败: {e}"))))?;
        if let Ok(data) = frame.into_data() {
            let next_len = (buf.len() as u64).saturating_add(data.len() as u64);
            if next_len > max_bytes {
                return Err(ApiError(VfsError::PayloadTooLarge {
                    file_name,
                    observed_bytes: next_len,
                    limit_bytes: max_bytes,
                    reason: format!(
                        "浏览器上传超过单文件内存上限（{} MiB），请使用桌面端原生拖放或访达右键流式上传",
                        max_bytes / (1024 * 1024)
                    ),
                }));
            }
            buf.extend_from_slice(&data);
        }
    }

    let bytes: Bytes = buf.freeze();
    let task = state
        .engine
        .enqueue_upload_payload(
            &query.mount_id,
            &query.parent_path,
            file_name,
            UploadPayload::memory(bytes, None, None),
            TransferOperatorType::ManualUpload,
        )
        .await?;
    Ok(Json(task))
}

async fn get_finder_quick_action(
    State(state): State<GatewayState>,
) -> Json<FinderQuickActionStatus> {
    let perf = state.engine.get_performance_settings().await;
    Json(finder_action::get_quick_action_status(&perf))
}

async fn install_finder_quick_action(
    State(state): State<GatewayState>,
) -> Result<Json<FinderQuickActionStatus>, ApiError> {
    let perf = state.engine.get_performance_settings().await;
    let st = finder_action::install_quick_action(state.engine.data_dir(), &perf)?;
    Ok(Json(st))
}

async fn uninstall_finder_quick_action(
    State(state): State<GatewayState>,
) -> Result<Json<FinderQuickActionStatus>, ApiError> {
    let perf = state.engine.get_performance_settings().await;
    let st = finder_action::uninstall_quick_action(&perf)?;
    Ok(Json(st))
}

/// 访达右键菜单（Quick Action）专用接收入口：强制校验 `X-SkyDock-Token`（兼容旧 `X-CloudDrive-Token`）防 CSRF
async fn finder_intake(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<FinderIntakeBody>,
) -> Result<Json<FinderIntakeReply>, ApiError> {
    finder_action::verify_local_request(&state.local_token, &headers)?;
    let local_paths: Vec<String> = body
        .local_paths
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if local_paths.is_empty() {
        return Err(ApiError(VfsError::InvalidPath(
            "未接收到任何待上传文件或目录路径".to_string(),
        )));
    }

    let perf = state.engine.get_performance_settings().await;
    match perf.finder_upload_mode {
        FinderUploadMode::AskWindow => {
            state.engine.emit_event(VfsEvent::ExternalUploadRequested {
                local_paths: local_paths.clone(),
            });
            Ok(Json(FinderIntakeReply {
                mode: FinderUploadMode::AskWindow,
                message: format!(
                    "已唤起 SkyDock 窗口，请选择目标云盘目录上传这 {} 个项目",
                    local_paths.len()
                ),
                summary: None,
            }))
        }
        FinderUploadMode::Direct => {
            let mounts = state.engine.list_active_mounts().await;
            let target_mount = perf
                .finder_default_mount_id
                .as_deref()
                .and_then(|id| mounts.iter().find(|m| m.id == id))
                .or_else(|| mounts.first())
                .ok_or_else(|| {
                    ApiError(VfsError::Config(
                        "尚未配置任何已启用的云盘存储源，请先在 SkyDock 中添加夸克网盘"
                            .to_string(),
                    ))
                })?;

            let target_dir = if perf.finder_default_dir.trim().is_empty() {
                "/".to_string()
            } else {
                perf.finder_default_dir.clone()
            };
            let paths: Vec<PathBuf> = local_paths.into_iter().map(PathBuf::from).collect();
            let summary = state
                .engine
                .enqueue_upload_paths(&target_mount.id, &target_dir, paths)
                .await?;
            let msg = format!(
                "已开始零落盘流式上传：{} 个文件 / {} 个目录 → {}:{}",
                summary.accepted_files, summary.created_dirs, target_mount.name, target_dir
            );
            Ok(Json(FinderIntakeReply {
                mode: FinderUploadMode::Direct,
                message: msg,
                summary: Some(summary),
            }))
        }
    }
}

/// 单实例副进程专用唤起接口：强制校验 `X-SkyDock-Token` 与回环 Origin 防 CSRF
async fn open_console(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Option<Json<OpenConsoleBody>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    finder_action::verify_local_request(&state.local_token, &headers)?;
    let route = body.and_then(|Json(b)| b.route);
    state
        .engine
        .emit_event(VfsEvent::OpenConsoleRequested { route });
    Ok(Json(json!({ "ok": true })))
}

async fn list_transfers(
    State(state): State<GatewayState>,
) -> Result<Json<Vec<TransferTask>>, ApiError> {
    Ok(Json(state.engine.list_transfers().await?))
}

async fn list_credentials(
    State(state): State<GatewayState>,
) -> Result<Json<Vec<CredentialSummary>>, ApiError> {
    Ok(Json(state.engine.list_credentials().await?))
}

#[derive(Debug, Deserialize, Default)]
struct PurgeCacheBody {
    #[serde(default)]
    scope: CachePurgeScope,
}

async fn purge_cache(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Result<Json<CachePurgeReport>, ApiError> {
    let parsed: PurgeCacheBody = if body.is_empty() {
        PurgeCacheBody::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let report = state.engine.purge_cache_with_scope(parsed.scope).await?;
    Ok(Json(report))
}

async fn list_warmup_profiles(
    State(state): State<GatewayState>,
) -> Result<Json<Vec<WarmupProfile>>, ApiError> {
    Ok(Json(state.engine.list_warmup_profiles().await?))
}

async fn upsert_warmup_profile(
    State(state): State<GatewayState>,
    Json(req): Json<UpsertWarmupProfileRequest>,
) -> Result<Json<WarmupProfile>, ApiError> {
    Ok(Json(state.engine.upsert_warmup_profile(req).await?))
}

async fn delete_warmup_profile(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let deleted = state.engine.delete_warmup_profile(&id).await?;
    Ok(Json(json!({ "deleted": deleted, "id": id })))
}

async fn start_warmup(
    State(state): State<GatewayState>,
    Json(req): Json<StartWarmupRequest>,
) -> Result<Json<WarmupJobSnapshot>, ApiError> {
    Ok(Json(state.engine.start_warmup(req).await?))
}

async fn list_warmup_jobs(State(state): State<GatewayState>) -> Json<Vec<WarmupJobSnapshot>> {
    Json(state.engine.list_warmup_jobs())
}

async fn pause_warmup_job(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    Json(json!({ "ok": state.engine.pause_warmup_job(&id) }))
}

async fn resume_warmup_job(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    Json(json!({ "ok": state.engine.resume_warmup_job(&id) }))
}

async fn cancel_warmup_job(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    Json(json!({ "ok": state.engine.cancel_warmup_job(&id) }))
}

async fn get_performance_settings(
    State(state): State<GatewayState>,
) -> Json<SystemPerformanceSettings> {
    Json(state.engine.get_performance_settings().await)
}

async fn update_performance_settings(
    State(state): State<GatewayState>,
    Json(settings): Json<SystemPerformanceSettings>,
) -> Result<Json<SystemPerformanceSettings>, ApiError> {
    let saved = state.engine.update_performance_settings(settings).await?;
    let _ = state.mount_manager.sync_lan_nfs_from_settings().await;
    Ok(Json(saved))
}

async fn list_folder_cache_rules(
    State(state): State<GatewayState>,
    Query(q): Query<MountFilterQuery>,
) -> Result<Json<Vec<FolderCacheRule>>, ApiError> {
    Ok(Json(
        state
            .engine
            .list_folder_cache_rules(q.mount_id.as_deref())
            .await?,
    ))
}

async fn upsert_folder_cache_rule(
    State(state): State<GatewayState>,
    Json(body): Json<UpsertFolderCacheRuleBody>,
) -> Result<Json<FolderCacheRule>, ApiError> {
    let saved = state
        .engine
        .upsert_folder_cache_rule(FolderCacheRule {
            mount_id: body.mount_id,
            folder_path: body.folder_path,
            enabled: body.enabled,
            min_file_size_bytes: body.min_file_size_bytes,
            max_file_size_bytes: body.max_file_size_bytes,
            extension_filter_mode: body.extension_filter_mode,
            extensions: body.extensions,
            updated_at: Utc::now(),
        })
        .await?;
    Ok(Json(saved))
}

async fn delete_folder_cache_rule(
    State(state): State<GatewayState>,
    Query(q): Query<FolderTargetQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let deleted = state
        .engine
        .delete_folder_cache_rule(&q.mount_id, &q.folder_path)
        .await?;
    Ok(Json(json!({ "deleted": deleted })))
}

async fn get_effective_folder_cache_rule(
    State(state): State<GatewayState>,
    Query(q): Query<FolderTargetQuery>,
) -> Json<Option<EffectiveFolderCacheRule>> {
    Json(
        state
            .engine
            .resolve_effective_cache_rule(&q.mount_id, &q.folder_path)
            .await,
    )
}

async fn list_folder_ttl_rules(
    State(state): State<GatewayState>,
    Query(q): Query<MountFilterQuery>,
) -> Result<Json<Vec<FolderTtlRule>>, ApiError> {
    Ok(Json(
        state
            .engine
            .list_folder_ttl_rules(q.mount_id.as_deref())
            .await?,
    ))
}

async fn upsert_folder_ttl_rule(
    State(state): State<GatewayState>,
    Json(body): Json<UpsertFolderTtlBody>,
) -> Result<Json<FolderTtlRule>, ApiError> {
    let saved = state
        .engine
        .upsert_folder_ttl_rule(FolderTtlRule {
            mount_id: body.mount_id,
            folder_path: body.folder_path,
            dir_cache_ttl_secs: body.dir_cache_ttl_secs,
            updated_at: Utc::now(),
        })
        .await?;
    Ok(Json(saved))
}

async fn delete_folder_ttl_rule(
    State(state): State<GatewayState>,
    Query(q): Query<FolderTargetQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let deleted = state
        .engine
        .delete_folder_ttl_rule(&q.mount_id, &q.folder_path)
        .await?;
    Ok(Json(json!({ "deleted": deleted })))
}

async fn expire_meta_cache(
    State(state): State<GatewayState>,
    Json(body): Json<ExpireMetaBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .engine
        .expire_meta_cache(&body.mount_id, body.folder_path.as_deref())
        .await?;
    Ok(Json(json!({ "expired": true })))
}

async fn vacuum_meta_db(
    State(state): State<GatewayState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.engine.vacuum_meta_db().await?;
    Ok(Json(json!({ "vacuumed": true })))
}

async fn download_local_file(
    State(state): State<GatewayState>,
    Json(body): Json<DownloadLocalBody>,
) -> Result<Json<TransferTask>, ApiError> {
    let task = state
        .engine
        .enqueue_parallel_download(
            &body.mount_id,
            &body.virtual_path,
            PathBuf::from(body.local_dest_path),
        )
        .await?;
    Ok(Json(task))
}

async fn copy_between_mounts(
    State(state): State<GatewayState>,
    Json(body): Json<CopyBetweenBody>,
) -> Result<Json<VfsNode>, ApiError> {
    let node = state
        .engine
        .copy_between_mounts(
            &body.src_mount_id,
            &body.src_path,
            &body.dst_mount_id,
            &body.dst_parent_path,
            body.dst_file_name,
        )
        .await?;
    Ok(Json(node))
}

async fn pause_transfer(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    Json(json!({ "ok": state.engine.pause_transfer(&id) }))
}

async fn resume_transfer(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    Json(json!({ "ok": state.engine.resume_transfer(&id) }))
}

async fn cancel_transfer(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    Json(json!({ "ok": state.engine.cancel_transfer(&id) }))
}

async fn submit_prefetch_hint(
    State(state): State<GatewayState>,
    Json(body): Json<PrefetchHintRequest>,
) -> Result<Json<PrefetchHintReply>, ApiError> {
    let reply = state
        .engine
        .submit_prefetch_hint(&body.mount_id, &body.path, body.ranges, body.ttl_secs)
        .await?;
    Ok(Json(reply))
}

async fn cancel_prefetch_hint(
    State(state): State<GatewayState>,
    Path(hint_id): Path<String>,
) -> Json<serde_json::Value> {
    Json(json!({ "cancelled": state.engine.cancel_prefetch_hint(&hint_id) }))
}

async fn list_prefetch_hints(State(state): State<GatewayState>) -> Json<Vec<ActivePrefetchHint>> {
    Json(state.engine.list_active_prefetch_hints())
}

async fn probe_os_mount_backends(
    State(state): State<GatewayState>,
) -> Json<Vec<BackendProbe>> {
    Json(state.mount_manager.probe_backends())
}

async fn get_lan_nfs_status(State(state): State<GatewayState>) -> Json<LanNfsStatus> {
    Json(state.mount_manager.lan_nfs_status().await)
}

async fn list_os_mounts(
    State(state): State<GatewayState>,
) -> Result<Json<Vec<OsMountSession>>, ApiError> {
    Ok(Json(state.mount_manager.list_sessions().await?))
}

async fn create_os_mount(
    State(state): State<GatewayState>,
    Json(req): Json<CreateOsMountRequest>,
) -> Result<Json<OsMountSession>, ApiError> {
    Ok(Json(state.mount_manager.mount(req).await?))
}

async fn delete_os_mount(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.mount_manager.unmount(&id).await?;
    Ok(Json(json!({ "unmounted": true, "id": id })))
}

async fn ws_events(
    ws: WebSocketUpgrade,
    State(state): State<GatewayState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_event_socket(socket, state))
}

async fn handle_event_socket(mut socket: WebSocket, state: GatewayState) {
    let mut rx = state.engine.subscribe_events();
    while let Ok(event) = rx.recv().await {
        let Ok(payload) = serde_json::to_string(&event) else {
            continue;
        };
        if socket.send(Message::Text(payload.into())).await.is_err() {
            break;
        }
    }
}
