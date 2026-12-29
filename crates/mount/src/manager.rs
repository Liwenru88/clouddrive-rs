use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use tokio::process::Command;
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;
use vfs_core::{OsMountRecord, VfsEngine, VfsError, VfsResult};

use crate::fuse::{mount_fuse_session, probe_fuse_backend, FuseMountHandle};
use crate::model::{
    BackendProbe, CreateOsMountRequest, LanNfsStatus, MountBackendKind, OsMountSession,
    OsMountStatus,
};
use crate::nfs::{
    detect_lan_ipv4_addrs, mount_nfs_session, probe_nfs_backend, start_lan_nfs_server,
    LanNfsHandle, NfsMountHandle,
};
use crate::webdav_mount::{
    mount_webdav_session, probe_webdav_mount_backend, WebDavMountHandle,
};

enum ActiveHandle {
    Nfs(NfsMountHandle),
    Fuse(FuseMountHandle),
    WebDav(WebDavMountHandle),
}

impl ActiveHandle {
    fn endpoint(&self) -> Option<String> {
        match self {
            Self::Nfs(h) => Some(format!("nfs://127.0.0.1:{}/", h.port)),
            Self::Fuse(_) => Some("fuse://local".to_string()),
            Self::WebDav(h) => Some(h.url.clone()),
        }
    }

    async fn unmount(self) -> VfsResult<()> {
        match self {
            Self::Nfs(h) => h.unmount().await,
            Self::Fuse(h) => h.unmount().await,
            Self::WebDav(h) => h.unmount().await,
        }
    }
}

struct LiveSession {
    record: OsMountRecord,
    backend: MountBackendKind,
    handle: ActiveHandle,
}

#[derive(Default)]
struct LanNfsRuntime {
    handle: Option<LanNfsHandle>,
    last_error: Option<String>,
}

/// 统一本地操作系统磁盘/目录挂载管理器（协调方案 1 NFSv3 / 方案 2 macFUSE / 方案 3 WebDAV 与局域网只读 NFSv3 网关）
pub struct LocalMountManager {
    engine: Arc<VfsEngine>,
    active: RwLock<HashMap<String, LiveSession>>,
    lan_nfs: RwLock<LanNfsRuntime>,
}

