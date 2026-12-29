use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gateway::finder_action;
use mount::{CreateOsMountRequest, LocalMountManager, OsMountStatus};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};
use tracing::{info, warn};
use vfs_core::{TransferStatus, VfsEngine, VfsEvent};

use crate::launch_agent;
use crate::pending_ui::PendingUiBridge;
use crate::window_mgr;

pub const TRAY_ID: &str = "skydock-main-tray";

static TRAY_VISIBLE: AtomicBool = AtomicBool::new(true);

/// 注册并初始化 macOS 顶部单色 Template 菜单栏图标与原生控制菜单
pub fn setup_tray(
    app: &AppHandle,
    engine: Arc<VfsEngine>,
    mount_manager: Arc<LocalMountManager>,
    pending_ui: Arc<PendingUiBridge>,
    initial_visible: bool,
) -> tauri::Result<()> {
    TRAY_VISIBLE.store(initial_visible, Ordering::SeqCst);

    let initial_menu = build_placeholder_menu(app)?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&initial_menu)
        .tooltip("SkyDock · 后台微内核")
        .show_menu_on_left_click(true);

    // 优先使用 44x44 (@2x) 单色矢量轮廓 Template 图标（自动适配 macOS 明暗壁纸）
    #[cfg(target_os = "macos")]
    {
        if let Ok(tpl_icon) = Image::from_bytes(include_bytes!("../icons/tray-template@2x.png")) {
            builder = builder.icon_templated(tpl_icon);
        } else if let Some(icon) = app.default_window_icon() {
            builder = builder.icon(icon.clone());
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(icon) = app.default_window_icon() {
            builder = builder.icon(icon.clone());
        }
    }

    let menu_engine = Arc::clone(&engine);
    let menu_mgr = Arc::clone(&mount_manager);
    let menu_pending = Arc::clone(&pending_ui);

    let tray = builder
        .on_menu_event(move |app, event| {
            let id = event.id.as_ref().to_string();
            let app_clone = app.clone();
            let eng = Arc::clone(&menu_engine);
            let mgr = Arc::clone(&menu_mgr);
            let pending = Arc::clone(&menu_pending);
            tauri::async_runtime::spawn(async move {
                handle_tray_action(&app_clone, &eng, &mgr, &pending, &id).await;
            });
        })
        .on_tray_icon_event(|app, event| {
            // 非 macOS 平台左键单击直接打开程序窗口；macOS 左键默认展开原生菜单
            #[cfg(not(target_os = "macos"))]
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                window_mgr::open_or_focus_console(app);
            }
            #[cfg(target_os = "macos")]
            {
                let _ = (app, event, MouseButton::Left, MouseButtonState::Up, TrayIconEvent::Leave {
                    id: tauri::tray::TrayIconId::new(""),
                    position: tauri::PhysicalPosition::new(0.0, 0.0),
                    rect: tauri::Rect::default(),
                });
            }
        })
        .build(app)?;

    let _ = tray.set_visible(initial_visible);
    Ok(())
}

/// 实时切换顶部菜单栏图标显示或彻底隐身（无需重启微内核）
pub fn apply_tray_visibility(app: &AppHandle, visible: bool, notify_when_hidden: bool) {
    let prev = TRAY_VISIBLE.swap(visible, Ordering::SeqCst);
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_visible(visible);
        if !visible {
            let _ = tray.set_title(None::<&str>);
        }
    }
    if prev && !visible && notify_when_hidden {
        finder_action::send_macos_notification(
            "菜单栏图标已隐藏（纯后台隐身运行）",
            "后台 Rust 核心服务与本地挂载磁盘继续静默运行；需要界面时直接打开 SkyDock 程序即可唤起窗口。",
        );
    }
    info!(visible, "已更新顶部菜单栏图标可见状态");
}

fn build_placeholder_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let open = MenuItem::with_id(app, "open_console", "打开程序窗口（关闭即释放）", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出并安全卸载全部磁盘", true, None::<&str>)?;
    Menu::with_items(app, &[&open, &PredefinedMenuItem::separator(app)?, &quit])
}

