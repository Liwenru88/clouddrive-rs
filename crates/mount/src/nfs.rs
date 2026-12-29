use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::StreamExt;
use nfsserve::nfs::{
    self, fattr3, fileid3, filename3, fsinfo3, ftype3, nfspath3, nfsstat3, nfstime3, post_op_attr,
    sattr3, set_mtime, set_size3, specdata3,
};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use tokio::process::Command;
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};
use vfs_core::{
    split_parent_and_name, ListOptions, NodeKind, ResolvedReadHandle, VfsEngine, VfsError, VfsNode,
    VfsResult,
};

use crate::inode::{InodeTable, VirtualTarget, ROOT_INO};
use crate::manager::unmount_os_path;
use crate::model::{BackendProbe, MountBackendKind};
use crate::noise_filter::is_macos_junk_name;
use crate::staging::WriteStagingStore;

/// 访达 `setattr` 写回 mtime 后的快速提交延时（普通写入防抖由系统性能配置 `upload_delay_ms` 动态控制）
const NFS_SETATTR_FAST_COMMIT: Duration = Duration::from_millis(350);
/// NFS 属性与读元缓存 TTL（大幅减少 macOS smbd 重导出与局域网扫库的重复 stat）
const NFS_META_CACHE_TTL: Duration = Duration::from_secs(30);
/// NFS 活跃读取的滑动前台租约有效期（保证经 NFSv3 / NFSv3->SMB 观影时后台预热稳态让路）
const NFS_READ_LEASE_TTL: Duration = Duration::from_secs(4);

