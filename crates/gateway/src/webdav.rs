use std::io::SeekFrom;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use bytes::{Buf, Bytes, BytesMut};
use dav_server::davpath::DavPath;
use dav_server::fakels::FakeLs;
use dav_server::fs::{
    DavDirEntry, DavFile, DavFileSystem, DavMetaData, FsError, FsFuture, FsResult, FsStream,
    OpenOptions, ReadDirMeta,
};
use dav_server::DavHandler;
use futures_util::{FutureExt, StreamExt};
use http_body_util::BodyExt;
use vfs_core::{
    split_parent_and_name, ListOptions, NodeKind, ResolvedReadHandle, UploadPayload, VfsEngine,
    VfsError, VfsEvent, VfsNode,
};

/// WebDAV 只读文件内部顺序预读缓冲尺寸（避免 dav-server 每 16~64 KiB 重复进入异步读流）
const WEBDAV_READ_BUF_BYTES: usize = 256 * 1024;
/// WebDAV 活跃读会话前台租约有效期（供后台预热引擎稳定感知观影状态）
const WEBDAV_LEASE_TTL: Duration = Duration::from_secs(5);

/// 构建基于 `VfsEngine` 的 WebDAV 处理器，前缀固定剥离 `/dav`
pub fn build_webdav_handler(engine: Arc<VfsEngine>) -> DavHandler {
    DavHandler::builder()
        .filesystem(Box::new(VfsDavFs { engine }))
        .locksystem(FakeLs::new())
        .strip_prefix("/dav")
        .build_handler()
}

/// Axum 请求适配入口：将 Axum 请求转发给 `dav-server` 并转换响应体
pub async fn handle_webdav(handler: DavHandler, req: Request) -> Response {
    let dav_resp = handler.handle(req).await;
    let (parts, body) = dav_resp.into_parts();
    let stream = body.into_data_stream();
    Response::from_parts(parts, Body::from_stream(stream))
}

#[derive(Clone)]
struct VfsDavFs {
    engine: Arc<VfsEngine>,
}

#[derive(Debug, Clone)]
struct VfsDavMeta {
    len: u64,
    is_dir: bool,
    modified: SystemTime,
    etag: Option<String>,
}

impl VfsDavMeta {
    fn root_dir() -> Self {
        Self {
            len: 0,
            is_dir: true,
            modified: SystemTime::now(),
            etag: Some("root".to_string()),
        }
    }

    fn from_node(node: &VfsNode) -> Self {
        let modified = node
            .modified_at
            .map(SystemTime::from)
            .unwrap_or_else(SystemTime::now);
        let mtime_unix = node
            .modified_at
            .map(|dt| dt.timestamp())
            .unwrap_or_else(|| {
                modified
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            });
        let clean_id = node.id.replace('"', "");
        let etag = if node.kind == NodeKind::Directory {
            format!("{clean_id}-dir-{mtime_unix}")
        } else if let Some(ref hash) = node.hash {
            let short = hash.chars().take(12).collect::<String>();
            format!("{clean_id}-{}-{mtime_unix}-{short}", node.size)
        } else {
            format!("{clean_id}-{}-{mtime_unix}", node.size)
        };
        Self {
            len: if node.kind == NodeKind::Directory {
                0
            } else {
                node.size
            },
            is_dir: node.kind == NodeKind::Directory,
            modified,
            etag: Some(etag),
        }
    }
}

impl DavMetaData for VfsDavMeta {
    fn len(&self) -> u64 {
        self.len
    }

    fn modified(&self) -> FsResult<SystemTime> {
        Ok(self.modified)
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }

    fn etag(&self) -> Option<String> {
        self.etag.clone()
    }
}

#[derive(Debug, Clone)]
struct VfsDavDirEntry {
    name: Vec<u8>,
    meta: VfsDavMeta,
}

impl DavDirEntry for VfsDavDirEntry {
    fn name(&self) -> Vec<u8> {
        self.name.clone()
    }

    fn metadata(&self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let meta = self.meta.clone();
        async move { Ok(Box::new(meta) as Box<dyn DavMetaData>) }.boxed()
    }
}