/// 根据最新引擎状态、挂载会话、活跃传输与微内核配置重建动态原生菜单
pub async fn rebuild_tray_menu(
    app: &AppHandle,
    engine: &Arc<VfsEngine>,
    mount_manager: &Arc<LocalMountManager>,
    pending_ui: &Arc<PendingUiBridge>,
) {
    if !TRAY_VISIBLE.load(Ordering::SeqCst) {
        return;
    }

    let status = engine.status().await.ok();
    let perf = engine.get_performance_settings().await;
    let sessions = mount_manager.list_sessions().await.unwrap_or_default();
    let tasks = engine.list_transfers().await.unwrap_or_default();

    let mut active_count = 0usize;
    let mut paused_count = 0usize;
    let mut up_bps = 0u64;
    let mut down_bps = 0u64;
    for t in &tasks {
        if matches!(
            t.status,
            TransferStatus::Running | TransferStatus::Pending | TransferStatus::Paused
        ) {
            active_count += 1;
            if t.status == TransferStatus::Paused {
                paused_count += 1;
            }
            if t.task_type == "download" {
                down_bps = down_bps.saturating_add(t.speed_bps);
            } else {
                up_bps = up_bps.saturating_add(t.speed_bps);
            }
        }
    }

    let has_window = app.get_webview_window(window_mgr::MAIN_WINDOW_LABEL).is_some();
    let app_clone = app.clone();
    let alert_summary = pending_ui.first_alert_summary();

    let _ = app.run_on_main_thread(move || {
        let Some(tray) = app_clone.tray_by_id(TRAY_ID) else {
            return;
        };

        let Ok(menu) = Menu::new(&app_clone) else {
            return;
        };

        // 1. 状态摘要头
        let mode_badge = if has_window { "窗口活跃" } else { "0 页面进程" };
        let ver = status.as_ref().map(|s| s.version.as_str()).unwrap_or("0.1.0");
        if let Ok(item) = MenuItem::with_id(
            &app_clone,
            "hdr_status",
            format!("● SkyDock 运行中 · v{ver} ({mode_badge})"),
            false,
            None::<&str>,
        ) {
            let _ = menu.append(&item);
        }

        let (up_bps_live, down_bps_live) = status
            .as_ref()
            .map(|s| (s.upload_speed_bps, s.download_speed_bps))
            .unwrap_or((up_bps, down_bps));
        let speed_line = if active_count > 0 {
            format!(
                "↑ {} · ↓ {} · 活跃任务 {}",
                fmt_speed(up_bps_live.max(up_bps)),
                fmt_speed(down_bps_live.max(down_bps)),
                active_count
            )
        } else {
            format!(
                "↑ {} · ↓ {}",
                fmt_speed(up_bps_live),
                fmt_speed(down_bps_live)
            )
        };
        if let Ok(item) = MenuItem::with_id(&app_clone, "hdr_speeds", speed_line, false, None::<&str>) {
            let _ = menu.append(&item);
        }

        if let Some(ref st) = status {
            let cache_line = format!(
                "缓存命中 {:.1}% · 磁盘缓存 {}",
                st.cache.hit_rate * 100.0,
                fmt_bytes(st.cache.chunk_disk_bytes)
            );
            if let Ok(item) =
                MenuItem::with_id(&app_clone, "hdr_metrics", cache_line, false, None::<&str>)
            {
                let _ = menu.append(&item);
            }
        }

        // 若存在 Cookie 临期或云源异常，置顶快捷修复入口
        if let Some((_mid, text)) = alert_summary {
            if let Ok(alert_item) = MenuItem::with_id(
                &app_clone,
                "open_mounts_alert",
                format!("⚠ {text}（点击修复）"),
                true,
                None::<&str>,
            ) {
                let _ = menu.append(&alert_item);
            }
        }

        if let Ok(sep) = PredefinedMenuItem::separator(&app_clone) {
            let _ = menu.append(&sep);
        }

        // 2. 本地挂载磁盘快捷控制区
        if sessions.is_empty() {
            if let Ok(empty) = MenuItem::with_id(
                &app_clone,
                "open_mounts",
                "本地磁盘：暂未挂载（点击配置）",
                true,
                None::<&str>,
            ) {
                let _ = menu.append(&empty);
            }
        } else {
            for s in &sessions {
                let is_mounted = s.status == OsMountStatus::Mounted;
                let state_dot = if is_mounted { "●" } else { "○" };
                let perm = if s.read_only { "只读" } else { "可读写" };
                let label = format!("{state_dot} {} ({perm})", s.volume_name);

                if let Ok(sub) = Submenu::new(&app_clone, label, true) {
                    if is_mounted {
                        if let Ok(i) = MenuItem::with_id(
                            &app_clone,
                            format!("os_open:{}", s.id),
                            format!("在访达中打开 ({})", s.local_dir),
                            true,
                            None::<&str>,
                        ) {
                            let _ = sub.append(&i);
                        }
                        let toggle_label = if s.read_only {
                            "切换为可读写并重挂"
                        } else {
                            "切换为只读保护并重挂"
                        };
                        if let Ok(i) = MenuItem::with_id(
                            &app_clone,
                            format!("os_toggle_rw:{}", s.id),
                            toggle_label,
                            true,
                            None::<&str>,
                        ) {
                            let _ = sub.append(&i);
                        }
                        if let Ok(i) = MenuItem::with_id(
                            &app_clone,
                            format!("os_unmount:{}", s.id),
                            "安全卸载此磁盘",
                            true,
                            None::<&str>,
                        ) {
                            let _ = sub.append(&i);
                        }
                    } else if let Ok(i) = MenuItem::with_id(
                        &app_clone,
                        format!("os_remount:{}", s.id),
                        format!("立即挂载到 {}", s.local_dir),
                        true,
                        None::<&str>,
                    ) {
                        let _ = sub.append(&i);
                    }
                    let _ = menu.append(&sub);
                }
            }
        }

        if let Ok(sep) = PredefinedMenuItem::separator(&app_clone) {
            let _ = menu.append(&sep);
        }

        // 3. 传输、全局限速与缓存清理
        if let Ok(t_sub) = Submenu::new(
            &app_clone,
            if active_count > 0 {
                format!("传输队列（进行中 {active_count}）")
            } else {
                "传输队列（空闲）".to_string()
            },
            true,
        ) {
            if let Ok(i) = MenuItem::with_id(&app_clone, "open_transfers", "打开传输中心", true, None::<&str>) {
                let _ = t_sub.append(&i);
            }
            if active_count > 0 {
                let all_paused = paused_count == active_count;
                if let Ok(i) = MenuItem::with_id(
                    &app_clone,
                    if all_paused { "transfers_resume_all" } else { "transfers_pause_all" },
                    if all_paused { "全部恢复" } else { "全部暂停" },
                    true,
                    None::<&str>,
                ) {
                    let _ = t_sub.append(&i);
                }
            }
            let _ = menu.append(&t_sub);
        }

        let current_limit = if perf.max_download_speed_kbps == perf.max_upload_speed_kbps {
            Some(perf.max_download_speed_kbps)
        } else {
            None
        };
        let speed_title = match current_limit {
            Some(0) => "全局限速：不限速".to_string(),
            Some(k) => format!("全局限速：{} MB/s", k / 1024),
            None => "全局限速：自定义".to_string(),
        };
        if let Ok(s_sub) = Submenu::new(&app_clone, speed_title, true) {
            for (label, kbps) in [
                ("不限速（全速）", 0u64),
                ("5 MB/s", 5 * 1024),
                ("10 MB/s", 10 * 1024),
                ("20 MB/s", 20 * 1024),
                ("50 MB/s", 50 * 1024),
            ] {
                if let Ok(chk) = CheckMenuItem::with_id(
                    &app_clone,
                    format!("speed_limit:{kbps}"),
                    label,
                    true,
                    current_limit == Some(kbps),
                    None::<&str>,
                ) {
                    let _ = s_sub.append(&chk);
                }
            }
            let _ = menu.append(&s_sub);
        }

        let cache_label = status
            .as_ref()
            .map(|s| format!("一键清理本地缓存 ({})", fmt_bytes(s.cache.chunk_disk_bytes)))
            .unwrap_or_else(|| "一键清理本地缓存".to_string());
        if let Ok(i) = MenuItem::with_id(&app_clone, "purge_cache", cache_label, true, None::<&str>) {
            let _ = menu.append(&i);
        }

        if let Ok(sep) = PredefinedMenuItem::separator(&app_clone) {
            let _ = menu.append(&sep);
        }

        // 4. 程序窗口入口（用完即焚）
        if let Ok(i) = MenuItem::with_id(
            &app_clone,
            "open_console",
            if perf.microkernel_mode {
                "打开程序窗口（关闭即释放页面进程）"
            } else {
                "打开程序窗口"
            },
            true,
            None::<&str>,
        ) {
            let _ = menu.append(&i);
        }

        if let Ok(sep) = PredefinedMenuItem::separator(&app_clone) {
            let _ = menu.append(&sep);
        }

        // 5. 微内核运行偏好与隐藏菜单栏图标
        if let Ok(chk) = CheckMenuItem::with_id(
            &app_clone,
            "toggle_launch_at_login",
            "开机后台微内核自启",
            cfg!(target_os = "macos"),
            perf.launch_at_login,
            None::<&str>,
        ) {
            let _ = menu.append(&chk);
        }
        if let Ok(chk) = CheckMenuItem::with_id(
            &app_clone,
            "toggle_start_bg",
            "启动时静默后台运行",
            true,
            perf.start_in_background,
            None::<&str>,
        ) {
            let _ = menu.append(&chk);
        }
        if let Ok(sub) = Submenu::new(&app_clone, "菜单栏速率显示", true) {
            if let Ok(chk) = CheckMenuItem::with_id(
                &app_clone,
                "toggle_tray_upload_speed",
                "显示上行速率 (↑)",
                true,
                perf.show_tray_transfer_speed && perf.show_tray_upload_speed,
                None::<&str>,
            ) {
                let _ = sub.append(&chk);
            }
            if let Ok(chk) = CheckMenuItem::with_id(
                &app_clone,
                "toggle_tray_download_speed",
                "显示下行速率 (↓)",
                true,
                perf.show_tray_transfer_speed && perf.show_tray_download_speed,
                None::<&str>,
            ) {
                let _ = sub.append(&chk);
            }
            let _ = menu.append(&sub);
        }
        if let Ok(i) = MenuItem::with_id(
            &app_clone,
            "hide_tray_icon",
            "隐藏菜单栏图标（纯后台隐身）",
            true,
            None::<&str>,
        ) {
            let _ = menu.append(&i);
        }

        if let Ok(sep) = PredefinedMenuItem::separator(&app_clone) {
            let _ = menu.append(&sep);
        }

        // 6. 安全退出
        if let Ok(quit) = MenuItem::with_id(
            &app_clone,
            "quit",
            "退出并安全卸载全部磁盘",
            true,
            None::<&str>,
        ) {
            let _ = menu.append(&quit);
        }

        let _ = tray.set_menu(Some(menu));
    });
}

