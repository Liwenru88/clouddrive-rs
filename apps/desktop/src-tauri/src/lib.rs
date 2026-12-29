mod launch_agent;
mod pending_ui;
mod single_instance;
mod tray;
mod window_mgr;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gateway::{build_gateway_router, finder_action, serve_grpc, serve_http, GatewayState};
use mount::{
    BackendProbe, CreateOsMountRequest, LanNfsStatus, LocalMountManager, MountBackendKind,
    OsMountSession,
};
use provider_local::LocalProviderFactory;
use provider_quark::{
    QuarkProviderFactory, QuarkQrLoginManager, QuarkQrPollReply, QuarkQrSessionReply,
};
use provider_webdav::WebDavProviderFactory;
use serde::Serialize;
use tauri::{Emitter, Manager, State, WindowEvent};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use vfs_core::{
    ActivePrefetchHint, BatchUploadSummary, ByteRange, CachePurgeReport, CachePurgeScope,
    CreateMountRequest, EffectiveFolderCacheRule, FinderQuickActionStatus, FolderCacheRule,
    FolderTtlRule, GatewayEndpoints, ListOptions, MountConfig, PrefetchHintReply, ProviderHealth,
    RuntimeStatus, StartWarmupRequest, SystemPerformanceSettings, TransferTask, UpdateMountRequest,
    UpsertWarmupProfileRequest, VfsEngine, VfsEvent, VfsNode, WarmupJobSnapshot, WarmupProfile,
};

use crate::pending_ui::{PendingRejectedNotice, PendingUiBridge, PendingUiSnapshot};
use crate::single_instance::SingleInstanceGuard;

struct DesktopState {
    engine: Arc<VfsEngine>,
    mount_manager: Arc<LocalMountManager>,
    quark_qr: Arc<QuarkQrLoginManager>,
    pending_ui: Arc<PendingUiBridge>,
    microkernel_mode: Arc<AtomicBool>,
    _instance_guard: Option<SingleInstanceGuard>,
}

#[derive(Debug, Serialize)]
struct StatusEnvelope {
    #[serde(flatten)]
    runtime: RuntimeStatus,
    mount_backends: Vec<MountBackendKind>,
}

#[tauri::command]
async fn get_status(state: State<'_, DesktopState>) -> Result<StatusEnvelope, String> {
    let runtime = state.engine.status().await.map_err(|e| e.to_string())?;
    Ok(StatusEnvelope {
        runtime,
        mount_backends: mount::available_backends(),
    })
}

