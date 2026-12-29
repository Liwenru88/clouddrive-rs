pub mod fuse;
pub mod inode;
pub mod manager;
pub mod model;
pub mod nfs;
pub mod noise_filter;
pub mod staging;
pub mod webdav_mount;

pub use manager::{unmount_os_path, validate_and_prepare_mount_dir, LocalMountManager};
pub use model::{
    BackendProbe, CreateOsMountRequest, LanNfsStatus, MountBackendKind, OsMountSession,
    OsMountStatus,
};

/// 检测当前构建与宿主环境支持的挂载方式列表（用于 `/api/v1/status` 摘要）
pub fn available_backends() -> Vec<MountBackendKind> {
    let mut backends = vec![MountBackendKind::WebDavGateway];

    if nfs::probe_nfs_backend().available {
        backends.push(MountBackendKind::Nfs);
    }
    if fuse::probe_fuse_backend().available {
        backends.push(MountBackendKind::Fuse);
    }
    if webdav_mount::probe_webdav_mount_backend().available {
        backends.push(MountBackendKind::WebDavMount);
    }

    #[cfg(target_os = "macos")]
    {
        backends.push(MountBackendKind::MacOsFileProviderGrpc);
    }

    backends
}