/// 根据用户配置组合顶部菜单栏速率文案；总开关关闭或上/下行均隐藏时返回 `None`（仅保留纯图标）
pub fn format_tray_speed_title(
    show_master: bool,
    show_up: bool,
    show_down: bool,
    up_bps: u64,
    down_bps: u64,
) -> Option<String> {
    if !show_master {
        return None;
    }
    match (show_up, show_down) {
        (true, true) => Some(format!(
            "↑{} ↓{}",
            fmt_compact_speed(up_bps),
            fmt_compact_speed(down_bps)
        )),
        (true, false) => Some(format!("↑{}", fmt_compact_speed(up_bps))),
        (false, true) => Some(format!("↓{}", fmt_compact_speed(down_bps))),
        (false, false) => None,
    }
}

/// 轻量 1s 速率标题刷新：按配置独立显示上行 `↑` / 下行 `↓`（覆盖流式播放、挂载读写、预热与全部传输任务）
pub async fn update_tray_speed_title(app: &AppHandle, engine: &Arc<VfsEngine>) {
    if !TRAY_VISIBLE.load(Ordering::SeqCst) {
        return;
    }
    let perf = engine.get_performance_settings().await;
    let (up_bps, down_bps, _, _) = engine.bandwidth_snapshot();
    let next_title = format_tray_speed_title(
        perf.show_tray_transfer_speed,
        perf.show_tray_upload_speed,
        perf.show_tray_download_speed,
        up_bps,
        down_bps,
    );

    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_title(next_title.as_deref());
    }
}