/// 探测本机 NFSv3 挂载能力（macOS 原生自带 /sbin/mount_nfs，免驱动）
pub fn probe_nfs_backend() -> BackendProbe {
    #[cfg(target_os = "macos")]
    {
        let exists = Path::new("/sbin/mount_nfs").exists();
        BackendProbe {
            backend: MountBackendKind::Nfs,
            label: "方案 1 · 本地 NFSv3（免驱动首选）".to_string(),
            available: exists,
            requires_driver: false,
            summary: if exists {
                "纯 Rust NFSv3 服务 + macOS 原生 mount_nfs，无需安装 macFUSE 或 Xcode，支持分块预读与写暂存上传。".to_string()
            } else {
                "未找到 /sbin/mount_nfs".to_string()
            },
            install_hint: None,
        }
    }

    #[cfg(target_os = "linux")]
    {
        let exists =
            Path::new("/sbin/mount.nfs").exists() || Path::new("/usr/sbin/mount.nfs").exists();
        BackendProbe {
            backend: MountBackendKind::Nfs,
            label: "方案 1 · 本地 NFSv3".to_string(),
            available: exists,
            requires_driver: false,
            summary: "纯 Rust NFSv3 服务 + Linux mount.nfs。".to_string(),
            install_hint: (!exists).then(|| "sudo apt install nfs-common".to_string()),
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        BackendProbe {
            backend: MountBackendKind::Nfs,
            label: "方案 1 · 本地 NFSv3".to_string(),
            available: false,
            requires_driver: false,
            summary: "当前操作系统暂不支持自动调用 mount_nfs。".to_string(),
            install_hint: None,
        }
    }
}

/// 活跃的 NFSv3 挂载句柄
pub struct NfsMountHandle {
    pub port: u16,
    pub local_dir: PathBuf,
    staging: Arc<WriteStagingStore>,
    server_abort: AbortHandle,
}

impl NfsMountHandle {
    pub async fn unmount(self) -> VfsResult<()> {
        // 卸载前先冲刷所有待上传的写暂存文件，确保不丢失刚拖入的文件
        self.staging.flush_all().await;
        let unmount_res = unmount_os_path(&self.local_dir).await;
        self.server_abort.abort();
        unmount_res
    }
}

/// 启动内置 NFSv3 服务并调用系统原生 `mount_nfs` 将网盘挂载到 `local_dir`
pub async fn mount_nfs_session(
    engine: Arc<VfsEngine>,
    source_mount_id: Option<String>,
    local_dir: PathBuf,
    read_only: bool,
    ignore_macos_junk: bool,
) -> VfsResult<NfsMountHandle> {
    let inodes = Arc::new(InodeTable::new(source_mount_id));
    let staging = WriteStagingStore::new(Arc::clone(&engine), Arc::clone(&inodes));
    let adapter = VfsNfsAdapter::new(
        engine,
        inodes,
        Arc::clone(&staging),
        read_only,
        ignore_macos_junk,
    );
    let listener = NFSTcpListener::bind("127.0.0.1:0", adapter)
        .await
        .map_err(|e| VfsError::Internal(format!("绑定本地 NFSv3 端口失败: {e}")))?;
    let port = listener.get_listen_port();

    let server_task = tokio::spawn(async move {
        if let Err(err) = listener.handle_forever().await {
            debug!("本地 NFSv3 服务循环结束: {err}");
        }
    });
    let server_abort = server_task.abort_handle();

    if let Err(err) = run_system_mount_nfs(port, &local_dir, read_only).await {
        server_abort.abort();
        return Err(err);
    }

    info!(port, dir = %local_dir.display(), read_only, "本地 NFSv3 目录挂载成功");
    Ok(NfsMountHandle {
        port,
        local_dir,
        staging,
        server_abort,
    })
}

/// 局域网只读 NFSv3 共享网关句柄（绑定 `0.0.0.0:<port>`，强制只读，可随时热停止）
pub struct LanNfsHandle {
    pub port: u16,
    pub source_mount_id: Option<String>,
    server_abort: AbortHandle,
}

impl LanNfsHandle {
    pub fn stop(self) {
        self.server_abort.abort();
    }
}

/// 启动局域网只读 NFSv3 共享网关（绑定 `0.0.0.0:<port>`，强制只读防局域网未认证改删）
pub async fn start_lan_nfs_server(
    engine: Arc<VfsEngine>,
    source_mount_id: Option<String>,
    port: u16,
) -> VfsResult<LanNfsHandle> {
    let inodes = Arc::new(InodeTable::new(source_mount_id.clone()));
    let staging = WriteStagingStore::new(Arc::clone(&engine), Arc::clone(&inodes));
    let adapter = VfsNfsAdapter::new(
        engine,
        inodes,
        staging,
        true, // 局域网 NFSv3 强制只读
        true,
    );
    let bind_addr = format!("0.0.0.0:{port}");
    let listener = NFSTcpListener::bind(&bind_addr, adapter)
        .await
        .map_err(|e| VfsError::Internal(format!("监听局域网 NFSv3 地址 {bind_addr} 失败: {e}")))?;
    let actual_port = listener.get_listen_port();

    let server_task = tokio::spawn(async move {
        if let Err(err) = listener.handle_forever().await {
            debug!("局域网只读 NFSv3 服务循环结束: {err}");
        }
    });

    info!(
        port = actual_port,
        source_mount = ?source_mount_id,
        "局域网只读 NFSv3 共享网关已启动"
    );

    Ok(LanNfsHandle {
        port: actual_port,
        source_mount_id,
        server_abort: server_task.abort_handle(),
    })
}

/// 探测本机非回环局域网 IPv4 地址列表（供 UI 一键复制 `nfs://IP:port/` 与挂载命令）
pub fn detect_lan_ipv4_addrs() -> Vec<String> {
    #[cfg(unix)]
    {
        let mut out = Vec::new();
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs 填充指针链表，随后通过 freeifaddrs 释放
        if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            // SAFETY: 遍历内核返回的有效链表节点
            let ifa = unsafe { &*cur };
            if !ifa.ifa_addr.is_null() {
                let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
                let flags = ifa.ifa_flags as i32;
                let is_up = (flags & libc::IFF_UP) != 0;
                let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
                if is_up && !is_loopback && family == libc::AF_INET {
                    let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                    let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if !ip.is_link_local() && !ip.is_unspecified() {
                        let s = ip.to_string();
                        if !out.contains(&s) {
                            out.push(s);
                        }
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        unsafe { libc::freeifaddrs(ifap) };
        out
    }

    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

async fn run_system_mount_nfs(port: u16, local_dir: &Path, read_only: bool) -> VfsResult<()> {
    #[cfg(target_os = "macos")]
    {
        let ro_suffix = if read_only { ",rdonly" } else { "" };
        // 只读挂载延长内核属性缓存时间（acregmin/acdirmin=30~60s），使经 macOS SMB 重导出时削减 90%+ getattr 风暴
        let attr_cache_opts = if read_only {
            "acregmin=30,acregmax=60,acdirmin=30,acdirmax=60"
        } else {
            "acregmin=5,acregmax=15,acdirmin=5,acdirmax=15"
        };
        // 显式设置 readahead=2 与 rsize=524288（替代 macOS 默认 readahead=16），避免内核预读与 ChunkCache 双层叠加导致中断后拖尾下载
        let candidate_opts = [
            format!(
                "nolocks,locallocks,vers=3,tcp,rsize=524288,wsize=1048576,readahead=2,{attr_cache_opts},port={port},mountport={port},noatime,intr{ro_suffix}"
            ),
            format!(
                "nolocks,vers=3,tcp,rsize=524288,readahead=2,port={port},mountport={port},noatime{ro_suffix}"
            ),
        ];

        let mut last_err = String::new();
        for opts in candidate_opts {
            let output = Command::new("/sbin/mount_nfs")
                .arg("-o")
                .arg(&opts)
                .arg("127.0.0.1:/")
                .arg(local_dir)
                .output()
                .await?;
            if output.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            warn!(opts = %opts, stderr = %stderr, "mount_nfs 尝试失败");
            last_err = stderr;
        }
        return Err(VfsError::Internal(format!(
            "执行 /sbin/mount_nfs 挂载失败: {last_err}"
        )));
    }

    #[cfg(target_os = "linux")]
    {
        let ro_suffix = if read_only { ",ro" } else { "" };
        let opts = format!("nolock,vers=3,tcp,port={port},mountport={port},noatime{ro_suffix}");
        let output = Command::new("mount")
            .args(["-t", "nfs", "-o", &opts, "127.0.0.1:/"])
            .arg(local_dir)
            .output()
            .await?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(VfsError::Internal(format!("执行 mount -t nfs 失败: {stderr}")));
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (port, local_dir, read_only);
        Err(VfsError::Unsupported("当前平台暂不支持自动 mount_nfs".to_string()))
    }
}

struct CachedNfsMeta {
    attr: fattr3,
    resolved: Option<ResolvedReadHandle>,
    lease_id: Option<u64>,
    cached_at: Instant,
}

/// 将 `VfsEngine` + `WriteStagingStore` 适配为 `nfsserve` 的 NFSv3 虚拟文件系统（同时服务本机 SMB 重导出与局域网只读暴露）
struct VfsNfsAdapter {
    engine: Arc<VfsEngine>,
    inodes: Arc<InodeTable>,
    staging: Arc<WriteStagingStore>,
    read_only: bool,
    ignore_macos_junk: bool,
    uid: u32,
    gid: u32,
    meta_cache: Mutex<HashMap<fileid3, CachedNfsMeta>>,
}

impl VfsNfsAdapter {
    fn new(
        engine: Arc<VfsEngine>,
        inodes: Arc<InodeTable>,
        staging: Arc<WriteStagingStore>,
        read_only: bool,
        ignore_macos_junk: bool,
    ) -> Self {
        #[cfg(unix)]
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        #[cfg(not(unix))]
        let (uid, gid) = (0, 0);

        Self {
            engine,
            inodes,
            staging,
            read_only,
            ignore_macos_junk,
            uid,
            gid,
            meta_cache: Mutex::new(HashMap::new()),
        }
    }

    fn get_cached_attr(&self, id: fileid3) -> Option<fattr3> {
        let guard = self.meta_cache.lock().ok()?;
        let item = guard.get(&id)?;
        if item.cached_at.elapsed() <= NFS_META_CACHE_TTL {
            Some(item.attr)
        } else {
            None
        }
    }

    fn put_cached_attr(&self, id: fileid3, attr: fattr3) {
        if let Ok(mut guard) = self.meta_cache.lock() {
            if guard.len() > 32_768 {
                guard.retain(|_, v| v.cached_at.elapsed() <= NFS_META_CACHE_TTL);
            }
            if let Some(existing) = guard.get_mut(&id) {
                existing.attr = attr;
                existing.cached_at = Instant::now();
            } else {
                guard.insert(
                    id,
                    CachedNfsMeta {
                        attr,
                        resolved: None,
                        lease_id: None,
                        cached_at: Instant::now(),
                    },
                );
            }
        }
    }

    fn invalidate_cached_meta(&self, id: fileid3) {
        if let Ok(mut guard) = self.meta_cache.lock() {
            if let Some(removed) = guard.remove(&id) {
                if let Some(lease) = removed.lease_id {
                    self.engine.release_foreground_lease(lease);
                }
            }
        }
    }

    fn clear_meta_cache(&self) {
        if let Ok(mut guard) = self.meta_cache.lock() {
            for (_, v) in guard.drain() {
                if let Some(lease) = v.lease_id {
                    self.engine.release_foreground_lease(lease);
                }
            }
        }
    }

    fn make_dir_attr(&self, fileid: fileid3, mtime_secs: u32) -> fattr3 {
        let now = nfstime3 {
            seconds: mtime_secs,
            nseconds: 0,
        };
        fattr3 {
            ftype: ftype3::NF3DIR,
            mode: if self.read_only { 0o555 } else { 0o755 },
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            size: 4096,
            used: 4096,
            rdev: specdata3::default(),
            fsid: 1,
            fileid,
            atime: now,
            mtime: now,
            ctime: now,
        }
    }

    fn node_to_fattr(&self, fileid: fileid3, node: &VfsNode) -> fattr3 {
        let secs = node
            .modified_at
            .map(|dt| dt.timestamp().max(0) as u32)
            .unwrap_or_else(current_unix_secs);
        let ts = nfstime3 {
            seconds: secs,
            nseconds: 0,
        };
        let is_dir = node.kind == NodeKind::Directory;
        let size = if is_dir { 4096 } else { node.size };
        fattr3 {
            ftype: if is_dir {
                ftype3::NF3DIR
            } else {
                ftype3::NF3REG
            },
            mode: match (is_dir, self.read_only) {
                (true, true) => 0o555,
                (true, false) => 0o755,
                (false, true) => 0o444,
                (false, false) => 0o644,
            },
            nlink: if is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 1,
            fileid,
            atime: ts,
            mtime: ts,
            ctime: ts,
        }
    }

    async fn write_debounce_duration(&self) -> Duration {
        let ms = self.engine.get_performance_settings().await.upload_delay_ms;
        Duration::from_millis(ms.max(200))
    }

    async fn is_ignored_upload_name(&self, name: &str) -> bool {
        if self.ignore_macos_junk && is_macos_junk_name(name) {
            return true;
        }
        let settings = self.engine.get_performance_settings().await;
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        !ext.is_empty()
            && settings
                .upload_ignored_extensions
                .iter()
                .any(|item| item.eq_ignore_ascii_case(&ext))
    }

    async fn create_file_internal(
        &self,
        dirid: fileid3,
        filename: &filename3,
        exclusive: bool,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        if self.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = String::from_utf8_lossy(&filename.0).to_string();
        if name.is_empty() || name.contains('/') {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let parent = self.inodes.get(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        let mount_id = parent.mount_id.ok_or(nfsstat3::NFS3ERR_ACCES)?;
        let child_path = InodeTable::join_child_path(&parent.path, &name);

        let is_junk = self.is_ignored_upload_name(&name).await;
        let debounce = self.write_debounce_duration().await;
        let exists_remotely = if is_junk {
            false
        } else {
            self.engine.stat(&mount_id, &child_path).await.is_ok()
        };
        if exclusive && (exists_remotely || self.staging.get_by_path(&mount_id, &child_path).is_some())
        {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }

        let fileid = self
            .inodes
            .get_or_alloc(VirtualTarget::mount_path(mount_id.clone(), child_path));
        let snap = self
            .staging
            .create_staged(
                fileid,
                mount_id,
                parent.path,
                name,
                is_junk,
                exists_remotely,
                Some(debounce),
            )
            .await
            .map_err(map_vfs_to_nfs)?;

        Ok((fileid, self.node_to_fattr(fileid, &snap.to_vfs_node())))
    }
}

#[async_trait]
impl NFSFileSystem for VfsNfsAdapter {
    fn capabilities(&self) -> VFSCapabilities {
        if self.read_only {
            VFSCapabilities::ReadOnly
        } else {
            VFSCapabilities::ReadWrite
        }
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_INO
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = String::from_utf8_lossy(&filename.0);
        if name == "." {
            return Ok(dirid);
        }

        let parent = self.inodes.get(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;

        if name == ".." {
            if dirid == ROOT_INO {
                return Ok(ROOT_INO);
            }
            return match parent.mount_id {
                None => Ok(ROOT_INO),
                Some(mount_id) => {
                    if parent.path == "/" {
                        Ok(ROOT_INO)
                    } else if let Some((grandparent, _)) = split_parent_and_name(&parent.path) {
                        Ok(self
                            .inodes
                            .get_or_alloc(VirtualTarget::mount_path(mount_id, grandparent)))
                    } else {
                        Ok(ROOT_INO)
                    }
                }
            };
        }

        match parent.mount_id {
            None => {
                if self.ignore_macos_junk && is_macos_junk_name(&name) {
                    return Err(nfsstat3::NFS3ERR_NOENT);
                }
                let mounts = self.engine.list_active_mounts().await;
                let found = mounts
                    .into_iter()
                    .find(|m| m.mount_path.trim_start_matches('/') == name.as_ref())
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                Ok(self
                    .inodes
                    .get_or_alloc(VirtualTarget::mount_path(found.id, "/".to_string())))
            }
            Some(mount_id) => {
                let child_path = InodeTable::join_child_path(&parent.path, &name);
                // 优先命中本地写暂存池（使刚写入的文件与访达 ._ 临时文件立即可查）
                if let Some(staged) = self.staging.get_by_path(&mount_id, &child_path) {
                    return Ok(staged.ino);
                }
                if self.ignore_macos_junk && is_macos_junk_name(&name) {
                    return Err(nfsstat3::NFS3ERR_NOENT);
                }
                self.engine
                    .stat(&mount_id, &child_path)
                    .await
                    .map_err(map_vfs_to_nfs)?;
                Ok(self
                    .inodes
                    .get_or_alloc(VirtualTarget::mount_path(mount_id, child_path)))
            }
        }
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        if let Some(staged) = self.staging.get_by_ino(id) {
            return Ok(self.node_to_fattr(id, &staged.to_vfs_node()));
        }
        if let Some(cached) = self.get_cached_attr(id) {
            return Ok(cached);
        }

        let target = self.inodes.get(id).ok_or(nfsstat3::NFS3ERR_STALE)?;
        match target.mount_id {
            None => Ok(self.make_dir_attr(id, current_unix_secs())),
            Some(mount_id) => match self.engine.stat(&mount_id, &target.path).await {
                Ok(node) => {
                    let attr = self.node_to_fattr(id, &node);
                    self.put_cached_attr(id, attr);
                    Ok(attr)
                }
                Err(err) => {
                    if matches!(err, VfsError::NotFound(_) | VfsError::MountNotFound(_)) {
                        debug!(
                            ino = id,
                            path = %target.path,
                            "NFS getattr 目标已不存在，返回 NFS3ERR_STALE"
                        );
                    } else {
                        warn!(ino = id, path = %target.path, "NFS getattr 失败: {err}");
                    }
                    Err(map_handle_vfs_to_nfs(err))
                }
            },
        }
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if self.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        if self.staging.is_rejected(id) {
            return Err(nfsstat3::NFS3ERR_FBIG);
        }

        let debounce = self.write_debounce_duration().await;
        if let set_size3::size(new_size) = setattr.size {
            if self.staging.get_by_ino(id).is_some() {
                let snap = self
                    .staging
                    .truncate(id, new_size, Some(debounce))
                    .await
                    .map_err(map_vfs_to_nfs)?;
                return Ok(self.node_to_fattr(id, &snap.to_vfs_node()));
            } else if new_size == 0 {
                // 截断已存在的云端文件（如 shell 重定向覆盖）时转为写暂存文件
                let target = self.inodes.get(id).ok_or(nfsstat3::NFS3ERR_STALE)?;
                let mount_id = target.mount_id.ok_or(nfsstat3::NFS3ERR_ISDIR)?;
                let (parent_path, file_name) =
                    split_parent_and_name(&target.path).ok_or(nfsstat3::NFS3ERR_INVAL)?;
                let snap = self
                    .staging
                    .create_staged(
                        id,
                        mount_id,
                        parent_path,
                        file_name,
                        false,
                        true,
                        Some(debounce),
                    )
                    .await
                    .map_err(map_vfs_to_nfs)?;
                return Ok(self.node_to_fattr(id, &snap.to_vfs_node()));
            }
        }

        // macOS 访达完成文件复制时会立刻调用 setattr 写回原始 mtime，借此加速触发后台上传
        if matches!(
            setattr.mtime,
            set_mtime::SET_TO_CLIENT_TIME(_) | set_mtime::SET_TO_SERVER_TIME
        ) {
            self.staging.accelerate_commit(id, NFS_SETATTR_FAST_COMMIT);
        }

        self.getattr(id).await
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        if self.staging.get_by_ino(id).is_some() {
            return self
                .staging
                .read_at(id, offset, count as usize)
                .await
                .map_err(map_vfs_to_nfs);
        }

        let end = offset.saturating_add(count as u64);

        // 优先复用 30s 读元快取的 ResolvedReadHandle 并续期 4s 滑动前台租约，消除每次 512K 读重复 stat 与预热让路闪烁
        let cached_handle = self.meta_cache.lock().ok().and_then(|mut map| {
            let entry = map.get_mut(&id)?;
            if entry.cached_at.elapsed() > NFS_META_CACHE_TTL {
                return None;
            }
            let handle = entry.resolved.clone()?;
            if let Some(lease_id) = entry.lease_id {
                self.engine
                    .touch_foreground_lease(lease_id, NFS_READ_LEASE_TTL);
            } else {
                entry.lease_id = Some(self.engine.acquire_foreground_lease(NFS_READ_LEASE_TTL));
            }
            Some(handle)
        });

        let handle = match cached_handle {
            Some(h) => h,
            None => {
                let target = self.inodes.get(id).ok_or(nfsstat3::NFS3ERR_STALE)?;
                let mount_id = target.mount_id.ok_or(nfsstat3::NFS3ERR_ISDIR)?;
                let prepared = self
                    .engine
                    .prepare_read_handle(&mount_id, &target.path)
                    .await
                    .map_err(|err| {
                        if matches!(err, VfsError::NotFound(_) | VfsError::MountNotFound(_)) {
                            debug!(ino = id, path = %target.path, "NFS read 目标已不存在，返回 NFS3ERR_STALE");
                        } else {
                            warn!(ino = id, path = %target.path, "NFS read 失败: {err}");
                        }
                        map_handle_vfs_to_nfs(err)
                    })?;
                let attr = self.node_to_fattr(id, &prepared.node);
                let lease_id = self.engine.acquire_foreground_lease(NFS_READ_LEASE_TTL);
                if let Ok(mut map) = self.meta_cache.lock() {
                    if let Some(old) = map.insert(
                        id,
                        CachedNfsMeta {
                            attr,
                            resolved: Some(prepared.clone()),
                            lease_id: Some(lease_id),
                            cached_at: Instant::now(),
                        },
                    ) {
                        if let Some(old_lease) = old.lease_id {
                            self.engine.release_foreground_lease(old_lease);
                        }
                    }
                }
                prepared
            }
        };

        let mut stream = self
            .engine
            .read_range_stream_resolved(&handle, offset, end)
            .await
            .map_err(|err| {
                warn!(ino = id, path = %handle.virtual_path, "NFS read 读取失败: {err}");
                map_handle_vfs_to_nfs(err)
            })?;

        let mut buf = Vec::with_capacity((count as usize).min(1024 * 1024));
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|err| {
                warn!(
                    ino = id,
                    path = %handle.virtual_path,
                    offset,
                    count,
                    "NFS read 读取数据流失败: {err}"
                );
                map_handle_vfs_to_nfs(err)
            })?;
            buf.extend_from_slice(&bytes);
        }
        let eof = offset.saturating_add(buf.len() as u64) >= handle.node.size;
        Ok((buf, eof))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        if self.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        if self.staging.is_rejected(id) {
            return Err(nfsstat3::NFS3ERR_FBIG);
        }
        self.invalidate_cached_meta(id);

        let debounce = self.write_debounce_duration().await;
        if self.staging.get_by_ino(id).is_none() {
            // 若对已存在云端文件直接发起 write，先创建写暂存条目
            let target = self.inodes.get(id).ok_or(nfsstat3::NFS3ERR_STALE)?;
            let mount_id = target.mount_id.ok_or(nfsstat3::NFS3ERR_ISDIR)?;
            let (parent_path, file_name) =
                split_parent_and_name(&target.path).ok_or(nfsstat3::NFS3ERR_INVAL)?;
            let is_junk = self.is_ignored_upload_name(&file_name).await;
            self.staging
                .create_staged(
                    id,
                    mount_id,
                    parent_path,
                    file_name,
                    is_junk,
                    !is_junk,
                    Some(debounce),
                )
                .await
                .map_err(map_vfs_to_nfs)?;
        }

        let snap = self
            .staging
            .write_at(id, offset, data, Some(debounce))
            .await
            .map_err(map_vfs_to_nfs)?;
        Ok(self.node_to_fattr(id, &snap.to_vfs_node()))
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        _attr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        self.create_file_internal(dirid, filename, false).await
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        let (id, _) = self.create_file_internal(dirid, filename, true).await?;
        Ok(id)
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        if self.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = String::from_utf8_lossy(&dirname.0);
        if self.ignore_macos_junk && is_macos_junk_name(&name) {
            return Err(nfsstat3::NFS3ERR_ACCES);
        }
        let parent = self.inodes.get(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        let mount_id = parent.mount_id.ok_or(nfsstat3::NFS3ERR_ACCES)?;
        let child_path = InodeTable::join_child_path(&parent.path, &name);
        let node = self
            .engine
            .create_dir(&mount_id, &child_path)
            .await
            .map_err(map_vfs_to_nfs)?;
        let fileid = self
            .inodes
            .get_or_alloc(VirtualTarget::mount_path(mount_id, child_path));
        Ok((fileid, self.node_to_fattr(fileid, &node)))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        if self.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = String::from_utf8_lossy(&filename.0);
        let parent = self.inodes.get(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        let mount_id = parent.mount_id.ok_or(nfsstat3::NFS3ERR_ACCES)?;
        let child_path = InodeTable::join_child_path(&parent.path, &name);

        if let Some(staged) = self.staging.get_by_path(&mount_id, &child_path) {
            self.staging.discard(staged.ino).await;
            self.inodes.remove_prefix(&mount_id, &child_path);
            let _ = self.engine.delete(&mount_id, &child_path).await;
            return Ok(());
        }

        self.engine
            .delete(&mount_id, &child_path)
            .await
            .map_err(map_vfs_to_nfs)?;
        self.inodes.remove_prefix(&mount_id, &child_path);
        self.clear_meta_cache();
        Ok(())
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        if self.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        if from_dirid != to_dirid {
            return Err(nfsstat3::NFS3ERR_NOTSUPP);
        }
        let old_name = String::from_utf8_lossy(&from_filename.0);
        let new_name = String::from_utf8_lossy(&to_filename.0);
        let parent = self.inodes.get(from_dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        let mount_id = parent.mount_id.ok_or(nfsstat3::NFS3ERR_ACCES)?;
        let old_path = InodeTable::join_child_path(&parent.path, &old_name);
        let new_path = InodeTable::join_child_path(&parent.path, &new_name);
        self.engine
            .rename(&mount_id, &old_path, &new_name)
            .await
            .map_err(map_vfs_to_nfs)?;
        self.inodes.rename_prefix(&mount_id, &old_path, &new_path);
        self.clear_meta_cache();
        Ok(())
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let parent = self.inodes.get(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        let mut all_entries = Vec::new();

        match parent.mount_id {
            None => {
                let mut mounts = self.engine.list_active_mounts().await;
                mounts.sort_by(|a, b| a.mount_path.cmp(&b.mount_path));
                for m in mounts {
                    let name = m.mount_path.trim_start_matches('/').to_string();
                    let fileid = self
                        .inodes
                        .get_or_alloc(VirtualTarget::mount_path(m.id, "/".to_string()));
                    let secs = m.updated_at.timestamp().max(0) as u32;
                    all_entries.push(DirEntry {
                        fileid,
                        name: name.into_bytes().into(),
                        attr: self.make_dir_attr(fileid, secs),
                    });
                }
            }
            Some(mount_id) => {
                let staged_list = self.staging.list_in_dir(&mount_id, &parent.path);
                let mut seen_names = HashSet::new();

                for staged in staged_list {
                    seen_names.insert(staged.file_name.clone());
                    let attr = self.node_to_fattr(staged.ino, &staged.to_vfs_node());
                    all_entries.push(DirEntry {
                        fileid: staged.ino,
                        name: staged.file_name.into_bytes().into(),
                        attr,
                    });
                }

                let nodes = self
                    .engine
                    .list_dir(&mount_id, &parent.path, &ListOptions::default())
                    .await
                    .map_err(|err| {
                        warn!(dirid, path = %parent.path, "NFS readdir 失败: {err}");
                        map_handle_vfs_to_nfs(err)
                    })?;
                for node in nodes {
                    if self.ignore_macos_junk && is_macos_junk_name(&node.name) {
                        continue;
                    }
                    if seen_names.contains(&node.name) {
                        continue;
                    }
                    let child_path = InodeTable::join_child_path(&parent.path, &node.name);
                    let fileid = self
                        .inodes
                        .get_or_alloc(VirtualTarget::mount_path(mount_id.clone(), child_path));
                    let attr = self.node_to_fattr(fileid, &node);
                    self.put_cached_attr(fileid, attr);
                    all_entries.push(DirEntry {
                        fileid,
                        name: node.name.into_bytes().into(),
                        attr,
                    });
                }
            }
        }

        let start_idx = if start_after == 0 {
            0
        } else {
            match all_entries.iter().position(|e| e.fileid == start_after) {
                Some(idx) => idx + 1,
                None => all_entries.len(),
            }
        };

        let remaining = &all_entries[start_idx..];
        let limit = max_entries.max(1);
        let take_len = remaining.len().min(limit);
        let end = start_idx + take_len >= all_entries.len();

        let entries = all_entries
            .into_iter()
            .skip(start_idx)
            .take(take_len)
            .collect();
        Ok(ReadDirResult { entries, end })
    }

    /// 覆写上游 nfsserve 默认 fsinfo（修正上游 `rtpref = 1024 * 124` 非 2 的幂笔误，统一对齐 512 KiB / 1 MiB）
    async fn fsinfo(&self, root_fileid: fileid3) -> Result<fsinfo3, nfsstat3> {
        let dir_attr = match self.getattr(root_fileid).await {
            Ok(v) => post_op_attr::attributes(v),
            Err(_) => post_op_attr::Void,
        };
        Ok(fsinfo3 {
            obj_attributes: dir_attr,
            rtmax: 1024 * 1024,
            rtpref: 512 * 1024,
            rtmult: 4096,
            wtmax: 1024 * 1024,
            wtpref: 1024 * 1024,
            wtmult: 4096,
            dtpref: 1024 * 1024,
            maxfilesize: 1024 * 1024 * 1024 * 1024, // 1 TiB
            time_delta: nfstime3 {
                seconds: 0,
                nseconds: 1_000_000,
            },
            properties: nfs::FSF_HOMOGENEOUS | nfs::FSF_CANSETTIME,
        })
    }

    async fn symlink(
        &self,
        _dirid: fileid3,
        _linkname: &filename3,
        _symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}

fn current_unix_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

/// 面向路径/名称类 RPC（lookup/remove/rename 等）的错误映射
fn map_vfs_to_nfs(err: VfsError) -> nfsstat3 {
    match err {
        VfsError::NotFound(_) | VfsError::MountNotFound(_) => nfsstat3::NFS3ERR_NOENT,
        VfsError::AlreadyExists(_) => nfsstat3::NFS3ERR_EXIST,
        VfsError::InvalidPath(_) => nfsstat3::NFS3ERR_INVAL,
        VfsError::Unsupported(_) => nfsstat3::NFS3ERR_NOTSUPP,
        VfsError::AuthExpired(_) => nfsstat3::NFS3ERR_ACCES,
        VfsError::PayloadTooLarge { .. } => nfsstat3::NFS3ERR_FBIG,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

/// 面向文件句柄类 RPC（getattr/readdir/read 等）的错误映射：
/// 按 RFC 1813 规范，句柄所指对象已消失时必须返回 `NFS3ERR_STALE`，促使内核客户端立即回收缓存句柄
fn map_handle_vfs_to_nfs(err: VfsError) -> nfsstat3 {
    match err {
        VfsError::NotFound(_) | VfsError::MountNotFound(_) => nfsstat3::NFS3ERR_STALE,
        other => map_vfs_to_nfs(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    use uuid::Uuid;
    use vfs_core::{
        ByteStream, CachePolicy, CreateMountRequest, DownloadTarget, MiddlewareConfig,
        ProviderFactory, ProviderHealth, StorageProvider,
    };

    struct MockNfsProvider {
        dirs: Mutex<HashMap<String, Vec<VfsNode>>>,
    }

    impl MockNfsProvider {
        fn new() -> Self {
            let mut dirs = HashMap::new();
            dirs.insert(
                "0".to_string(),
                vec![VfsNode {
                    id: "d_space".to_string(),
                    parent_id: "0".to_string(),
                    name: "资料 ".to_string(),
                    kind: NodeKind::Directory,
                    size: 0,
                    modified_at: Some(Utc::now()),
                    hash: None,
                    extra: HashMap::new(),
                }],
            );
            dirs.insert(
                "d_space".to_string(),
                vec![VfsNode {
                    id: "d_sub".to_string(),
                    parent_id: "d_space".to_string(),
                    name: "子目录".to_string(),
                    kind: NodeKind::Directory,
                    size: 0,
                    modified_at: Some(Utc::now()),
                    hash: None,
                    extra: HashMap::new(),
                }],
            );
            dirs.insert("d_sub".to_string(), Vec::new());
            Self {
                dirs: Mutex::new(dirs),
            }
        }
    }

    #[async_trait]
    impl StorageProvider for MockNfsProvider {
        fn provider_type(&self) -> &'static str {
            "mock_nfs"
        }

        fn root_id(&self) -> &str {
            "0"
        }

        async fn health_check(&self) -> VfsResult<ProviderHealth> {
            Ok(ProviderHealth {
                ok: true,
                message: "ok".to_string(),
                total_bytes: None,
                used_bytes: None,
            })
        }

        async fn list_dir(&self, dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            Ok(self
                .dirs
                .lock()
                .expect("lock")
                .get(dir_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            let guard = self.dirs.lock().expect("lock");
            for list in guard.values() {
                if let Some(found) = list.iter().find(|n| n.id == node_id) {
                    return Ok(found.clone());
                }
            }
            Err(VfsError::NotFound(node_id.to_string()))
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("unused".to_string()))
        }

        async fn read_range(&self, _node_id: &str, _start: u64, _end: u64) -> VfsResult<ByteStream> {
            Ok(Box::pin(futures_util::stream::empty()))
        }

        async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
            let node = VfsNode {
                id: format!("dir_{name}"),
                parent_id: parent_id.to_string(),
                name: name.to_string(),
                kind: NodeKind::Directory,
                size: 0,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            };
            let mut guard = self.dirs.lock().expect("lock");
            guard
                .entry(parent_id.to_string())
                .or_default()
                .push(node.clone());
            guard.entry(node.id.clone()).or_default();
            Ok(node)
        }

        async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn delete(&self, node_id: &str) -> VfsResult<()> {
            let mut guard = self.dirs.lock().expect("lock");
            for list in guard.values_mut() {
                list.retain(|n| n.id != node_id);
            }
            Ok(())
        }

        async fn upload_file(
            &self,
            parent_id: &str,
            file_name: &str,
            local_path: &Path,
            progress_tx: mpsc::Sender<u64>,
        ) -> VfsResult<VfsNode> {
            let size = tokio::fs::metadata(local_path).await?.len();
            let _ = progress_tx.send(size).await;
            let node = VfsNode {
                id: format!("fid_{file_name}"),
                parent_id: parent_id.to_string(),
                name: file_name.to_string(),
                kind: NodeKind::File,
                size,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            };
            let mut guard = self.dirs.lock().expect("lock");
            guard
                .entry(parent_id.to_string())
                .or_default()
                .push(node.clone());
            Ok(node)
        }

        async fn upload_payload(
            &self,
            parent_id: &str,
            file_name: &str,
            payload: vfs_core::UploadPayload,
            _ctx: vfs_core::UploadContext,
        ) -> VfsResult<VfsNode> {
            let size = payload.byte_len().await?;
            let node = VfsNode {
                id: format!("fid_{file_name}"),
                parent_id: parent_id.to_string(),
                name: file_name.to_string(),
                kind: NodeKind::File,
                size,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            };
            let mut guard = self.dirs.lock().expect("lock");
            guard
                .entry(parent_id.to_string())
                .or_default()
                .push(node.clone());
            Ok(node)
        }
    }

    struct MockNfsFactory;

    impl ProviderFactory for MockNfsFactory {
        fn provider_type(&self) -> &'static str {
            "mock_nfs"
        }

        fn create(&self, _config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
            Ok(Arc::new(MockNfsProvider::new()))
        }
    }

    #[tokio::test]
    async fn nfs_adapter_handles_dotdot_space_dir_and_stale_junk_handles() {
        let tmp_dir = std::env::temp_dir().join(format!("clouddrive-nfs-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&tmp_dir).await.expect("mkdir");

        let engine = VfsEngine::open_in_memory(tmp_dir.clone())
            .await
            .expect("open_in_memory");
        engine.register_factory(Arc::new(MockNfsFactory)).await;
        let mount = engine
            .create_mount(CreateMountRequest {
                name: "夸克测试".to_string(),
                mount_path: "/quark".to_string(),
                provider_type: "mock_nfs".to_string(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy::default(),
                meta_ttl_secs: 60,
            })
            .await
            .expect("create_mount");

        let inodes = Arc::new(InodeTable::new(Some(mount.id.clone())));
        let staging = WriteStagingStore::new(Arc::clone(&engine), Arc::clone(&inodes));
        let adapter = VfsNfsAdapter::new(
            Arc::clone(&engine),
            Arc::clone(&inodes),
            Arc::clone(&staging),
            false,
            true,
        );

        // 1. 含尾随空格目录 lookup + readdir + ".." 上级回溯
        let space_ino = adapter
            .lookup(ROOT_INO, &filename3::from("资料 ".as_bytes().to_vec()))
            .await
            .expect("lookup trailing space dir");
        let sub_ino = adapter
            .lookup(space_ino, &filename3::from("子目录".as_bytes().to_vec()))
            .await
            .expect("lookup subdir");
        assert_eq!(
            adapter
                .lookup(sub_ino, &filename3::from(b"..".to_vec()))
                .await
                .expect("lookup .. from sub"),
            space_ino
        );
        assert_eq!(
            adapter
                .lookup(space_ino, &filename3::from(b"..".to_vec()))
                .await
                .expect("lookup .. from space"),
            ROOT_INO
        );

        let dir_res = adapter
            .readdir(space_ino, 0, 100)
            .await
            .expect("readdir space dir");
        assert_eq!(dir_res.entries.len(), 1);

        // 2. macOS ._ 垃圾文件在暂存期可读/可 getattr，丢弃后同步清理 inode 且 getattr 返回 ESTALE
        let (junk_ino, _) = adapter
            .create(
                space_ino,
                &filename3::from("._doc.md".as_bytes().to_vec()),
                sattr3::default(),
            )
            .await
            .expect("create junk");
        adapter
            .write(junk_ino, 0, b"appledouble")
            .await
            .expect("write junk");
        assert!(adapter.getattr(junk_ino).await.is_ok());

        staging.commit_now(junk_ino).await.expect("discard junk");
        assert!(inodes.get(junk_ino).is_none());
        let junk_err = adapter
            .getattr(junk_ino)
            .await
            .expect_err("discarded junk should be stale");
        assert_eq!(junk_err as u32, nfsstat3::NFS3ERR_STALE as u32);

        // 3. 真实文件写入提交后立即可 getattr 且出现在 readdir 中
        let (doc_ino, _) = adapter
            .create(
                space_ino,
                &filename3::from("doc.md".as_bytes().to_vec()),
                sattr3::default(),
            )
            .await
            .expect("create doc");
        adapter
            .write(doc_ino, 0, b"# Hello Quark")
            .await
            .expect("write doc");
        staging.commit_now(doc_ino).await.expect("commit doc");

        let attr = adapter
            .getattr(doc_ino)
            .await
            .expect("getattr uploaded doc");
        assert_eq!(attr.size, 13);

        // 4. 即使 inode 表里残留了云端已不存在的路径，getattr 也必须返回 ESTALE 而非 NOENT
        let ghost_ino = inodes.get_or_alloc(VirtualTarget::mount_path(
            mount.id.clone(),
            "/资料 /已消失.txt".to_string(),
        ));
        let ghost_err = adapter
            .getattr(ghost_ino)
            .await
            .expect_err("ghost inode should return ESTALE");
        assert_eq!(ghost_err as u32, nfsstat3::NFS3ERR_STALE as u32);

        // 5. 验证 fsinfo 修复上游 rtpref=124K 笔误为标准 512 KiB，且局域网只读 NFS 网关可绑定并拒绝写入
        let info = adapter.fsinfo(ROOT_INO).await.expect("fsinfo");
        assert_eq!(info.rtpref, 512 * 1024);
        assert_eq!(info.rtmax, 1024 * 1024);

        let lan_handle = start_lan_nfs_server(Arc::clone(&engine), Some(mount.id.clone()), 0)
            .await
            .expect("start lan nfs on ephemeral port");
        assert!(lan_handle.port > 0);
        lan_handle.stop();

        let ro_adapter = VfsNfsAdapter::new(
            Arc::clone(&engine),
            Arc::clone(&inodes),
            Arc::clone(&staging),
            true,
            true,
        );
        let ro_err = ro_adapter
            .create(
                ROOT_INO,
                &filename3::from(b"forbidden.txt".to_vec()),
                sattr3::default(),
            )
            .await
            .expect_err("read-only LAN NFS must reject writes");
        assert_eq!(ro_err as u32, nfsstat3::NFS3ERR_ROFS as u32);

        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }
}
