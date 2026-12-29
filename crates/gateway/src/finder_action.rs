use std::path::{Path, PathBuf};

use axum::http::{header, HeaderMap};
use tracing::{info, warn};
use uuid::Uuid;
use vfs_core::{FinderQuickActionStatus, SystemPerformanceSettings, VfsError, VfsResult};

pub const FINDER_SERVICE_NAME: &str = "上传到 SkyDock";
const LEGACY_FINDER_SERVICE_NAME: &str = "上传到 CloudDrive RS";
pub const LOCAL_TOKEN_HEADER: &str = "x-skydock-token";
pub const LEGACY_LOCAL_TOKEN_HEADER: &str = "x-clouddrive-token";

/// 在 `<data_dir>` 下初始化或读取本机防 CSRF 密钥（权限 `0600`）并同步写入当前运行时监听地址，
/// 供访达 Quick Action 脚本免认证弹窗安全调用本机回环接口。
pub fn ensure_local_runtime_files(data_dir: &Path, http_endpoint: &str) -> VfsResult<String> {
    std::fs::create_dir_all(data_dir)?;
    let token_path = data_dir.join("local_token");
    let token = if let Ok(existing) = std::fs::read_to_string(&token_path) {
        let trimmed = existing.trim().to_string();
        if trimmed.len() >= 32 {
            trimmed
        } else {
            generate_and_write_secret(&token_path)?
        }
    } else {
        generate_and_write_secret(&token_path)?
    };
    enforce_owner_only_perms(&token_path);

    let endpoint_path = data_dir.join("runtime_endpoint");
    std::fs::write(&endpoint_path, http_endpoint.trim_end_matches('/'))?;
    enforce_owner_only_perms(&endpoint_path);

    Ok(token)
}

fn generate_and_write_secret(path: &Path) -> VfsResult<String> {
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    std::fs::write(path, &token)?;
    enforce_owner_only_perms(path);
    Ok(token)
}

fn enforce_owner_only_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// 校验本地敏感写接口请求头：必须携带正确的 `X-SkyDock-Token`（兼容旧 `X-CloudDrive-Token`），且不得来自跨站外部网页 `Origin`
pub fn verify_local_request(expected_token: &str, headers: &HeaderMap) -> VfsResult<()> {
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !is_trusted_loopback_origin(origin) {
            return Err(VfsError::AuthExpired(format!(
                "拒绝跨站 Origin 访问本地路径上传接口: {origin}"
            )));
        }
    }
    let provided = headers
        .get(LOCAL_TOKEN_HEADER)
        .or_else(|| headers.get(LEGACY_LOCAL_TOKEN_HEADER))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if provided.is_empty() || !constant_time_eq(provided.as_bytes(), expected_token.as_bytes()) {
        return Err(VfsError::AuthExpired(
            "缺少或无效的 X-SkyDock-Token，已拦截本地路径上传请求".to_string(),
        ));
    }
    Ok(())
}

pub fn is_trusted_loopback_origin(origin: &str) -> bool {
    let lower = origin.trim().to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("https://127.0.0.1")
        || lower.starts_with("https://localhost")
        || lower == "tauri://localhost"
        || lower == "http://tauri.localhost"
        || lower == "https://tauri.localhost"
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn workflow_bundle_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join("Library")
        .join("Services")
        .join(format!("{FINDER_SERVICE_NAME}.workflow"))
}

pub fn get_quick_action_status(perf: &SystemPerformanceSettings) -> FinderQuickActionStatus {
    let path = workflow_bundle_path();
    let supported = cfg!(target_os = "macos");
    let installed = supported
        && path.join("Contents/Info.plist").is_file()
        && path.join("Contents/document.wflow").is_file();
    FinderQuickActionStatus {
        supported,
        installed,
        service_name: FINDER_SERVICE_NAME.to_string(),
        workflow_path: path.display().to_string(),
        upload_mode: perf.finder_upload_mode,
        default_mount_id: perf.finder_default_mount_id.clone(),
        default_dir: perf.finder_default_dir.clone(),
    }
}

fn legacy_workflow_bundle_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join("Library")
        .join("Services")
        .join(format!("{LEGACY_FINDER_SERVICE_NAME}.workflow"))
}

fn cleanup_legacy_workflow() {
    let legacy = legacy_workflow_bundle_path();
    if legacy.exists() {
        if let Err(err) = std::fs::remove_dir_all(&legacy) {
            warn!(workflow = %legacy.display(), "清理旧版访达右键菜单失败: {err}");
        } else {
            info!(workflow = %legacy.display(), "已清理旧版访达右键菜单「{LEGACY_FINDER_SERVICE_NAME}」");
        }
    }
}