/// 有状态只读 WebDAV 文件句柄：打开时预解析节点与缓存规则，内置 256 KiB 顺序缓冲并维护前台读租约
struct VfsDavReadFile {
    engine: Arc<VfsEngine>,
    handle: ResolvedReadHandle,
    meta: VfsDavMeta,
    pos: u64,
    buf_offset: u64,
    buf: Bytes,
    lease_id: Option<u64>,
}

impl Drop for VfsDavReadFile {
    fn drop(&mut self) {
        if let Some(id) = self.lease_id.take() {
            self.engine.release_foreground_lease(id);
        }
    }
}

impl std::fmt::Debug for VfsDavReadFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VfsDavReadFile")
            .field("mount_id", &self.handle.mount_id)
            .field("virtual_path", &self.handle.virtual_path)
            .field("pos", &self.pos)
            .field("len", &self.meta.len)
            .finish()
    }
}

impl DavFile for VfsDavReadFile {
    fn metadata(&mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let meta = self.meta.clone();
        async move { Ok(Box::new(meta) as Box<dyn DavMetaData>) }.boxed()
    }

    fn write_buf(&mut self, _buf: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        async { Err(FsError::Forbidden) }.boxed()
    }

    fn write_bytes(&mut self, _buf: Bytes) -> FsFuture<'_, ()> {
        async { Err(FsError::Forbidden) }.boxed()
    }

    fn read_bytes(&mut self, count: usize) -> FsFuture<'_, Bytes> {
        async move {
            if self.pos >= self.meta.len || count == 0 {
                return Ok(Bytes::new());
            }

            if let Some(id) = self.lease_id {
                self.engine.touch_foreground_lease(id, WEBDAV_LEASE_TTL);
            } else {
                self.lease_id = Some(self.engine.acquire_foreground_lease(WEBDAV_LEASE_TTL));
            }

            let buf_end = self.buf_offset.saturating_add(self.buf.len() as u64);
            if !self.buf.is_empty() && self.pos >= self.buf_offset && self.pos < buf_end {
                let rel_start = (self.pos - self.buf_offset) as usize;
                let avail = self.buf.len() - rel_start;
                let take = count.min(avail);
                let out = self.buf.slice(rel_start..rel_start + take);
                self.pos += take as u64;
                return Ok(out);
            }

            let fetch_len = count.max(WEBDAV_READ_BUF_BYTES) as u64;
            let fetch_end = self.pos.saturating_add(fetch_len).min(self.meta.len);
            let mut stream = self
                .engine
                .read_range_stream_resolved(&self.handle, self.pos, fetch_end)
                .await
                .map_err(map_vfs_err)?;

            let mut filled = BytesMut::with_capacity((fetch_end - self.pos) as usize);
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(map_vfs_err)?;
                filled.extend_from_slice(&bytes);
            }
            self.buf_offset = self.pos;
            self.buf = filled.freeze();

            let take = count.min(self.buf.len());
            let out = self.buf.slice(0..take);
            self.pos += take as u64;
            Ok(out)
        }
        .boxed()
    }

    fn seek(&mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        async move {
            let next_pos = match pos {
                SeekFrom::Start(offset) => offset as i64,
                SeekFrom::End(offset) => self.meta.len as i64 + offset,
                SeekFrom::Current(offset) => self.pos as i64 + offset,
            };
            if next_pos < 0 {
                return Err(FsError::GeneralFailure);
            }
            let target = next_pos as u64;
            let buf_end = self.buf_offset.saturating_add(self.buf.len() as u64);
            if target < self.buf_offset || target >= buf_end {
                self.buf = Bytes::new();
                self.buf_offset = target;
            }
            self.pos = target;
            Ok(self.pos)
        }
        .boxed()
    }

    fn flush(&mut self) -> FsFuture<'_, ()> {
        async { Ok(()) }.boxed()
    }
}

/// 可写 WebDAV 文件句柄：纯内存缓冲（0 临时盘落盘），超出单文件内存上限直接返回 `FsError::TooLarge` 并广播引导事件
struct VfsDavWriteFile {
    engine: Arc<VfsEngine>,
    mount_id: String,
    parent_path: String,
    file_name: String,
    virtual_path: String,
    overwrite_existing: bool,
    discard_junk: bool,
    max_file_bytes: u64,
    buf: Vec<u8>,
    pos: usize,
    rejected: bool,
    committed: bool,
}

