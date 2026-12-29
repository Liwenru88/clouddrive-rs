use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mount::LocalMountManager;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use tracing::{error, info};

pub const MAIN_WINDOW_LABEL: &str = "main";

/// 显式退出标志位：仅在用户点击「彻底退出」或收到系统终止信号时置为 true，
/// 防止关闭最后一个按需窗口触发 `RunEvent::ExitRequested` 误杀后台微内核。
static EXPLICIT_QUIT: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_STARTED: AtomicBool = AtomicBool::new(false);

pub fn is_explicit_quit() -> bool {
    EXPLICIT_QUIT.load(Ordering::SeqCst)
}

/// 切换 macOS 程序坞（Dock）可见性：`Accessory` 隐身仅驻后台，`Regular` 临时现身支持 ⌘Tab
pub fn set_dock_visible(app: &AppHandle, visible: bool) {
    #[cfg(target_os = "macos")]
    {
        let policy = if visible {
            tauri::ActivationPolicy::Regular
        } else {
            tauri::ActivationPolicy::Accessory
        };
        let _ = app.set_activation_policy(policy);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, visible);
    }
}

/// 按需懒创建或聚焦桌面程序窗口（微内核模式关闭后窗口会被真销毁，再次打开时由此重建）
pub fn open_or_focus_console(app: &AppHandle) {
    set_dock_visible(app, true);

    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }

    match WebviewWindowBuilder::new(app, MAIN_WINDOW_LABEL, WebviewUrl::App("index.html".into()))
        .title("SkyDock")
        .inner_size(1180.0, 760.0)
        .min_inner_size(900.0, 620.0)
        .resizable(true)
        .center()
        .focused(true)
        .build()
    {
        Ok(win) => {
            let _ = win.show();
            let _ = win.set_focus();
            info!("已按需创建桌面程序窗口 (main)");
        }
        Err(err) => {
            error!("动态创建桌面程序窗口失败: {err}");
        }
    }
}

/// 当桌面程序窗口彻底销毁且已无任何可见窗口时，立即切回 Accessory 态隐藏 Dock 并释放全部页面进程
pub fn on_console_destroyed(app: &AppHandle) {
    let has_other_visible = app
        .webview_windows()
        .values()
        .any(|w| w.label() != MAIN_WINDOW_LABEL && w.is_visible().unwrap_or(false));
    if !has_other_visible {
        set_dock_visible(app, false);
        info!("桌面程序窗口已真销毁，微内核回归 0 页面进程纯后台态");
    }
}

/// 幂等优雅退出入口：带 5 秒超时安全卸载全部本地挂载点，防止留下僵尸目录
pub fn trigger_graceful_quit(app: AppHandle, mount_manager: Arc<LocalMountManager>) {
    EXPLICIT_QUIT.store(true, Ordering::SeqCst);
    if SHUTDOWN_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    tauri::async_runtime::spawn(async move {
        info!("正在执行微内核优雅退出，安全卸载全部本地磁盘挂载...");
        let _ = tokio::time::timeout(Duration::from_secs(5), mount_manager.unmount_all()).await;
        app.exit(0);
    });
}