impl LocalMountManager {
    pub fn new(engine: Arc<VfsEngine>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            active: RwLock::new(HashMap::new()),
            lan_nfs: RwLock::new(LanNfsRuntime::default()),
        })
    }

    /// 按系统设置热同步局域网只读 NFSv3 共享网关状态（支持无需重启应用的即时启停与端口/云盘切换）
    pub async fn sync_lan_nfs_from_settings(&self) -> LanNfsStatus {
        let settings = self.engine.get_performance_settings().await;
        let port = if settings.lan_nfs_port == 0 {
            2049
        } else {
            settings.lan_nfs_port
        };

        let mut rt = self.lan_nfs.write().await;
        if !settings.lan_nfs_enabled {
            if let Some(handle) = rt.handle.take() {
                info!(port = handle.port, "正在停止局域网只读 NFSv3 共享网关");
                handle.stop();
            }
            rt.last_error = None;
            drop(rt);
            return self.lan_nfs_status().await;
        }

        let already_matches = rt
            .handle
            .as_ref()
            .map(|h| h.port == port && h.source_mount_id == settings.lan_nfs_mount_id)
            .unwrap_or(false);
        if already_matches {
            drop(rt);
            return self.lan_nfs_status().await;
        }

        if let Some(old) = rt.handle.take() {
            old.stop();
        }

        match start_lan_nfs_server(
            Arc::clone(&self.engine),
            settings.lan_nfs_mount_id.clone(),
            port,
        )
        .await
        {
            Ok(handle) => {
                rt.handle = Some(handle);
                rt.last_error = None;
            }
            Err(err) => {
                warn!("启动局域网只读 NFSv3 共享网关失败: {err}");
                rt.last_error = Some(err.to_string());
            }
        }
        drop(rt);
        self.lan_nfs_status().await
    }

    /// 返回局域网只读 NFSv3 共享网关的实时状态、局域网 IP 及一键复制连接串
    pub async fn lan_nfs_status(&self) -> LanNfsStatus {
        let settings = self.engine.get_performance_settings().await;
        let rt = self.lan_nfs.read().await;
        let running = rt.handle.is_some();
        let active_port = rt
            .handle
            .as_ref()
            .map(|h| h.port)
            .unwrap_or(if settings.lan_nfs_port == 0 {
                2049
            } else {
                settings.lan_nfs_port
            });
        let lan_ips = detect_lan_ipv4_addrs();
        let effective_ips = if lan_ips.is_empty() {
            vec!["127.0.0.1".to_string()]
        } else {
            lan_ips.clone()
        };
        let export_urls = effective_ips
            .iter()
            .map(|ip| format!("nfs://{ip}:{active_port}/"))
            .collect();
        let mount_commands = effective_ips
            .iter()
            .map(|ip| {
                format!(
                    "mount -t nfs -o vers=3,tcp,nolock,ro,port={active_port},mountport={active_port} {ip}:/ /mnt/skydock"
                )
            })
            .collect();

        LanNfsStatus {
            enabled: settings.lan_nfs_enabled,
            running,
            port: active_port,
            source_mount_id: settings.lan_nfs_mount_id,
            read_only: true,
            lan_ips,
            export_urls,
            mount_commands,
            error: rt.last_error.clone(),
        }
    }

    /// 实时探测三种本地挂载后端在当前宿主机的可用状态
    pub fn probe_backends(&self) -> Vec<BackendProbe> {
        vec![
            probe_nfs_backend(),
            probe_fuse_backend(),
            probe_webdav_mount_backend(),
        ]
    }

    /// 列出全部已持久化及当前活跃的本地目录挂载会话
    pub async fn list_sessions(&self) -> VfsResult<Vec<OsMountSession>> {
        let saved = self.engine.list_os_mount_records().await?;
        let active_guard = self.active.read().await;
        let mut sessions = Vec::with_capacity(saved.len());

        for rec in saved {
            let backend =
                MountBackendKind::from_str_id(&rec.backend).unwrap_or(MountBackendKind::Nfs);
            if let Some(live) = active_guard.get(&rec.id) {
                sessions.push(OsMountSession {
                    id: rec.id,
                    source_mount_id: rec.source_mount_id,
                    backend,
                    local_dir: rec.local_dir,
                    volume_name: rec.volume_name,
                    read_only: rec.read_only,
                    auto_mount: rec.auto_mount,
                    ignore_macos_junk: rec.ignore_macos_junk,
                    allow_other: rec.allow_other,
                    status: OsMountStatus::Mounted,
                    detail: "已挂载并在线服务".to_string(),
                    endpoint: live.handle.endpoint(),
                    created_at: rec.created_at,
                    updated_at: rec.updated_at,
                });
            } else {
                sessions.push(OsMountSession {
                    id: rec.id,
                    source_mount_id: rec.source_mount_id,
                    backend,
                    local_dir: rec.local_dir,
                    volume_name: rec.volume_name,
                    read_only: rec.read_only,
                    auto_mount: rec.auto_mount,
                    ignore_macos_junk: rec.ignore_macos_junk,
                    allow_other: rec.allow_other,
                    status: OsMountStatus::Unmounted,
                    detail: "未挂载".to_string(),
                    endpoint: None,
                    created_at: rec.created_at,
                    updated_at: rec.updated_at,
                });
            }
        }

        // 若存在仅运行时创建的临时会话（如 CLI 参数），同样返回
        for (id, live) in active_guard.iter() {
            if !sessions.iter().any(|s| &s.id == id) {
                sessions.push(OsMountSession {
                    id: live.record.id.clone(),
                    source_mount_id: live.record.source_mount_id.clone(),
                    backend: live.backend,
                    local_dir: live.record.local_dir.clone(),
                    volume_name: live.record.volume_name.clone(),
                    read_only: live.record.read_only,
                    auto_mount: live.record.auto_mount,
                    ignore_macos_junk: live.record.ignore_macos_junk,
                    allow_other: live.record.allow_other,
                    status: OsMountStatus::Mounted,
                    detail: "已挂载（运行时会话）".to_string(),
                    endpoint: live.handle.endpoint(),
                    created_at: live.record.created_at,
                    updated_at: live.record.updated_at,
                });
            }
        }

        Ok(sessions)
    }

    /// 校验目标路径并立即挂载到本地目录
    pub async fn mount(&self, req: CreateOsMountRequest) -> VfsResult<OsMountSession> {
        self.mount_with_options(req, true).await
    }

    /// 创建本地挂载会话，`persist = false` 适用于 CLI 临时演示挂载
    pub async fn mount_with_options(
        &self,
        req: CreateOsMountRequest,
        persist: bool,
    ) -> VfsResult<OsMountSession> {
        let local_path = validate_and_prepare_mount_dir(&req.local_dir)?;
        let local_dir_str = local_path.to_string_lossy().to_string();

        // 防重入校验：避免同一本地目录被重复挂载
        {
            let active_guard = self.active.read().await;
            if active_guard
                .values()
                .any(|s| s.record.local_dir == local_dir_str)
            {
                return Err(VfsError::AlreadyExists(format!(
                    "本地目录已被挂载: {local_dir_str}"
                )));
            }
        }

        // 校验指定云盘挂载点存在
        let default_vol_name = if let Some(ref src_id) = req.source_mount_id {
            let cfg = self.engine.get_mount(src_id).await?;
            cfg.name
        } else {
            "SkyDock".to_string()
        };
        let volume_name = req
            .volume_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_vol_name);

        let handle = match req.backend {
            MountBackendKind::Nfs => {
                let h = mount_nfs_session(
                    Arc::clone(&self.engine),
                    req.source_mount_id.clone(),
                    local_path.clone(),
                    req.read_only,
                    req.ignore_macos_junk,
                )
                .await?;
                ActiveHandle::Nfs(h)
            }
            MountBackendKind::Fuse => {
                let h = mount_fuse_session(
                    Arc::clone(&self.engine),
                    req.source_mount_id.clone(),
                    local_path.clone(),
                    volume_name.clone(),
                    req.read_only,
                    req.ignore_macos_junk,
                    req.allow_other,
                )
                .await?;
                ActiveHandle::Fuse(h)
            }
            MountBackendKind::WebDavMount => {
                let h = mount_webdav_session(
                    Arc::clone(&self.engine),
                    req.source_mount_id.clone(),
                    local_path.clone(),
                    volume_name.clone(),
                    req.read_only,
                )
                .await?;
                ActiveHandle::WebDav(h)
            }
            other => {
                return Err(VfsError::Unsupported(format!(
                    "后端 {} 不支持直接本地目录挂载",
                    other.as_str()
                )));
            }
        };

        let now = Utc::now();
        let record = OsMountRecord {
            id: Uuid::new_v4().to_string(),
            source_mount_id: req.source_mount_id,
            backend: req.backend.as_str().to_string(),
            local_dir: local_dir_str.clone(),
            volume_name: volume_name.clone(),
            read_only: req.read_only,
            auto_mount: req.auto_mount,
            ignore_macos_junk: req.ignore_macos_junk,
            allow_other: req.allow_other,
            created_at: now,
            updated_at: now,
        };

        if persist {
            self.engine.save_os_mount_record(&record).await?;
        }

        let endpoint = handle.endpoint();
        let session = OsMountSession {
            id: record.id.clone(),
            source_mount_id: record.source_mount_id.clone(),
            backend: req.backend,
            local_dir: local_dir_str,
            volume_name,
            read_only: record.read_only,
            auto_mount: record.auto_mount,
            ignore_macos_junk: record.ignore_macos_junk,
            allow_other: record.allow_other,
            status: OsMountStatus::Mounted,
            detail: "已挂载并在线服务".to_string(),
            endpoint,
            created_at: now,
            updated_at: now,
        };

        let mut active_guard = self.active.write().await;
        active_guard.insert(
            record.id.clone(),
            LiveSession {
                record: record.clone(),
                backend: req.backend,
                handle,
            },
        );
        drop(active_guard);

        self.engine.emit_event(vfs_core::VfsEvent::MountChanged {
            mount_id: record.id,
            action: "os_mounted".to_string(),
        });

        Ok(session)
    }

    /// 卸载指定 ID 的本地目录挂载并移除记录
    pub async fn unmount(&self, id: &str) -> VfsResult<()> {
        let live = {
            let mut guard = self.active.write().await;
            guard.remove(id)
        };

        if let Some(session) = live {
            session.handle.unmount().await?;
        }

        let _ = self.engine.delete_os_mount_record(id).await?;
        self.engine.emit_event(vfs_core::VfsEvent::MountChanged {
            mount_id: id.to_string(),
            action: "os_unmounted".to_string(),
        });
        Ok(())
    }

    /// 启动时恢复所有标记为 `auto_mount = true` 的本地目录挂载
    pub async fn restore_auto_mounts(&self) {
        let Ok(records) = self.engine.list_os_mount_records().await else {
            return;
        };
        for rec in records {
            if !rec.auto_mount {
                continue;
            }
            let Some(backend) = MountBackendKind::from_str_id(&rec.backend) else {
                continue;
            };
            let req = CreateOsMountRequest {
                source_mount_id: rec.source_mount_id.clone(),
                backend,
                local_dir: rec.local_dir.clone(),
                volume_name: Some(rec.volume_name.clone()),
                read_only: rec.read_only,
                auto_mount: true,
                ignore_macos_junk: rec.ignore_macos_junk,
                allow_other: rec.allow_other,
            };
            // 先移除旧记录避免 UNIQUE(local_dir) 冲突，重新挂起
            let _ = self.engine.delete_os_mount_record(&rec.id).await;
            if let Err(err) = self.mount(req).await {
                warn!(dir = %rec.local_dir, "自动恢复本地挂载失败: {err}");
            }
        }
        // 启动时按配置自动拉起局域网只读 NFSv3 共享网关
        let _ = self.sync_lan_nfs_from_settings().await;
    }

    /// 优雅退出时卸载全部活跃本地挂载点并关闭局域网 NFSv3 共享，防止留下僵尸挂载目录
    pub async fn unmount_all(&self) {
        if let Some(handle) = self.lan_nfs.write().await.handle.take() {
            info!(port = handle.port, "退出停止局域网只读 NFSv3 共享网关");
            handle.stop();
        }
        let sessions: Vec<LiveSession> = {
            let mut guard = self.active.write().await;
            guard.drain().map(|(_, v)| v).collect()
        };
        for session in sessions {
            info!(dir = %session.record.local_dir, "正在卸载本地挂载目录");
            if let Err(err) = session.handle.unmount().await {
                warn!(dir = %session.record.local_dir, "退出卸载本地目录失败: {err}");
            }
        }
    }
}