impl std::fmt::Debug for VfsDavWriteFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VfsDavWriteFile")
            .field("mount_id", &self.mount_id)
            .field("virtual_path", &self.virtual_path)
            .field("written_len", &self.buf.len())
            .finish()
    }
}

impl DavFile for VfsDavWriteFile {
    fn metadata(&mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let meta = VfsDavMeta {
            len: self.buf.len() as u64,
            is_dir: false,
            modified: SystemTime::now(),
            etag: None,
        };
        async move { Ok(Box::new(meta) as Box<dyn DavMetaData>) }.boxed()
    }

    fn write_buf(&mut self, mut buf: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        let mut bytes = Vec::with_capacity(buf.remaining());
        while buf.has_remaining() {
            let chunk = buf.chunk();
            bytes.extend_from_slice(chunk);
            let n = chunk.len();
            buf.advance(n);
        }
        self.write_bytes(Bytes::from(bytes))
    }

    fn write_bytes(&mut self, buf: Bytes) -> FsFuture<'_, ()> {
        async move {
            if self.rejected {
                return Err(FsError::TooLarge);
            }
            let end = self.pos.saturating_add(buf.len());
            if !self.discard_junk && (end as u64) > self.max_file_bytes {
                self.buf.clear();
                self.buf.shrink_to_fit();
                self.rejected = true;
                let reason = format!(
                    "WebDAV 写入超过单文件纯内存上限（{} MiB），请通过 SkyDock 窗口拖放或访达右键流式上传",
                    self.max_file_bytes / (1024 * 1024)
                );
                self.engine.emit_event(VfsEvent::UploadRejected {
                    mount_id: self.mount_id.clone(),
                    parent_path: self.parent_path.clone(),
                    file_name: self.file_name.clone(),
                    observed_bytes: end as u64,
                    limit_bytes: self.max_file_bytes,
                    reason,
                });
                return Err(FsError::TooLarge);
            }
            if end > self.buf.len() {
                self.buf.resize(end, 0);
            }
            self.buf[self.pos..end].copy_from_slice(&buf);
            self.pos = end;
            Ok(())
        }
        .boxed()
    }

    fn read_bytes(&mut self, _count: usize) -> FsFuture<'_, Bytes> {
        async { Ok(Bytes::new()) }.boxed()
    }

    fn seek(&mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        async move {
            let next = match pos {
                SeekFrom::Start(o) => o as i64,
                SeekFrom::End(o) => self.buf.len() as i64 + o,
                SeekFrom::Current(o) => self.pos as i64 + o,
            };
            if next < 0 {
                return Err(FsError::GeneralFailure);
            }
            self.pos = next as usize;
            Ok(self.pos as u64)
        }
        .boxed()
    }

    fn flush(&mut self) -> FsFuture<'_, ()> {
        async move {
            if self.committed || self.rejected {
                return Ok(());
            }
            self.committed = true;

            if self.discard_junk {
                self.buf.clear();
                return Ok(());
            }

            if self.overwrite_existing {
                let _ = self
                    .engine
                    .delete(&self.mount_id, &self.virtual_path)
                    .await;
            }

            let bytes = Bytes::from(std::mem::take(&mut self.buf));
            let upload_res = self
                .engine
                .upload_payload_tracked(
                    &self.mount_id,
                    &self.parent_path,
                    self.file_name.clone(),
                    UploadPayload::memory(bytes, None, None),
                )
                .await;
            upload_res.map_err(map_vfs_err)?;
            Ok(())
        }
        .boxed()
    }
}