/// 生成并安装 macOS 原生访达右键 Quick Action（`.workflow`），并调用 `pbs -update` 即时生效
pub fn install_quick_action(
    data_dir: &Path,
    perf: &SystemPerformanceSettings,
) -> VfsResult<FinderQuickActionStatus> {
    if !cfg!(target_os = "macos") {
        return Err(VfsError::Unsupported(
            "访达右键 Quick Action 仅支持 macOS 平台".to_string(),
        ));
    }
    cleanup_legacy_workflow();
    let bundle = workflow_bundle_path();
    write_workflow_bundle(&bundle, data_dir)?;
    refresh_macos_services_menu();
    info!(workflow = %bundle.display(), "已安装 macOS 访达右键菜单「{FINDER_SERVICE_NAME}」");
    Ok(get_quick_action_status(perf))
}

/// 卸载 macOS 访达右键 Quick Action 并刷新系统服务缓存
pub fn uninstall_quick_action(
    perf: &SystemPerformanceSettings,
) -> VfsResult<FinderQuickActionStatus> {
    if !cfg!(target_os = "macos") {
        return Err(VfsError::Unsupported(
            "访达右键 Quick Action 仅支持 macOS 平台".to_string(),
        ));
    }
    cleanup_legacy_workflow();
    let bundle = workflow_bundle_path();
    if bundle.exists() {
        std::fs::remove_dir_all(&bundle)?;
    }
    refresh_macos_services_menu();
    info!(workflow = %bundle.display(), "已卸载 macOS 访达右键菜单「{FINDER_SERVICE_NAME}」");
    Ok(get_quick_action_status(perf))
}

/// 将 Automator `.workflow` 包写入目标路径（抽离便于单元测试在临时目录中验证 plist 与脚本生成）
pub fn write_workflow_bundle(bundle_dir: &Path, data_dir: &Path) -> VfsResult<()> {
    let contents_dir = bundle_dir.join("Contents");
    std::fs::create_dir_all(&contents_dir)?;

    let info_plist = build_info_plist();
    let wflow = build_document_wflow(data_dir);
    std::fs::write(contents_dir.join("Info.plist"), info_plist)?;
    std::fs::write(contents_dir.join("document.wflow"), wflow)?;
    Ok(())
}

fn refresh_macos_services_menu() {
    #[cfg(target_os = "macos")]
    {
        let res = std::process::Command::new("/System/Library/CoreServices/pbs")
            .arg("-update")
            .output();
        if let Err(err) = res {
            warn!("刷新 macOS 服务菜单缓存失败（不影响下次访达打开生效）: {err}");
        }
    }
}