/// 展开 `~` 并执行安全守卫校验（禁止覆盖系统关键目录与非空目录）
pub fn validate_and_prepare_mount_dir(raw_dir: &str) -> VfsResult<PathBuf> {
    let trimmed = raw_dir.trim();
    if trimmed.is_empty() {
        return Err(VfsError::InvalidPath("本地挂载目录不能为空".to_string()));
    }

    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var("HOME")
            .map_err(|_| VfsError::Config("无法解析 $HOME 环境变量".to_string()))?;
        PathBuf::from(home).join(rest)
    } else if trimmed == "~" {
        return Err(VfsError::InvalidPath(
            "禁止直接挂载到用户主目录本身，请指定子目录如 ~/QuarkDrive".to_string(),
        ));
    } else {
        PathBuf::from(trimmed)
    };

    if !expanded.is_absolute() {
        return Err(VfsError::InvalidPath(format!(
            "请使用绝对路径或 ~/ 开头路径: {trimmed}"
        )));
    }

    let path_str = expanded.to_string_lossy();
    let forbidden = [
        "/",
        "/System",
        "/Library",
        "/Applications",
        "/usr",
        "/bin",
        "/sbin",
        "/etc",
        "/var",
        "/Users",
        "/Volumes",
    ];
    if forbidden.contains(&path_str.as_ref()) {
        return Err(VfsError::InvalidPath(format!(
            "安全保护：禁止直接挂载到系统目录 {path_str}"
        )));
    }
    if let Ok(home) = std::env::var("HOME") {
        if path_str == home {
            return Err(VfsError::InvalidPath(
                "安全保护：禁止直接挂载到用户主目录本身，请指定空子目录".to_string(),
            ));
        }
    }

    if expanded.exists() {
        if !expanded.is_dir() {
            return Err(VfsError::InvalidPath(format!(
                "目标路径已存在且不是目录: {path_str}"
            )));
        }
        let mut entries = std::fs::read_dir(&expanded)?;
        if entries.next().is_some() {
            return Err(VfsError::InvalidPath(format!(
                "目标目录非空，为避免遮挡已有本地文件请指定空目录或新目录名: {path_str}"
            )));
        }
    } else {
        std::fs::create_dir_all(&expanded)?;
    }

    Ok(expanded)
}