impl DavFileSystem for VfsDavFs {
    fn open<'a>(
        &'a self,
        path: &'a DavPath,
        options: OpenOptions,
    ) -> FsFuture<'a, Box<dyn DavFile>> {
        async move {
            let full = dav_path_to_virtual(path);
            let Some((mount, rel)) = self
                .engine
                .resolve_mount_by_full_path(&full)
                .await
                .map_err(map_vfs_err)?
            else {
                return Err(FsError::NotFound);
            };

            if options.write || options.create || options.create_new || options.truncate {
                let (parent_path, file_name) =
                    split_parent_and_name(&rel).ok_or(FsError::Forbidden)?;
                let discard_junk = mount::noise_filter::is_macos_junk_name(&file_name);
                let exists = if discard_junk {
                    false
                } else {
                    self.engine.stat(&mount.id, &rel).await.is_ok()
                };
                if options.create_new && exists {
                    return Err(FsError::Exists);
                }

                let perf = self.engine.get_performance_settings().await;
                let max_file_bytes = perf.mount_upload_max_file_bytes.max(1024 * 1024);

                return Ok(Box::new(VfsDavWriteFile {
                    engine: Arc::clone(&self.engine),
                    mount_id: mount.id,
                    parent_path,
                    file_name,
                    virtual_path: rel,
                    overwrite_existing: exists,
                    discard_junk,
                    max_file_bytes,
                    buf: Vec::new(),
                    pos: 0,
                    rejected: false,
                    committed: false,
                }) as Box<dyn DavFile>);
            }

            let handle = self
                .engine
                .prepare_read_handle(&mount.id, &rel)
                .await
                .map_err(map_vfs_err)?;
            let meta = VfsDavMeta::from_node(&handle.node);
            Ok(Box::new(VfsDavReadFile {
                engine: Arc::clone(&self.engine),
                handle,
                meta,
                pos: 0,
                buf_offset: 0,
                buf: Bytes::new(),
                lease_id: None,
            }) as Box<dyn DavFile>)
        }
        .boxed()
    }

    fn read_dir<'a>(
        &'a self,
        path: &'a DavPath,
        _meta: ReadDirMeta,
    ) -> FsFuture<'a, FsStream<Box<dyn DavDirEntry>>> {
        async move {
            let full = dav_path_to_virtual(path);
            if full == "/" {
                let mounts = self.engine.list_mounts().await.map_err(map_vfs_err)?;
                let entries: Vec<FsResult<Box<dyn DavDirEntry>>> = mounts
                    .into_iter()
                    .filter(|m| m.enabled)
                    .map(|m| {
                        let name = m.mount_path.trim_start_matches('/').to_string();
                        Ok(Box::new(VfsDavDirEntry {
                            name: name.into_bytes(),
                            meta: VfsDavMeta {
                                len: 0,
                                is_dir: true,
                                modified: SystemTime::from(m.updated_at),
                                etag: Some(format!("mount-{}-{}", m.id, m.updated_at.timestamp())),
                            },
                        }) as Box<dyn DavDirEntry>)
                    })
                    .collect();
                let stream: FsStream<Box<dyn DavDirEntry>> =
                    Box::pin(futures_util::stream::iter(entries));
                return Ok(stream);
            }

            let Some((mount, rel)) = self
                .engine
                .resolve_mount_by_full_path(&full)
                .await
                .map_err(map_vfs_err)?
            else {
                return Err(FsError::NotFound);
            };

            let nodes = self
                .engine
                .list_dir(&mount.id, &rel, &ListOptions::default())
                .await
                .map_err(map_vfs_err)?;
            let entries: Vec<FsResult<Box<dyn DavDirEntry>>> = nodes
                .into_iter()
                .map(|node| {
                    let meta = VfsDavMeta::from_node(&node);
                    Ok(Box::new(VfsDavDirEntry {
                        name: node.name.into_bytes(),
                        meta,
                    }) as Box<dyn DavDirEntry>)
                })
                .collect();
            let stream: FsStream<Box<dyn DavDirEntry>> =
                Box::pin(futures_util::stream::iter(entries));
            Ok(stream)
        }
        .boxed()
    }

    fn metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        async move {
            let full = dav_path_to_virtual(path);
            if full == "/" {
                return Ok(Box::new(VfsDavMeta::root_dir()) as Box<dyn DavMetaData>);
            }
            let Some((mount, rel)) = self
                .engine
                .resolve_mount_by_full_path(&full)
                .await
                .map_err(map_vfs_err)?
            else {
                return Err(FsError::NotFound);
            };
            let node = self
                .engine
                .stat(&mount.id, &rel)
                .await
                .map_err(map_vfs_err)?;
            Ok(Box::new(VfsDavMeta::from_node(&node)) as Box<dyn DavMetaData>)
        }
        .boxed()
    }

    fn create_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        async move {
            let full = dav_path_to_virtual(path);
            let Some((mount, rel)) = self
                .engine
                .resolve_mount_by_full_path(&full)
                .await
                .map_err(map_vfs_err)?
            else {
                return Err(FsError::Forbidden);
            };
            self.engine
                .create_dir(&mount.id, &rel)
                .await
                .map_err(map_vfs_err)?;
            Ok(())
        }
        .boxed()
    }

    fn remove_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        self.remove_file(path)
    }

    fn remove_file<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        async move {
            let full = dav_path_to_virtual(path);
            let Some((mount, rel)) = self
                .engine
                .resolve_mount_by_full_path(&full)
                .await
                .map_err(map_vfs_err)?
            else {
                return Err(FsError::Forbidden);
            };
            self.engine
                .delete(&mount.id, &rel)
                .await
                .map_err(map_vfs_err)?;
            Ok(())
        }
        .boxed()
    }

    fn rename<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        async move {
            let full_from = dav_path_to_virtual(from);
            let full_to = dav_path_to_virtual(to);
            let Some((mount_a, rel_a)) = self
                .engine
                .resolve_mount_by_full_path(&full_from)
                .await
                .map_err(map_vfs_err)?
            else {
                return Err(FsError::NotFound);
            };
            let Some((mount_b, rel_b)) = self
                .engine
                .resolve_mount_by_full_path(&full_to)
                .await
                .map_err(map_vfs_err)?
            else {
                return Err(FsError::Forbidden);
            };
            if mount_a.id != mount_b.id {
                return Err(FsError::NotImplemented);
            }
            let Some((parent_a, _)) = split_parent_and_name(&rel_a) else {
                return Err(FsError::Forbidden);
            };
            let Some((parent_b, new_name)) = split_parent_and_name(&rel_b) else {
                return Err(FsError::Forbidden);
            };
            if parent_a != parent_b {
                return Err(FsError::NotImplemented);
            }
            self.engine
                .rename(&mount_a.id, &rel_a, &new_name)
                .await
                .map_err(map_vfs_err)?;
            Ok(())
        }
        .boxed()
    }
}