/// 启动后台速率标题与状态防抖刷新协程（空闲时几乎零开销）
pub fn spawn_tray_refresher(
    app: AppHandle,
    engine: Arc<VfsEngine>,
    mount_manager: Arc<LocalMountManager>,
    pending_ui: Arc<PendingUiBridge>,
) {
    // 1. 启动后延迟 600ms 做首次菜单填充（等待自动挂载恢复）
    let init_app = app.clone();
    let init_eng = Arc::clone(&engine);
    let init_mgr = Arc::clone(&mount_manager);
    let init_pending = Arc::clone(&pending_ui);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(650)).await;
        rebuild_tray_menu(&init_app, &init_eng, &init_mgr, &init_pending).await;
        update_tray_speed_title(&init_app, &init_eng).await;
    });

    // 2. 定时 1s 刷新菜单栏全链路上下行实时速率（无锁读取，极低开销）
    tauri::async_runtime::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(1000));
        loop {
            tick.tick().await;
            update_tray_speed_title(&app, &engine).await;
        }
    });
}

async fn handle_tray_action(
    app: &AppHandle,
    engine: &Arc<VfsEngine>,
    mount_manager: &Arc<LocalMountManager>,
    pending_ui: &Arc<PendingUiBridge>,
    id: &str,
) {
    match id {
        "open_console" => {
            window_mgr::open_or_focus_console(app);
        }
        "open_mounts" | "open_mounts_alert" => {
            open_route(app, pending_ui, "mounts");
        }
        "open_transfers" => {
            open_route(app, pending_ui, "transfers");
        }
        "quit" => {
            window_mgr::trigger_graceful_quit(app.clone(), Arc::clone(mount_manager));
        }
        "purge_cache" => match engine.purge_cache().await {
            Ok(reclaimed) => {
                finder_action::send_macos_notification(
                    "本地缓存已清理",
                    &format!("已释放 {} 内存与磁盘分段缓存，并中止全部预读任务。", fmt_bytes(reclaimed)),
                );
                rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
            }
            Err(err) => warn!("托盘清理缓存失败: {err}"),
        },
        "transfers_pause_all" => {
            if let Ok(tasks) = engine.list_transfers().await {
                for t in tasks {
                    if matches!(t.status, TransferStatus::Running | TransferStatus::Pending) {
                        engine.pause_transfer(&t.id);
                    }
                }
            }
            rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
        }
        "transfers_resume_all" => {
            if let Ok(tasks) = engine.list_transfers().await {
                for t in tasks {
                    if t.status == TransferStatus::Paused {
                        engine.resume_transfer(&t.id);
                    }
                }
            }
            rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
        }
        "toggle_launch_at_login" => {
            let mut perf = engine.get_performance_settings().await;
            let next = !perf.launch_at_login;
            match launch_agent::sync_launch_at_login(next) {
                Ok(()) => {
                    perf.launch_at_login = next;
                    let _ = engine.update_performance_settings(perf).await;
                }
                Err(err) => {
                    finder_action::send_macos_notification("切换开机自启失败", &err);
                }
            }
            rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
        }
        "toggle_start_bg" => {
            let mut perf = engine.get_performance_settings().await;
            perf.start_in_background = !perf.start_in_background;
            let _ = engine.update_performance_settings(perf).await;
            rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
        }
        "toggle_tray_upload_speed" => {
            let mut perf = engine.get_performance_settings().await;
            let cur_visible = perf.show_tray_transfer_speed && perf.show_tray_upload_speed;
            if cur_visible {
                perf.show_tray_upload_speed = false;
            } else {
                // 若此前总开关关闭，勾选上行时自动开启总开关并仅激活当前项
                if !perf.show_tray_transfer_speed {
                    perf.show_tray_transfer_speed = true;
                    perf.show_tray_download_speed = false;
                }
                perf.show_tray_upload_speed = true;
            }
            let _ = engine.update_performance_settings(perf).await;
            update_tray_speed_title(app, engine).await;
            rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
        }
        "toggle_tray_download_speed" => {
            let mut perf = engine.get_performance_settings().await;
            let cur_visible = perf.show_tray_transfer_speed && perf.show_tray_download_speed;
            if cur_visible {
                perf.show_tray_download_speed = false;
            } else {
                if !perf.show_tray_transfer_speed {
                    perf.show_tray_transfer_speed = true;
                    perf.show_tray_upload_speed = false;
                }
                perf.show_tray_download_speed = true;
            }
            let _ = engine.update_performance_settings(perf).await;
            update_tray_speed_title(app, engine).await;
            rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
        }
        "hide_tray_icon" => {
            let mut perf = engine.get_performance_settings().await;
            perf.show_tray_icon = false;
            let _ = engine.update_performance_settings(perf).await;
            apply_tray_visibility(app, false, true);
        }
        other if other.starts_with("speed_limit:") => {
            if let Ok(kbps) = other["speed_limit:".len()..].parse::<u64>() {
                let mut perf = engine.get_performance_settings().await;
                perf.max_download_speed_kbps = kbps;
                perf.max_upload_speed_kbps = kbps;
                let _ = engine.update_performance_settings(perf).await;
                rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
            }
        }
        other if other.starts_with("os_open:") => {
            let sid = &other["os_open:".len()..];
            if let Ok(list) = mount_manager.list_sessions().await {
                if let Some(s) = list.into_iter().find(|x| x.id == sid) {
                    #[cfg(target_os = "macos")]
                    let _ = tokio::process::Command::new("open").arg(&s.local_dir).spawn();
                }
            }
        }
        other if other.starts_with("os_unmount:") => {
            let sid = &other["os_unmount:".len()..];
            if let Err(err) = mount_manager.unmount(sid).await {
                finder_action::send_macos_notification("卸载本地磁盘失败", &err.to_string());
            }
            rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
        }
        other if other.starts_with("os_toggle_rw:") || other.starts_with("os_remount:") => {
            let is_toggle = other.starts_with("os_toggle_rw:");
            let sid = if is_toggle {
                &other["os_toggle_rw:".len()..]
            } else {
                &other["os_remount:".len()..]
            };
            if let Ok(list) = mount_manager.list_sessions().await {
                if let Some(s) = list.into_iter().find(|x| x.id == sid) {
                    let next_ro = if is_toggle { !s.read_only } else { s.read_only };
                    let _ = mount_manager.unmount(&s.id).await;
                    let req = CreateOsMountRequest {
                        source_mount_id: s.source_mount_id,
                        backend: s.backend,
                        local_dir: s.local_dir,
                        volume_name: Some(s.volume_name.clone()),
                        read_only: next_ro,
                        auto_mount: s.auto_mount,
                        ignore_macos_junk: s.ignore_macos_junk,
                        allow_other: s.allow_other,
                    };
                    match mount_manager.mount(req).await {
                        Ok(new_s) => {
                            finder_action::send_macos_notification(
                                "本地磁盘已更新挂载",
                                &format!(
                                    "「{}」已以{}模式挂载至 {}",
                                    new_s.volume_name,
                                    if new_s.read_only { "只读保护" } else { "可读写" },
                                    new_s.local_dir
                                ),
                            );
                        }
                        Err(err) => {
                            finder_action::send_macos_notification(
                                "重新挂载磁盘失败",
                                &err.to_string(),
                            );
                        }
                    }
                }
            }
            rebuild_tray_menu(app, engine, mount_manager, pending_ui).await;
        }
        _ => {}
    }
}