#[tauri::command]
async fn start_quark_qr_login(
    state: State<'_, DesktopState>,
) -> Result<QuarkQrSessionReply, String> {
    state
        .quark_qr
        .start_session()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn poll_quark_qr_login(
    state: State<'_, DesktopState>,
    session_id: String,
) -> Result<QuarkQrPollReply, String> {
    state
        .quark_qr
        .poll_session(&session_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_mounts(state: State<'_, DesktopState>) -> Result<Vec<MountConfig>, String> {
    state
        .engine
        .list_mounts_sanitized()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn create_mount(
    state: State<'_, DesktopState>,
    req: CreateMountRequest,
) -> Result<MountConfig, String> {
    state
        .engine
        .create_mount(req)
        .await
        .map(|m| m.sanitized())
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn update_mount(
    state: State<'_, DesktopState>,
    id: String,
    req: UpdateMountRequest,
) -> Result<MountConfig, String> {
    let updated = state
        .engine
        .update_mount(&id, req)
        .await
        .map(|m| m.sanitized())
        .map_err(|e| e.to_string())?;
    state.pending_ui.clear_mount_alerts(&id);
    Ok(updated)
}

#[tauri::command]
async fn delete_mount(state: State<'_, DesktopState>, id: String) -> Result<(), String> {
    state
        .engine
        .delete_mount(&id)
        .await
        .map_err(|e| e.to_string())?;
    state.pending_ui.clear_mount_alerts(&id);
    Ok(())
}

#[tauri::command]
async fn check_mount_health(
    state: State<'_, DesktopState>,
    id: String,
) -> Result<ProviderHealth, String> {
    let health = state
        .engine
        .check_mount_health(&id)
        .await
        .map_err(|e| e.to_string())?;
    if health.ok {
        state.pending_ui.clear_mount_alerts(&id);
    }
    Ok(health)
}

#[tauri::command]
async fn list_dir(
    state: State<'_, DesktopState>,
    mount_id: String,
    path: String,
    refresh: bool,
) -> Result<Vec<VfsNode>, String> {
    let opts = ListOptions {
        force_refresh: refresh,
        ..ListOptions::default()
    };
    state
        .engine
        .list_dir(&mount_id, &path, &opts)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn create_dir(
    state: State<'_, DesktopState>,
    mount_id: String,
    path: String,
) -> Result<VfsNode, String> {
    state
        .engine
        .create_dir(&mount_id, &path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn delete_node(
    state: State<'_, DesktopState>,
    mount_id: String,
    path: String,
) -> Result<(), String> {
    state
        .engine
        .delete(&mount_id, &path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn rename_node(
    state: State<'_, DesktopState>,
    mount_id: String,
    path: String,
    new_name: String,
) -> Result<(), String> {
    state
        .engine
        .rename(&mount_id, &path, &new_name)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn copy_between_mounts(
    state: State<'_, DesktopState>,
    src_mount_id: String,
    src_path: String,
    dst_mount_id: String,
    dst_parent_path: String,
    dst_file_name: Option<String>,
) -> Result<VfsNode, String> {
    state
        .engine
        .copy_between_mounts(
            &src_mount_id,
            &src_path,
            &dst_mount_id,
            &dst_parent_path,
            dst_file_name,
        )
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_effective_folder_cache_rule(
    state: State<'_, DesktopState>,
    mount_id: String,
    folder_path: String,
) -> Result<Option<EffectiveFolderCacheRule>, String> {
    Ok(state
        .engine
        .resolve_effective_cache_rule(&mount_id, &folder_path)
        .await)
}

#[tauri::command]
async fn submit_prefetch_hint(
    state: State<'_, DesktopState>,
    mount_id: String,
    path: String,
    ranges: Vec<ByteRange>,
    ttl_secs: u64,
) -> Result<PrefetchHintReply, String> {
    state
        .engine
        .submit_prefetch_hint(&mount_id, &path, ranges, ttl_secs)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_default_downloads_dir() -> Result<String, String> {
    if let Ok(home) = std::env::var("HOME") {
        let dl = PathBuf::from(&home).join("Downloads");
        if dl.exists() {
            return Ok(dl.to_string_lossy().to_string());
        }
        return Ok(home);
    }
    Ok("/tmp".to_string())
}

#[tauri::command]
async fn list_transfers(state: State<'_, DesktopState>) -> Result<Vec<TransferTask>, String> {
    state
        .engine
        .list_transfers()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn purge_cache(
    state: State<'_, DesktopState>,
    scope: Option<CachePurgeScope>,
) -> Result<CachePurgeReport, String> {
    state
        .engine
        .purge_cache_with_scope(scope.unwrap_or(CachePurgeScope::All))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_warmup_profiles(
    state: State<'_, DesktopState>,
) -> Result<Vec<WarmupProfile>, String> {
    state
        .engine
        .list_warmup_profiles()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn upsert_warmup_profile(
    state: State<'_, DesktopState>,
    req: UpsertWarmupProfileRequest,
) -> Result<WarmupProfile, String> {
    state
        .engine
        .upsert_warmup_profile(req)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn delete_warmup_profile(
    state: State<'_, DesktopState>,
    id: String,
) -> Result<bool, String> {
    state
        .engine
        .delete_warmup_profile(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn start_warmup(
    state: State<'_, DesktopState>,
    req: StartWarmupRequest,
) -> Result<WarmupJobSnapshot, String> {
    state
        .engine
        .start_warmup(req)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_warmup_jobs(state: State<'_, DesktopState>) -> Result<Vec<WarmupJobSnapshot>, String> {
    Ok(state.engine.list_warmup_jobs())
}

#[tauri::command]
async fn pause_warmup_job(state: State<'_, DesktopState>, id: String) -> Result<bool, String> {
    Ok(state.engine.pause_warmup_job(&id))
}

#[tauri::command]
async fn resume_warmup_job(state: State<'_, DesktopState>, id: String) -> Result<bool, String> {
    Ok(state.engine.resume_warmup_job(&id))
}

#[tauri::command]
async fn cancel_warmup_job(state: State<'_, DesktopState>, id: String) -> Result<bool, String> {
    Ok(state.engine.cancel_warmup_job(&id))
}

#[tauri::command]
async fn get_lan_nfs_status(state: State<'_, DesktopState>) -> Result<LanNfsStatus, String> {
    Ok(state.mount_manager.lan_nfs_status().await)
}

#[tauri::command]
async fn get_performance_settings(
    state: State<'_, DesktopState>,
) -> Result<SystemPerformanceSettings, String> {
    let mut settings = state.engine.get_performance_settings().await;
    // 以本机实际 LaunchAgent 安装状态作为真实读数回显
    #[cfg(target_os = "macos")]
    {
        settings.launch_at_login = launch_agent::is_launch_agent_installed();
    }
    Ok(settings)
}

#[tauri::command]
async fn update_performance_settings(
    app: tauri::AppHandle,
    state: State<'_, DesktopState>,
    settings: SystemPerformanceSettings,
) -> Result<SystemPerformanceSettings, String> {
    let prev = state.engine.get_performance_settings().await;
    if prev.launch_at_login != settings.launch_at_login {
        launch_agent::sync_launch_at_login(settings.launch_at_login)?;
    }
    let updated = state
        .engine
        .update_performance_settings(settings)
        .await
        .map_err(|e| e.to_string())?;
    let _ = state.mount_manager.sync_lan_nfs_from_settings().await;
    state
        .microkernel_mode
        .store(updated.microkernel_mode, Ordering::SeqCst);
    tray::apply_tray_visibility(&app, updated.show_tray_icon, true);
    Ok(updated)
}

#[tauri::command]
async fn consume_pending_ui_state(
    state: State<'_, DesktopState>,
) -> Result<PendingUiSnapshot, String> {
    Ok(state.pending_ui.consume_snapshot())
}

#[tauri::command]
async fn clear_mount_alerts(
    app: tauri::AppHandle,
    state: State<'_, DesktopState>,
    mount_id: String,
) -> Result<(), String> {
    state.pending_ui.clear_mount_alerts(&mount_id);
    tray::rebuild_tray_menu(&app, &state.engine, &state.mount_manager, &state.pending_ui).await;
    Ok(())
}

#[tauri::command]
async fn quit_application(app: tauri::AppHandle, state: State<'_, DesktopState>) -> Result<(), String> {
    window_mgr::trigger_graceful_quit(app, Arc::clone(&state.mount_manager));
    Ok(())
}

#[tauri::command]
async fn list_folder_cache_rules(
    state: State<'_, DesktopState>,
    mount_id: Option<String>,
) -> Result<Vec<FolderCacheRule>, String> {
    state
        .engine
        .list_folder_cache_rules(mount_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn upsert_folder_cache_rule(
    state: State<'_, DesktopState>,
    rule: FolderCacheRule,
) -> Result<FolderCacheRule, String> {
    state
        .engine
        .upsert_folder_cache_rule(rule)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn delete_folder_cache_rule(
    state: State<'_, DesktopState>,
    mount_id: String,
    folder_path: String,
) -> Result<bool, String> {
    state
        .engine
        .delete_folder_cache_rule(&mount_id, &folder_path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_folder_ttl_rules(
    state: State<'_, DesktopState>,
    mount_id: Option<String>,
) -> Result<Vec<FolderTtlRule>, String> {
    state
        .engine
        .list_folder_ttl_rules(mount_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn upsert_folder_ttl_rule(
    state: State<'_, DesktopState>,
    rule: FolderTtlRule,
) -> Result<FolderTtlRule, String> {
    state
        .engine
        .upsert_folder_ttl_rule(rule)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn delete_folder_ttl_rule(
    state: State<'_, DesktopState>,
    mount_id: String,
    folder_path: String,
) -> Result<bool, String> {
    state
        .engine
        .delete_folder_ttl_rule(&mount_id, &folder_path)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn expire_meta_cache(
    state: State<'_, DesktopState>,
    mount_id: String,
    folder_path: Option<String>,
) -> Result<(), String> {
    state
        .engine
        .expire_meta_cache(&mount_id, folder_path.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn vacuum_meta_db(state: State<'_, DesktopState>) -> Result<(), String> {
    state
        .engine
        .vacuum_meta_db()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn download_local_file(
    state: State<'_, DesktopState>,
    mount_id: String,
    virtual_path: String,
    local_dest_path: String,
) -> Result<TransferTask, String> {
    state
        .engine
        .enqueue_parallel_download(&mount_id, &virtual_path, PathBuf::from(local_dest_path))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn pause_transfer(state: State<'_, DesktopState>, id: String) -> Result<bool, String> {
    Ok(state.engine.pause_transfer(&id))
}

#[tauri::command]
async fn resume_transfer(state: State<'_, DesktopState>, id: String) -> Result<bool, String> {
    Ok(state.engine.resume_transfer(&id))
}

#[tauri::command]
async fn cancel_transfer(state: State<'_, DesktopState>, id: String) -> Result<bool, String> {
    Ok(state.engine.cancel_transfer(&id))
}

#[tauri::command]
async fn list_prefetch_hints(
    state: State<'_, DesktopState>,
) -> Result<Vec<ActivePrefetchHint>, String> {
    Ok(state.engine.list_active_prefetch_hints())
}

#[tauri::command]
async fn cancel_prefetch_hint(
    state: State<'_, DesktopState>,
    hint_id: String,
) -> Result<bool, String> {
    Ok(state.engine.cancel_prefetch_hint(&hint_id))
}

#[tauri::command]
async fn probe_os_mount_backends(
    state: State<'_, DesktopState>,
) -> Result<Vec<BackendProbe>, String> {
    Ok(state.mount_manager.probe_backends())
}

#[tauri::command]
async fn list_os_mounts(state: State<'_, DesktopState>) -> Result<Vec<OsMountSession>, String> {
    state
        .mount_manager
        .list_sessions()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn mount_to_local(
    state: State<'_, DesktopState>,
    req: CreateOsMountRequest,
) -> Result<OsMountSession, String> {
    state
        .mount_manager
        .mount(req)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn unmount_local(state: State<'_, DesktopState>, id: String) -> Result<(), String> {
    state
        .mount_manager
        .unmount(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn upload_local_paths(
    state: State<'_, DesktopState>,
    mount_id: String,
    parent_path: String,
    local_paths: Vec<String>,
) -> Result<BatchUploadSummary, String> {
    let paths: Vec<PathBuf> = local_paths.into_iter().map(PathBuf::from).collect();
    state
        .engine
        .enqueue_upload_paths(&mount_id, &parent_path, paths)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn read_clipboard_file_paths() -> Result<Vec<String>, String> {
    #[cfg(target_os = "macos")]
    {
        let script = r#"ObjC.import('AppKit');
ObjC.import('Foundation');
var pb = $.NSPasteboard.generalPasteboard;
var opts = $.NSDictionary.dictionaryWithObjectForKey(
  $.NSNumber.numberWithBool(true),
  $.NSPasteboardURLReadingFileURLsOnlyKey
);
var urls = pb.readObjectsForClassesOptions($([$.NSURL]), opts);
var out = [];
if (urls && urls.count) {
  for (var i = 0; i < urls.count; i++) {
    var u = urls.objectAtIndex(i);
    if (u && u.isFileURL) {
      out.push(ObjC.unwrap(u.path));
    }
  }
}
JSON.stringify(out);"#;
        let out = tokio::process::Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", script])
            .output()
            .await
            .map_err(|e| format!("读取 macOS 剪贴板失败: {e}"))?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let paths = serde_json::from_str::<Vec<String>>(raw.trim()).unwrap_or_default();
        Ok(paths)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(Vec::new())
    }
}

#[tauri::command]
async fn pick_local_paths(folders_only: bool) -> Result<Vec<String>, String> {
    #[cfg(target_os = "macos")]
    {
        let script = if folders_only {
            r#"var app = Application.currentApplication();
app.includeStandardAdditions = true;
try {
  var chosen = app.chooseFolder({ withPrompt: "选择目录", multipleSelectionsAllowed: true });
  var list = Array.isArray(chosen) ? chosen : [chosen];
  JSON.stringify(list.map(function(p) { return p.toString(); }));
} catch (e) {
  "[]";
}"#
        } else {
            r#"var app = Application.currentApplication();
app.includeStandardAdditions = true;
try {
  var chosen = app.chooseFile({ withPrompt: "选择要零落盘流式上传的本地文件", multipleSelectionsAllowed: true });
  var list = Array.isArray(chosen) ? chosen : [chosen];
  JSON.stringify(list.map(function(p) { return p.toString(); }));
} catch (e) {
  "[]";
}"#
        };
        let out = tokio::process::Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", script])
            .output()
            .await
            .map_err(|e| format!("打开系统文件选择器失败: {e}"))?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let paths = serde_json::from_str::<Vec<String>>(raw.trim()).unwrap_or_default();
        Ok(paths)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = folders_only;
        Err("当前系统暂不支持内置选择器，请直接拖拽文件到窗口内上传".to_string())
    }
}

#[tauri::command]
async fn get_finder_quick_action_status(
    state: State<'_, DesktopState>,
) -> Result<FinderQuickActionStatus, String> {
    let perf = state.engine.get_performance_settings().await;
    Ok(finder_action::get_quick_action_status(&perf))
}

#[tauri::command]
async fn install_finder_quick_action(
    state: State<'_, DesktopState>,
) -> Result<FinderQuickActionStatus, String> {
    let perf = state.engine.get_performance_settings().await;
    finder_action::install_quick_action(state.engine.data_dir(), &perf).map_err(|e| e.to_string())
}

#[tauri::command]
async fn uninstall_finder_quick_action(
    state: State<'_, DesktopState>,
) -> Result<FinderQuickActionStatus, String> {
    let perf = state.engine.get_performance_settings().await;
    finder_action::uninstall_quick_action(&perf).map_err(|e| e.to_string())
}

#[tauri::command]
async fn open_in_finder(path: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = tokio::process::Command::new("open");
        c.arg(&path);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = tokio::process::Command::new("xdg-open");
        c.arg(&path);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = tokio::process::Command::new("explorer");
        c.arg(&path);
        c
    };

    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("打开系统文件管理器失败: {e}"))
}

/// 启动 SkyDock 后台微内核应用：
/// - 启动首步做 Unix `flock` 单实例检测，副进程直接通知后台主微内核弹窗口并 0 秒退出；
/// - 默认零窗口冷启动（0 页面渲染进程），窗口按需懒创建、关闭即真销毁；
/// - 支持顶部菜单栏全控以及一键彻底隐身纯后台运行。
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,nfsserve::nfs_handlers=off")),
        )
        .try_init();

    let force_background = std::env::args().any(|a| a == "--background");
    let force_window = std::env::args().any(|a| a == "--window")
        || std::env::var("SKYDOCK_OPEN_WINDOW").as_deref() == Ok("1")
        || std::env::var("CLOUDDRIVE_OPEN_WINDOW").as_deref() == Ok("1");

    let data_dir = single_instance::resolve_default_data_dir();
    let instance_guard = match SingleInstanceGuard::try_acquire(&data_dir) {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => {
            if !force_background {
                let _ = single_instance::notify_primary_open_console(&data_dir, None);
            } else {
                info!("检测到后台微内核已在运行，跳过重复的 --background 启动");
            }
            return;
        }
        Err(err) => {
            warn!("初始化单实例锁失败，继续启动: {err}");
            None
        }
    };

    let http_addr: SocketAddr = std::env::var("SKYDOCK_BIND")
        .ok()
        .or_else(|| std::env::var("CLOUDDRIVE_BIND").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| "127.0.0.1:19798".parse().expect("valid loopback addr"));
    let grpc_addr: SocketAddr = std::env::var("SKYDOCK_GRPC_BIND")
        .ok()
        .or_else(|| std::env::var("CLOUDDRIVE_GRPC_BIND").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| "127.0.0.1:19799".parse().expect("valid grpc loopback addr"));

    let mut guard_slot = Some(instance_guard);
    let data_dir_for_setup = data_dir.clone();

    let app = tauri::Builder::default()
        .setup(move |app| {
            let endpoints = GatewayEndpoints {
                http_endpoint: format!("http://{http_addr}"),
                webdav_endpoint: format!("http://{http_addr}/dav/"),
                grpc_endpoint: format!("http://{grpc_addr}"),
            };

            let (engine, initial_perf, has_mounts) = tauri::async_runtime::block_on(async move {
                let engine = VfsEngine::open(data_dir_for_setup, endpoints).await?;
                engine.register_factory(Arc::new(LocalProviderFactory)).await;
                engine.register_factory(Arc::new(QuarkProviderFactory)).await;
                engine.register_factory(Arc::new(WebDavProviderFactory)).await;
                engine.load_mounts_from_db().await?;
                let perf = engine.get_performance_settings().await;
                let has_mounts = !engine.list_mounts().await.unwrap_or_default().is_empty();
                Ok::<(Arc<VfsEngine>, SystemPerformanceSettings, bool), anyhow::Error>((
                    engine, perf, has_mounts,
                ))
            })?;

            let mount_manager = LocalMountManager::new(Arc::clone(&engine));
            let pending_ui = Arc::new(PendingUiBridge::new());
            let microkernel_mode = Arc::new(AtomicBool::new(initial_perf.microkernel_mode));

            // 1. 后台常驻启动 HTTP/WebDAV 与 gRPC 协议网关
            let http_engine = Arc::clone(&engine);
            let http_mgr = Arc::clone(&mount_manager);
            tauri::async_runtime::spawn(async move {
                let router = build_gateway_router(GatewayState::new(http_engine, http_mgr, None));
                info!("微内核 HTTP/WebDAV 网关监听于 http://{http_addr}");
                if let Err(err) = serve_http(router, http_addr).await {
                    error!("内嵌 HTTP/WebDAV 网关退出: {err}");
                }
            });

            let grpc_engine = Arc::clone(&engine);
            tauri::async_runtime::spawn(async move {
                info!("微内核 gRPC 网关监听于 http://{grpc_addr}");
                if let Err(err) = serve_grpc(grpc_engine, grpc_addr).await {
                    error!("内嵌 gRPC 网关退出: {err}");
                }
            });

            // 2. 自动恢复标记了 auto_mount 的本地挂载目录
            let restore_mgr = Arc::clone(&mount_manager);
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(350)).await;
                restore_mgr.restore_auto_mounts().await;
            });

            // 3. 注册 Unix SIGTERM / SIGINT 信号监听，确保系统关机/杀进程时先安全卸载全部本地磁盘
            #[cfg(unix)]
            {
                let sig_app = app.handle().clone();
                let sig_mgr = Arc::clone(&mount_manager);
                tauri::async_runtime::spawn(async move {
                    use tokio::signal::unix::{signal, SignalKind};
                    let mut sigterm = signal(SignalKind::terminate()).ok();
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = async {
                            if let Some(ref mut s) = sigterm {
                                s.recv().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {}
                    }
                    window_mgr::trigger_graceful_quit(sig_app, sig_mgr);
                });
            }

            // 4. 初始化顶部单色 Template 动态菜单栏（支持启动即隐藏进入彻底隐身模式）
            tray::setup_tray(
                app.handle(),
                Arc::clone(&engine),
                Arc::clone(&mount_manager),
                Arc::clone(&pending_ui),
                initial_perf.show_tray_icon,
            )?;
            tray::spawn_tray_refresher(
                app.handle().clone(),
                Arc::clone(&engine),
                Arc::clone(&mount_manager),
                Arc::clone(&pending_ui),
            );

            // 5. 统一事件路由协程：覆盖无窗口态（原生通知 + PendingUiBridge + 菜单防抖重建）与有窗口实时推送
            let mut event_rx = engine.subscribe_events();
            let ev_app = app.handle().clone();
            let ev_engine = Arc::clone(&engine);
            let ev_mgr = Arc::clone(&mount_manager);
            let ev_pending = Arc::clone(&pending_ui);
            let ev_mk_flag = Arc::clone(&microkernel_mode);
            tauri::async_runtime::spawn(async move {
                let mut pending_tray_rebuild = false;
                let mut debounce_tick = tokio::time::interval(Duration::from_millis(550));
                loop {
                    tokio::select! {
                        recv = event_rx.recv() => {
                            match recv {
                                Ok(event) => {
                                    match &event {
                                        VfsEvent::UploadRejected {
                                            mount_id,
                                            parent_path,
                                            file_name,
                                            observed_bytes,
                                            limit_bytes,
                                            reason,
                                        } => {
                                            let limit_mb = (limit_bytes / (1024 * 1024)).max(1);
                                            ev_pending.set_rejected_notice(PendingRejectedNotice {
                                                mount_id: mount_id.clone(),
                                                parent_path: parent_path.clone(),
                                                file_name: file_name.clone(),
                                                observed_bytes: *observed_bytes,
                                                limit_bytes: *limit_bytes,
                                                reason: reason.clone(),
                                            });
                                            finder_action::send_macos_notification(
                                                "已拦截超大文件挂载写入",
                                                &format!(
                                                    "「{file_name}」超过 {limit_mb} MiB 挂载盘内存上限。请打开 SkyDock 窗口拖入，或在访达右键「快速操作 → 上传到 SkyDock」流式上传。"
                                                ),
                                            );
                                        }
                                        VfsEvent::ExternalUploadRequested { local_paths } => {
                                            // 仅在尚未创建窗口时写入待消费缓冲，已打开窗口直接通过实时事件弹窗，避免重复弹出
                                            if ev_app.get_webview_window(window_mgr::MAIN_WINDOW_LABEL).is_none() {
                                                ev_pending.push_external_upload(local_paths.clone());
                                            }
                                            window_mgr::open_or_focus_console(&ev_app);
                                        }
                                        VfsEvent::OpenConsoleRequested { route } => {
                                            if ev_app.get_webview_window(window_mgr::MAIN_WINDOW_LABEL).is_none() {
                                                ev_pending.set_initial_route(route.clone());
                                            }
                                            window_mgr::open_or_focus_console(&ev_app);
                                        }
                                        VfsEvent::CookieExpiring { mount_id, reason } => {
                                            ev_pending.set_cookie_alert(mount_id.clone(), reason.clone());
                                            if ev_pending.allow_notification(&format!("cookie:{mount_id}"), Duration::from_secs(300)) {
                                                finder_action::send_macos_notification(
                                                    "云盘 Cookie 临期或失效",
                                                    &format!("{reason}（打开 SkyDock 可一键无损更新 Cookie）"),
                                                );
                                            }
                                            pending_tray_rebuild = true;
                                        }
                                        VfsEvent::SourceStateChanged { mount_id, state, reason } => {
                                            ev_pending.set_source_state(mount_id.clone(), state.clone(), reason.clone());
                                            if state != "available" && state != "ok"
                                                && ev_pending.allow_notification(&format!("fault:{mount_id}"), Duration::from_secs(300))
                                            {
                                                finder_action::send_macos_notification(
                                                    "存储源进入熔断保护",
                                                    reason,
                                                );
                                            }
                                            pending_tray_rebuild = true;
                                        }
                                        VfsEvent::SettingsUpdated => {
                                            let perf = ev_engine.get_performance_settings().await;
                                            let _ = ev_mgr.sync_lan_nfs_from_settings().await;
                                            ev_mk_flag.store(perf.microkernel_mode, Ordering::SeqCst);
                                            tray::apply_tray_visibility(&ev_app, perf.show_tray_icon, false);
                                            tray::update_tray_speed_title(&ev_app, &ev_engine).await;
                                            pending_tray_rebuild = true;
                                        }
                                        VfsEvent::MountChanged { .. } | VfsEvent::CachePurged { .. } => {
                                            pending_tray_rebuild = true;
                                        }
                                        VfsEvent::WarmupUpdated { job } => {
                                            if matches!(
                                                job.status,
                                                vfs_core::WarmupJobStatus::Completed
                                                    | vfs_core::WarmupJobStatus::Failed
                                                    | vfs_core::WarmupJobStatus::Cancelled
                                            ) {
                                                pending_tray_rebuild = true;
                                            }
                                        }
                                        VfsEvent::DiskSpaceLow {
                                            free_bytes,
                                            threshold_bytes,
                                            degraded,
                                        } => {
                                            if *degraded
                                                && ev_pending.allow_notification(
                                                    "disk_space_low",
                                                    Duration::from_secs(300),
                                                )
                                            {
                                                let free_gb = *free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                                                let limit_gb = *threshold_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                                                finder_action::send_macos_notification(
                                                    "磁盘可用空间触发安全红线",
                                                    &format!(
                                                        "当前可用 {free_gb:.1} GB（低于 {limit_gb:.1} GB 红线），磁盘缓存已自动降级为纯内存模式，不影响正常观影。"
                                                    ),
                                                );
                                            }
                                            pending_tray_rebuild = true;
                                        }
                                        VfsEvent::TransferUpdated { task } => {
                                            if matches!(
                                                task.status,
                                                vfs_core::TransferStatus::Completed | vfs_core::TransferStatus::Failed
                                            ) {
                                                pending_tray_rebuild = true;
                                            }
                                        }
                                        VfsEvent::FileMutated { .. } => {}
                                    }

                                    if ev_app.get_webview_window(window_mgr::MAIN_WINDOW_LABEL).is_some() {
                                        let _ = ev_app.emit("vfs-event", &event);
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    pending_tray_rebuild = true;
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                        _ = debounce_tick.tick() => {
                            if pending_tray_rebuild {
                                pending_tray_rebuild = false;
                                tray::rebuild_tray_menu(&ev_app, &ev_engine, &ev_mgr, &ev_pending).await;
                            }
                        }
                    }
                }
            });

            // 6. 决定冷启是否弹出窗口：
            //    --background 永远静默；否则当显式 --window、关闭了静默启动或首次尚未配置任何云盘时自动打开引导窗口
            let should_open_window =
                !force_background && (force_window || !initial_perf.start_in_background || !has_mounts);
            if should_open_window {
                window_mgr::open_or_focus_console(app.handle());
            } else {
                window_mgr::set_dock_visible(app.handle(), false);
                info!(
                    show_tray = initial_perf.show_tray_icon,
                    "SkyDock 已以 0 页面进程后台微内核模式静默启动（需要界面时直接打开程序即可）"
                );
            }

            let held_guard = guard_slot.take().flatten();
            app.manage(DesktopState {
                engine,
                mount_manager,
                quark_qr: Arc::new(QuarkQrLoginManager::new()),
                pending_ui,
                microkernel_mode,
                _instance_guard: held_guard,
            });

            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                let is_microkernel = window
                    .try_state::<DesktopState>()
                    .map(|st| st.microkernel_mode.load(Ordering::SeqCst))
                    .unwrap_or(true);
                if !is_microkernel {
                    let _ = window.hide();
                    api.prevent_close();
                }
                // 微内核模式下不阻止关闭：允许 macOS 真销毁 WKWebView 彻底释放所有前端渲染进程
            }
            WindowEvent::Destroyed => {
                let app = window.app_handle().clone();
                window_mgr::on_console_destroyed(&app);
                if let Some(state) = app.try_state::<DesktopState>() {
                    let eng = Arc::clone(&state.engine);
                    let mgr = Arc::clone(&state.mount_manager);
                    let pending = Arc::clone(&state.pending_ui);
                    let app_for_tray = app.clone();
                    tauri::async_runtime::spawn(async move {
                        tray::rebuild_tray_menu(&app_for_tray, &eng, &mgr, &pending).await;
                    });
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            start_quark_qr_login,
            poll_quark_qr_login,
            list_mounts,
            create_mount,
            update_mount,
            delete_mount,
            check_mount_health,
            list_dir,
            create_dir,
            delete_node,
            rename_node,
            copy_between_mounts,
            get_effective_folder_cache_rule,
            submit_prefetch_hint,
            get_default_downloads_dir,
            list_transfers,
            purge_cache,
            list_warmup_profiles,
            upsert_warmup_profile,
            delete_warmup_profile,
            start_warmup,
            list_warmup_jobs,
            pause_warmup_job,
            resume_warmup_job,
            cancel_warmup_job,
            get_lan_nfs_status,
            get_performance_settings,
            update_performance_settings,
            consume_pending_ui_state,
            clear_mount_alerts,
            quit_application,
            list_folder_cache_rules,
            upsert_folder_cache_rule,
            delete_folder_cache_rule,
            list_folder_ttl_rules,
            upsert_folder_ttl_rule,
            delete_folder_ttl_rule,
            expire_meta_cache,
            vacuum_meta_db,
            download_local_file,
            upload_local_paths,
            read_clipboard_file_paths,
            pick_local_paths,
            get_finder_quick_action_status,
            install_finder_quick_action,
            uninstall_finder_quick_action,
            pause_transfer,
            resume_transfer,
            cancel_transfer,
            list_prefetch_hints,
            cancel_prefetch_hint,
            probe_os_mount_backends,
            list_os_mounts,
            mount_to_local,
            unmount_local,
            open_in_finder,
        ])
        .build(tauri::generate_context!())
        .expect("构建 SkyDock 微内核桌面应用失败");

    app.run(|app_handle, event| match event {
        tauri::RunEvent::ExitRequested { api, .. } => {
            // 仅当显式退出时放行；关闭最后一个按需窗口必须拦截退出，保持后台微内核永驻
            if !window_mgr::is_explicit_quit() {
                api.prevent_exit();
            }
        }
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen {
            has_visible_windows,
            ..
        } => {
            // 全隐藏状态下从访达/Spotlight 再次打开 App 时，macOS 派发 Reopen 事件 -> 立即懒创建窗口
            if !has_visible_windows {
                window_mgr::open_or_focus_console(app_handle);
            }
        }
        _ => {}
    });
}