fn dav_path_to_virtual(path: &DavPath) -> String {
    let raw = path.as_rel_ospath().to_string_lossy().replace('\\', "/");
    let trimmed = raw.trim_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn map_vfs_err(err: VfsError) -> FsError {
    match err {
        VfsError::NotFound(_) | VfsError::MountNotFound(_) => FsError::NotFound,
        VfsError::AlreadyExists(_) => FsError::Exists,
        VfsError::InvalidPath(_) | VfsError::AuthExpired(_) => FsError::Forbidden,
        VfsError::Unsupported(_) => FsError::NotImplemented,
        VfsError::PayloadTooLarge { .. } => FsError::TooLarge,
        _ => FsError::GeneralFailure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;
    use vfs_core::{
        CachePolicy, CreateMountRequest, DownloadTarget, MiddlewareConfig, ProviderFactory,
        StorageProvider, VfsResult,
    };

    struct MockMediaProvider {
        payload: Bytes,
        range_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl StorageProvider for MockMediaProvider {
        fn provider_type(&self) -> &'static str {
            "mock_dav"
        }

        async fn list_dir(&self, _dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
            Ok(vec![self.stat("/demo.mkv").await?])
        }

        async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
            if node_id == "/" {
                return Ok(VfsNode {
                    id: "/".to_string(),
                    parent_id: "/".to_string(),
                    name: "/".to_string(),
                    kind: NodeKind::Directory,
                    size: 0,
                    modified_at: Some(Utc::now()),
                    hash: None,
                    extra: HashMap::new(),
                });
            }
            Ok(VfsNode {
                id: "fid_demo_mkv".to_string(),
                parent_id: "/".to_string(),
                name: "demo.mkv".to_string(),
                kind: NodeKind::File,
                size: self.payload.len() as u64,
                modified_at: chrono::DateTime::from_timestamp(1_735_000_000, 0),
                hash: None,
                extra: HashMap::new(),
            })
        }

        async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
            Err(VfsError::Unsupported("mock".to_string()))
        }

        async fn read_range(&self, _node_id: &str, start: u64, end: u64) -> VfsResult<vfs_core::ByteStream> {
            self.range_calls.fetch_add(1, Ordering::SeqCst);
            let slice = self.payload.slice(start as usize..end as usize);
            Ok(Box::pin(futures_util::stream::once(async move { Ok(slice) })))
        }

        async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn delete(&self, _node_id: &str) -> VfsResult<()> {
            Ok(())
        }

        async fn upload_file(
            &self,
            _parent_id: &str,
            _file_name: &str,
            _local_path: &Path,
            _progress_tx: mpsc::Sender<u64>,
        ) -> VfsResult<VfsNode> {
            Err(VfsError::Unsupported("mock".to_string()))
        }
    }

    struct MockDavFactory {
        payload: Bytes,
        range_calls: Arc<AtomicUsize>,
    }

    impl ProviderFactory for MockDavFactory {
        fn provider_type(&self) -> &'static str {
            "mock_dav"
        }

        fn create(&self, _config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
            Ok(Arc::new(MockMediaProvider {
                payload: self.payload.clone(),
                range_calls: Arc::clone(&self.range_calls),
            }))
        }
    }

    #[tokio::test]
    async fn webdav_exposes_stable_etag_and_reuses_buffered_read_handle_with_seek() {
        let tmp_dir = std::env::temp_dir().join(format!("cdrs_dav_test_{}", uuid::Uuid::new_v4()));
        let engine = VfsEngine::open_in_memory(tmp_dir.clone())
            .await
            .expect("engine");
        let total = 2 * 1024 * 1024;
        let raw: Vec<u8> = (0..total).map(|i| ((i * 31) % 251) as u8).collect();
        let range_calls = Arc::new(AtomicUsize::new(0));
        engine
            .register_factory(Arc::new(MockDavFactory {
                payload: Bytes::from(raw.clone()),
                range_calls: Arc::clone(&range_calls),
            }))
            .await;
        engine
            .create_mount(CreateMountRequest {
                name: "影库".into(),
                mount_path: "/movies".into(),
                provider_type: "mock_dav".into(),
                config_json: serde_json::json!({}),
                middlewares: MiddlewareConfig::default(),
                cache_policy: CachePolicy {
                    read_ahead_chunks: 0,
                    ..CachePolicy::default()
                },
                meta_ttl_secs: 60,
            })
            .await
            .expect("mount");

        let fs = VfsDavFs {
            engine: Arc::clone(&engine),
        };
        let dav_path = DavPath::new("/movies/demo.mkv").expect("dav path");
        let meta1 = fs.metadata(&dav_path).await.expect("meta1");
        let meta2 = fs.metadata(&dav_path).await.expect("meta2");
        let etag1 = meta1.etag().expect("etag must be present");
        assert_eq!(etag1, meta2.etag().expect("etag2"));
        assert!(etag1.contains("fid_demo_mkv"));

        // 连续 16 次 64 KiB 读取（共 1 MiB）借助内部 256 KiB 缓冲只拉 4 次 256K 热块，随后 Seek 到尾部逐字节准确
        let mut file = fs
            .open(
                &dav_path,
                OpenOptions {
                    read: true,
                    ..OpenOptions::default()
                },
            )
            .await
            .expect("open");
        let mut head_read = Vec::with_capacity(1024 * 1024);
        for _ in 0..16 {
            let chunk = file.read_bytes(64 * 1024).await.expect("read 64k");
            head_read.extend_from_slice(&chunk);
        }
        assert_eq!(head_read, &raw[0..1024 * 1024]);
        assert_eq!(range_calls.load(Ordering::SeqCst), 4);

        let pos = file.seek(SeekFrom::End(-(64 * 1024))).await.expect("seek tail");
        assert_eq!(pos, (total - 64 * 1024) as u64);
        let tail = file.read_bytes(64 * 1024).await.expect("read tail");
        assert_eq!(tail.as_ref(), &raw[total - 64 * 1024..]);

        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }
}