/// 安全发送 macOS 原生系统通知（通过 argv 传参给 JXA，彻底避免引号/特殊字符注入）
pub fn send_macos_notification(title: &str, message: &str) {
    #[cfg(target_os = "macos")]
    {
        let title = title.to_string();
        let message = message.to_string();
        tokio::spawn(async move {
            let script = r#"function run(argv) {
  var app = Application.currentApplication();
  app.includeStandardAdditions = true;
  app.displayNotification(argv[1], { withTitle: argv[0] });
}"#;
            let _ = tokio::process::Command::new("/usr/bin/osascript")
                .args(["-l", "JavaScript", "-e", script, "--", &title, &message])
                .output()
                .await;
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (title, message);
    }
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn sh_single_quote(input: &str) -> String {
    format!("'{}'", input.replace('\'', "'\\''"))
}

fn build_info_plist() -> String {
    let service = xml_escape(FINDER_SERVICE_NAME);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>NSServices</key>
	<array>
		<dict>
			<key>NSBackgroundColorName</key>
			<string>background</string>
			<key>NSIconName</key>
			<string>NSActionTemplate</string>
			<key>NSMenuItem</key>
			<dict>
				<key>default</key>
				<string>{service}</string>
			</dict>
			<key>NSMessage</key>
			<string>runWorkflowAsService</string>
			<key>NSRequiredContext</key>
			<dict>
				<key>NSApplicationIdentifier</key>
				<string>com.apple.finder</string>
			</dict>
			<key>NSSendFileTypes</key>
			<array>
				<string>public.item</string>
			</array>
		</dict>
	</array>
</dict>
</plist>
"#
    )
}

fn build_document_wflow(data_dir: &Path) -> String {
    let quoted_data_dir = sh_single_quote(&data_dir.display().to_string());
    // 使用 macOS 内置 /usr/bin/osascript (JXA) 序列化路径数组与弹窗通知，零 Python/Xcode 外部依赖
    let script = format!(
        r#"DATA_DIR={quoted_data_dir}
TOKEN_FILE="$DATA_DIR/local_token"
ENDPOINT_FILE="$DATA_DIR/runtime_endpoint"

notify() {{
  /usr/bin/osascript -l JavaScript -e 'function run(argv){{var a=Application.currentApplication();a.includeStandardAdditions=true;a.displayNotification(argv[1],{{withTitle:argv[0]}});}}' -- "上传到 SkyDock" "$1" >/dev/null 2>&1 || true
}}

if [ "$#" -eq 0 ]; then
  exit 0
fi

if [ ! -f "$TOKEN_FILE" ]; then
  notify "未检测到运行凭据，请先打开 SkyDock 应用后再试。"
  exit 0
fi

TOKEN=$(/bin/cat "$TOKEN_FILE" | /usr/bin/tr -d '\r\n')
ENDPOINT="http://127.0.0.1:19798"
if [ -f "$ENDPOINT_FILE" ]; then
  READ_EP=$(/bin/cat "$ENDPOINT_FILE" | /usr/bin/tr -d '\r\n')
  if [ -n "$READ_EP" ]; then
    ENDPOINT="$READ_EP"
  fi
fi

PAYLOAD=$(/usr/bin/osascript -l JavaScript -e 'function run(argv){{return JSON.stringify({{local_paths: argv}});}}' -- "$@")
RESP=$(/usr/bin/curl -sS --max-time 10 -w "\n%{{http_code}}" \
  -H "Content-Type: application/json" \
  -H "X-SkyDock-Token: $TOKEN" \
  -X POST \
  --data-binary "$PAYLOAD" \
  "$ENDPOINT/api/v1/integrations/finder-intake" 2>&1)

if [ $? -ne 0 ]; then
  notify "SkyDock 未运行，请先启动应用后再使用右键上传。"
  exit 0
fi

HTTP_CODE=$(printf "%s" "$RESP" | /usr/bin/tail -n 1)
BODY=$(printf "%s" "$RESP" | /usr/bin/sed '$d')

if [ "$HTTP_CODE" -ge 200 ] && [ "$HTTP_CODE" -lt 300 ]; then
  MSG=$(/usr/bin/osascript -l JavaScript -e 'function run(argv){{try{{var o=JSON.parse(argv[0]);return o.message||"";}}catch(e){{return "";}}}}' -- "$BODY" 2>/dev/null)
  if [ -n "$MSG" ]; then
    notify "$MSG"
  fi
else
  ERR=$(/usr/bin/osascript -l JavaScript -e 'function run(argv){{try{{var o=JSON.parse(argv[0]);return o.error||argv[0];}}catch(e){{return argv[0];}}}}' -- "$BODY" 2>/dev/null)
  notify "右键上传失败：$ERR"
fi
"#
    );

    let escaped_script = xml_escape(&script);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AMApplicationBuild</key>
	<string>523</string>
	<key>AMApplicationVersion</key>
	<string>2.10</string>
	<key>AMDocumentVersion</key>
	<string>2</string>
	<key>actions</key>
	<array>
		<dict>
			<key>action</key>
			<dict>
				<key>AMAccepts</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Optional</key>
					<true/>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.path</string>
					</array>
				</dict>
				<key>AMActionVersion</key>
				<string>2.0.3</string>
				<key>AMApplication</key>
				<array>
					<string>Automator</string>
				</array>
				<key>AMParameterProperties</key>
				<dict>
					<key>COMMAND_STRING</key>
					<dict/>
					<key>CheckedForUserDefaultShell</key>
					<dict/>
					<key>inputMethod</key>
					<dict/>
					<key>shell</key>
					<dict/>
					<key>source</key>
					<dict/>
				</dict>
				<key>AMProvides</key>
				<dict>
					<key>Container</key>
					<string>List</string>
					<key>Types</key>
					<array>
						<string>com.apple.cocoa.string</string>
					</array>
				</dict>
				<key>ActionBundlePath</key>
				<string>/System/Library/Automator/Run Shell Script.action</string>
				<key>ActionName</key>
				<string>Run Shell Script</string>
				<key>ActionParameters</key>
				<dict>
					<key>COMMAND_STRING</key>
					<string>{escaped_script}</string>
					<key>CheckedForUserDefaultShell</key>
					<true/>
					<key>inputMethod</key>
					<integer>1</integer>
					<key>shell</key>
					<string>/bin/zsh</string>
					<key>source</key>
					<string></string>
				</dict>
				<key>BundleIdentifier</key>
				<string>com.apple.RunShellScript</string>
				<key>CFBundleVersion</key>
				<string>2.0.3</string>
				<key>CanShowSelectedItemsWhenRun</key>
				<false/>
				<key>CanShowWhenRun</key>
				<true/>
				<key>Category</key>
				<array>
					<string>AMCategoryUtilities</string>
				</array>
				<key>Class Name</key>
				<string>RunShellScriptAction</string>
				<key>InputUUID</key>
				<string>91A8C331-69B2-4F5F-B6A2-6F0C4C7B1001</string>
				<key>Keywords</key>
				<array>
					<string>Shell</string>
					<string>Script</string>
				</array>
				<key>OutputUUID</key>
				<string>91A8C331-69B2-4F5F-B6A2-6F0C4C7B1002</string>
				<key>UUID</key>
				<string>91A8C331-69B2-4F5F-B6A2-6F0C4C7B1003</string>
				<key>UnlocalizedApplications</key>
				<array>
					<string>Automator</string>
				</array>
			</dict>
		</dict>
	</array>
	<key>connectors</key>
	<dict/>
	<key>workflowMetaData</key>
	<dict>
		<key>applicationBundleID</key>
		<string>com.apple.finder</string>
		<key>applicationBundleIDsByPath</key>
		<dict>
			<key>/System/Library/CoreServices/Finder.app</key>
			<string>com.apple.finder</string>
		</dict>
		<key>applicationPath</key>
		<string>/System/Library/CoreServices/Finder.app</string>
		<key>applicationPaths</key>
		<array>
			<string>/System/Library/CoreServices/Finder.app</string>
		</array>
		<key>inputTypeIdentifier</key>
		<string>com.apple.Automator.fileSystemObject</string>
		<key>outputTypeIdentifier</key>
		<string>com.apple.Automator.nothing</string>
		<key>presentationMode</key>
		<integer>15</integer>
		<key>processesInput</key>
		<integer>0</integer>
		<key>serviceApplicationBundleID</key>
		<string>com.apple.finder</string>
		<key>serviceApplicationPath</key>
		<string>/System/Library/CoreServices/Finder.app</string>
		<key>serviceInputTypeIdentifier</key>
		<string>com.apple.Automator.fileSystemObject</string>
		<key>serviceOutputTypeIdentifier</key>
		<string>com.apple.Automator.nothing</string>
		<key>serviceProcessesInput</key>
		<integer>0</integer>
		<key>systemImageName</key>
		<string>NSActionTemplate</string>
		<key>useAutomaticInputType</key>
		<integer>0</integer>
		<key>workflowTypeIdentifier</key>
		<string>com.apple.Automator.servicesMenu</string>
	</dict>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn local_token_and_origin_csrf_guard_works() {
        let tmp = std::env::temp_dir().join(format!("cdrs_tok_test_{}", Uuid::new_v4()));
        let token = ensure_local_runtime_files(&tmp, "http://127.0.0.1:19798").expect("init");
        assert!(token.len() >= 32);
        // 再次加载应复用同一密钥
        let token2 = ensure_local_runtime_files(&tmp, "http://127.0.0.1:19798").expect("reload");
        assert_eq!(token, token2);

        // 缺少 Token 拒绝
        let empty = HeaderMap::new();
        assert!(verify_local_request(&token, &empty).is_err());

        // 正确 Token + 无 Origin（如 Quick Action curl）放行
        let mut ok_headers = HeaderMap::new();
        ok_headers.insert(LOCAL_TOKEN_HEADER, HeaderValue::from_str(&token).unwrap());
        assert!(verify_local_request(&token, &ok_headers).is_ok());

        // 向后兼容旧 X-CloudDrive-Token 请求头
        let mut legacy_headers = HeaderMap::new();
        legacy_headers.insert(
            LEGACY_LOCAL_TOKEN_HEADER,
            HeaderValue::from_str(&token).unwrap(),
        );
        assert!(verify_local_request(&token, &legacy_headers).is_ok());

        // 即使携带 Token，恶意跨站 Origin 仍被拦截
        ok_headers.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert!(verify_local_request(&token, &ok_headers).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn workflow_bundle_generates_valid_plist_structure() {
        let tmp = std::env::temp_dir().join(format!("cdrs_wf_test_{}", Uuid::new_v4()));
        let bundle = tmp.join("上传到 SkyDock.workflow");
        write_workflow_bundle(&bundle, &tmp).expect("write workflow");

        let info = std::fs::read_to_string(bundle.join("Contents/Info.plist")).expect("info");
        let doc = std::fs::read_to_string(bundle.join("Contents/document.wflow")).expect("doc");
        assert!(info.contains("上传到 SkyDock"));
        assert!(info.contains("public.item"));
        assert!(doc.contains("/api/v1/integrations/finder-intake"));
        assert!(doc.contains("X-SkyDock-Token"));

        #[cfg(target_os = "macos")]
        {
            let st1 = std::process::Command::new("/usr/bin/plutil")
                .args(["-lint", &bundle.join("Contents/Info.plist").display().to_string()])
                .status()
                .expect("plutil info");
            assert!(st1.success(), "Info.plist 必须通过 macOS plutil -lint 校验");
            let st2 = std::process::Command::new("/usr/bin/plutil")
                .args(["-lint", &bundle.join("Contents/document.wflow").display().to_string()])
                .status()
                .expect("plutil doc");
            assert!(st2.success(), "document.wflow 必须通过 macOS plutil -lint 校验");
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
