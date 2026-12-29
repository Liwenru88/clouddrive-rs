use std::path::{Path, PathBuf};

use tracing::{info, warn};

pub const LAUNCH_AGENT_LABEL: &str = "app.skydock.agent";
const LEGACY_LAUNCH_AGENT_LABEL: &str = "com.clouddrive.rs.agent";

pub fn launch_agent_plist_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

fn legacy_launch_agent_plist_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LEGACY_LAUNCH_AGENT_LABEL}.plist"))
}

/// 清理旧品牌 `com.clouddrive.rs.agent` LaunchAgent，防止开机重复拉起两个实例
fn cleanup_legacy_launch_agent() {
    #[cfg(target_os = "macos")]
    {
        let legacy = legacy_launch_agent_plist_path();
        if legacy.exists() {
            let uid = unsafe { libc::geteuid() };
            let target = format!("gui/{uid}/{LEGACY_LAUNCH_AGENT_LABEL}");
            let _ = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &target])
                .output();
            if let Err(err) = std::fs::remove_file(&legacy) {
                warn!("清理旧版 LaunchAgent plist 失败: {err}");
            } else {
                info!(plist = %legacy.display(), "已清理旧版 CloudDrive RS LaunchAgent 配置");
            }
        }
    }
}

pub fn is_launch_agent_installed() -> bool {
    cfg!(target_os = "macos") && launch_agent_plist_path().is_file()
}

/// 将开机后台微内核自启状态同步至 macOS 用户级 `LaunchAgent`
///
/// 关键保护：
/// - 启动参数固定附加 `--background`，确保开机静默进入纯后台微内核不弹窗；
/// - `KeepAlive = false`，确保用户手动彻底退出后台服务后不会被 `launchd` 强行拉起；
/// - `ProcessType = Interactive`，防止 NFS/macFUSE I/O 被 macOS 后台降频限速。
pub fn sync_launch_at_login(enabled: bool) -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = enabled;
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let plist_path = launch_agent_plist_path();
        if enabled {
            cleanup_legacy_launch_agent();
            let exe = std::env::current_exe()
                .map_err(|e| format!("无法获取当前可执行文件路径: {e}"))?;
            write_launch_agent_plist(&plist_path, &exe)?;
            info!(plist = %plist_path.display(), "已开启开机后台微内核自启 (LaunchAgent)");
        } else {
            cleanup_legacy_launch_agent();
            if plist_path.exists() {
                // 尝试向 launchd 卸载（若本次会话尚未通过 launchd 启动则忽略报错）
                let uid = unsafe { libc::geteuid() };
                let target = format!("gui/{uid}/{LAUNCH_AGENT_LABEL}");
                let _ = std::process::Command::new("/bin/launchctl")
                    .args(["bootout", &target])
                    .output();
                if let Err(err) = std::fs::remove_file(&plist_path) {
                    warn!("移除 LaunchAgent plist 失败: {err}");
                    return Err(format!("移除开机自启配置失败: {err}"));
                }
                info!(plist = %plist_path.display(), "已关闭开机后台微内核自启");
            }
        }
        Ok(())
    }
}

pub fn write_launch_agent_plist(plist_path: &Path, exe_path: &Path) -> Result<(), String> {
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建 LaunchAgents 目录失败: {e}"))?;
    }
    let xml = build_launch_agent_plist(exe_path);
    std::fs::write(plist_path, xml).map_err(|e| format!("写入 LaunchAgent plist 失败: {e}"))
}

pub fn build_launch_agent_plist(exe_path: &Path) -> String {
    let exe_escaped = xml_escape(&exe_path.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LAUNCH_AGENT_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe_escaped}</string>
		<string>--background</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<false/>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_agent_plist_is_valid_and_sets_background_no_keepalive() {
        let tmp = std::env::temp_dir().join(format!(
            "cdrs_la_test_{}_{}.plist",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let fake_exe = PathBuf::from("/Applications/SkyDock.app/Contents/MacOS/SkyDock");
        write_launch_agent_plist(&tmp, &fake_exe).expect("write plist");

        let content = std::fs::read_to_string(&tmp).expect("read plist");
        assert!(content.contains("<string>app.skydock.agent</string>"));
        assert!(content.contains("<string>--background</string>"));
        assert!(content.contains("<key>KeepAlive</key>\n\t<false/>"));
        assert!(content.contains("<key>RunAtLoad</key>\n\t<true/>"));

        #[cfg(target_os = "macos")]
        {
            let status = std::process::Command::new("/usr/bin/plutil")
                .args(["-lint", &tmp.display().to_string()])
                .status()
                .expect("run plutil");
            assert!(status.success(), "LaunchAgent plist 必须通过 plutil -lint 校验");
        }

        let _ = std::fs::remove_file(&tmp);
    }
}