/// 调用操作系统卸载命令，macOS 在普通 umount 失败时自动回退 `diskutil unmount force`
pub async fn unmount_os_path(path: &Path) -> VfsResult<()> {
    let out = Command::new("/sbin/umount").arg(path).output().await;
    if let Ok(ref res) = out {
        if res.status.success() {
            return Ok(());
        }
    }

    #[cfg(target_os = "macos")]
    {
        let fallback = Command::new("/usr/sbin/diskutil")
            .args(["unmount", "force"])
            .arg(path)
            .output()
            .await?;
        if fallback.status.success() {
            return Ok(());
        }
        let err1 = out
            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
            .unwrap_or_default();
        let err2 = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
        return Err(VfsError::Internal(format!(
            "卸载本地挂载点 {} 失败: umount=({err1}); diskutil=({err2})",
            path.display()
        )));
    }

    #[cfg(not(target_os = "macos"))]
    {
        let err1 = out
            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
            .unwrap_or_else(|e| e.to_string());
        Err(VfsError::Internal(format!(
            "卸载本地挂载点 {} 失败: {err1}",
            path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::validate_and_prepare_mount_dir;

    #[test]
    fn rejects_system_and_non_empty_dirs() {
        assert!(validate_and_prepare_mount_dir("/").is_err());
        assert!(validate_and_prepare_mount_dir("/System").is_err());
        assert!(validate_and_prepare_mount_dir("~").is_err());
        assert!(validate_and_prepare_mount_dir("relative/path").is_err());
    }
}
