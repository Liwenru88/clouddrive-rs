use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::process::Command;
use tracing::info;
use vfs_core::{VfsEngine, VfsError, VfsResult};

use crate::manager::unmount_os_path;
use crate::model::{BackendProbe, MountBackendKind};

/// 探测本机 WebDAV 本地目录挂载能力（macOS 原生自带 /sbin/mount_webdav）
pub fn probe_webdav_mount_backend() -> BackendProbe {
    #[cfg(target_os = "macos")]
    {
        let exists = Path::new("/sbin/mount_webdav").exists();
        BackendProbe {
            backend: MountBackendKind::WebDavMount,
            label: "方案 3 · WebDAV 本地目录挂载".to_string(),
            available: exists,
            requires_driver: false,
            summary: if exists {
                "复用内置 /dav/ 网关 + macOS 原生 mount_webdav，零驱动零依赖，适合快速浏览与跨端兜底。".to_string()
            } else {
                "未找到 /sbin/mount_webdav".to_string()
            },
            install_hint: None,
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        BackendProbe {
            backend: MountBackendKind::WebDavMount,
            label: "方案 3 · WebDAV 本地目录挂载".to_string(),
            available: false,
            requires_driver: false,
            summary: "非 macOS 平台请直接通过内置 WebDAV 地址（/dav/）在文件管理器或 davfs2 挂载。"
                .to_string(),
            install_hint: None,
        }
    }
}

/// 活跃的 WebDAV 本地挂载句柄
pub struct WebDavMountHandle {
    pub url: String,
    pub local_dir: PathBuf,
}

impl WebDavMountHandle {
    pub async fn unmount(self) -> VfsResult<()> {
        unmount_os_path(&self.local_dir).await
    }
}

/// 调用 macOS `/sbin/mount_webdav` 将内置 `/dav/` 网关挂载到本地目录
pub async fn mount_webdav_session(
    engine: Arc<VfsEngine>,
    source_mount_id: Option<String>,
    local_dir: PathBuf,
    volume_name: String,
    read_only: bool,
) -> VfsResult<WebDavMountHandle> {
    let endpoints = engine.get_endpoints().await;
    let base_dav = endpoints.webdav_endpoint.trim_end_matches('/');

    let dav_url = match source_mount_id {
        Some(ref id) => {
            let cfg = engine.get_mount(id).await?;
            let rel = cfg.mount_path.trim_start_matches('/');
            format!("{base_dav}/{rel}/")
        }
        None => format!("{base_dav}/"),
    };

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/sbin/mount_webdav");
        // -S 避免在后台或无头模式下弹出交互式认证对话框阻塞进程
        cmd.arg("-S");
        if read_only {
            cmd.args(["-o", "rdonly"]);
        }
        cmd.args(["-v", &volume_name, &dav_url]).arg(&local_dir);

        let output = cmd.output().await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let code = output.status.code().unwrap_or(-1);
            return Err(VfsError::Internal(format!(
                "执行 /sbin/mount_webdav 挂载 {dav_url} 失败 (exit={code}): {stderr} {stdout}"
            )));
        }

        info!(url = %dav_url, dir = %local_dir.display(), "WebDAV 本地目录挂载成功");
        Ok(WebDavMountHandle {
            url: dav_url,
            local_dir,
        })
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (volume_name, read_only, local_dir);
        Err(VfsError::Unsupported(format!(
            "当前系统未支持自动调用 mount_webdav，请直接挂载 WebDAV 地址: {dav_url}"
        )))
    }
}