fn open_route(app: &AppHandle, pending_ui: &Arc<PendingUiBridge>, route: &str) {
    pending_ui.set_initial_route(Some(route.to_string()));
    window_mgr::open_or_focus_console(app);
    // 若窗口本就已打开，额外通过实时事件告知立即跳转目标页
    let _ = app.emit(
        "vfs-event",
        &VfsEvent::OpenConsoleRequested {
            route: Some(route.to_string()),
        },
    );
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

fn fmt_speed(bps: u64) -> String {
    if bps == 0 {
        "0 B/s".to_string()
    } else {
        format!("{}/s", fmt_bytes(bps))
    }
}

fn fmt_compact_speed(bps: u64) -> String {
    if bps == 0 {
        return "0K".to_string();
    }
    let mb = bps as f64 / (1024.0 * 1024.0);
    if mb >= 1.0 {
        format!("{mb:.1}M")
    } else {
        let kb = (bps as f64 / 1024.0).max(1.0);
        format!("{kb:.0}K")
    }
}

#[cfg(test)]
mod tests {
    use super::format_tray_speed_title;

    #[test]
    fn tray_speed_title_respects_independent_up_down_and_master_toggles() {
        assert_eq!(
            format_tray_speed_title(true, true, true, 0, 2 * 1024 * 1024).as_deref(),
            Some("↑0K ↓2.0M")
        );
        assert_eq!(
            format_tray_speed_title(true, true, false, 512 * 1024, 2 * 1024 * 1024).as_deref(),
            Some("↑512K")
        );
        assert_eq!(
            format_tray_speed_title(true, false, true, 512 * 1024, 0).as_deref(),
            Some("↓0K")
        );
        assert_eq!(format_tray_speed_title(true, false, false, 1024, 2048), None);
        assert_eq!(format_tray_speed_title(false, true, true, 1024, 2048), None);
    }
}
