use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::mpsc;
use tokio_util::io::ReaderStream;
use vfs_core::{
    normalize_virtual_path, split_parent_and_name, ByteStream, DownloadTarget, ListOptions,
    NodeKind, ProviderFactory, ProviderHealth, StorageProvider, TransferStage, UploadContext,
    UploadPayload, UploadProgressUpdate, VfsError, VfsNode, VfsResult,
};

/// 本地文件夹驱动配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalProviderConfig {
    /// 映射的宿主机本地目录路径
    pub root_dir: PathBuf,
}

/// 本地目录存储驱动（支持完整读写与 Range 流式读取，用于本地闭环与联调）
pub struct LocalProvider {
    root_dir: PathBuf,
}

impl LocalProvider {
    pub fn new(root_dir: PathBuf) -> VfsResult<Self> {
        if !root_dir.exists() {
            return Err(VfsError::Config(format!(
                "本地挂载目录不存在: {}",
                root_dir.display()
            )));
        }
        let canonical = std::fs::canonicalize(&root_dir)?;
        if !canonical.is_dir() {
            return Err(VfsError::Config(format!(
                "本地挂载目标不是目录: {}",
                canonical.display()
            )));
        }
        Ok(Self {
            root_dir: canonical,
        })
    }

    /// 将规范化虚拟路径安全映射为宿主机真实路径，阻断越权穿越
    fn resolve_fs_path(&self, node_id: &str) -> VfsResult<(String, PathBuf)> {
        let normalized = normalize_virtual_path(node_id)?;
        let rel = normalized.trim_start_matches('/');
        let full = if rel.is_empty() {
            self.root_dir.clone()
        } else {
            self.root_dir.join(rel)
        };

        // 若路径已存在，额外校验 canonical 路径未逃逸出 root_dir（防止软链接越权）
        if full.exists() {
            let canonical = std::fs::canonicalize(&full)?;
            if !canonical.starts_with(&self.root_dir) {
                return Err(VfsError::InvalidPath(format!(
                    "拒绝访问超出根目录的路径: {node_id}"
                )));
            }
        }
        Ok((normalized, full))
    }

    async fn metadata_to_node(&self, normalized_path: &str, fs_path: &Path) -> VfsResult<VfsNode> {
        let meta = tokio::fs::metadata(fs_path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                VfsError::NotFound(normalized_path.to_string())
            } else {
                VfsError::Io(err)
            }
        })?;

        let kind = if meta.is_dir() {
            NodeKind::Directory
        } else {
            NodeKind::File
        };
        let modified_at = meta.modified().ok().map(DateTime::<Utc>::from);
        let (parent_id, name) = if normalized_path == "/" {
            (
                "/".to_string(),
                self.root_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("local")
                    .to_string(),
            )
        } else {
            split_parent_and_name(normalized_path)
                .unwrap_or_else(|| ("/".to_string(), normalized_path.to_string()))
        };

        Ok(VfsNode {
            id: normalized_path.to_string(),
            parent_id,
            name,
            kind,
            size: if kind == NodeKind::Directory {
                0
            } else {
                meta.len()
            },
            modified_at,
            hash: None,
            extra: HashMap::new(),
        })
    }
}

#[async_trait]
impl StorageProvider for LocalProvider {
    fn provider_type(&self) -> &'static str {
        "local"
    }

    fn root_id(&self) -> &str {
        "/"
    }

    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        let meta = tokio::fs::metadata(&self.root_dir).await?;
        Ok(ProviderHealth {
            ok: meta.is_dir(),
            message: format!("本地目录可用: {}", self.root_dir.display()),
            total_bytes: None,
            used_bytes: None,
        })
    }

    async fn list_dir(&self, dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
        let (normalized_dir, fs_dir) = self.resolve_fs_path(dir_id)?;
        let mut entries = tokio::fs::read_dir(&fs_dir).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                VfsError::NotFound(normalized_dir.clone())
            } else {
                VfsError::Io(err)
            }
        })?;

        let mut nodes = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let file_name = entry.file_name().to_string_lossy().to_string();
            let child_virtual = if normalized_dir == "/" {
                format!("/{file_name}")
            } else {
                format!("{normalized_dir}/{file_name}")
            };
            if let Ok(node) = self.metadata_to_node(&child_virtual, &entry.path()).await {
                nodes.push(node);
            }
        }

        nodes.sort_by(|a, b| {
            let dir_ord = (b.kind == NodeKind::Directory).cmp(&(a.kind == NodeKind::Directory));
            dir_ord.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(nodes)
    }

    async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
        let (normalized, fs_path) = self.resolve_fs_path(node_id)?;
        self.metadata_to_node(&normalized, &fs_path).await
    }

    async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
        let (_, fs_path) = self.resolve_fs_path(node_id)?;
        if !fs_path.is_file() {
            return Err(VfsError::NotFound(node_id.to_string()));
        }
        Ok(DownloadTarget {
            url: format!("file://{}", fs_path.display()),
            headers: HashMap::new(),
            allow_302: false,
            expires_at: Utc::now() + Duration::hours(24),
        })
    }

    async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
        let (normalized, fs_path) = self.resolve_fs_path(node_id)?;
        let mut file = tokio::fs::File::open(&fs_path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                VfsError::NotFound(normalized)
            } else {
                VfsError::Io(err)
            }
        })?;

        let meta = file.metadata().await?;
        let clamped_end = end.min(meta.len());
        if start >= clamped_end {
            return Ok(Box::pin(futures_util::stream::empty()));
        }

        file.seek(SeekFrom::Start(start)).await?;
        let len = clamped_end - start;
        let reader = file.take(len);
        let stream = ReaderStream::with_capacity(reader, 64 * 1024)
            .map(|res| res.map_err(VfsError::Io));
        Ok(Box::pin(stream))
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
        if name.contains('/') || name.contains('\\') || name == ".." || name == "." || name.is_empty()
        {
            return Err(VfsError::InvalidPath(format!("非法目录名: {name}")));
        }
        let (parent_norm, parent_fs) = self.resolve_fs_path(parent_id)?;
        let target_fs = parent_fs.join(name);
        tokio::fs::create_dir_all(&target_fs).await?;
        let target_virtual = if parent_norm == "/" {
            format!("/{name}")
        } else {
            format!("{parent_norm}/{name}")
        };
        self.metadata_to_node(&target_virtual, &target_fs).await
    }

    async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()> {
        if new_name.contains('/') || new_name.contains('\\') || new_name == ".." || new_name.is_empty()
        {
            return Err(VfsError::InvalidPath(format!("非法新名称: {new_name}")));
        }
        let (norm, src_fs) = self.resolve_fs_path(node_id)?;
        if norm == "/" {
            return Err(VfsError::InvalidPath("不能重命名根目录".to_string()));
        }
        let parent_fs = src_fs
            .parent()
            .ok_or_else(|| VfsError::InvalidPath("无法定位父目录".to_string()))?;
        let dst_fs = parent_fs.join(new_name);
        tokio::fs::rename(&src_fs, &dst_fs).await?;
        Ok(())
    }

    async fn delete(&self, node_id: &str) -> VfsResult<()> {
        let (norm, fs_path) = self.resolve_fs_path(node_id)?;
        if norm == "/" {
            return Err(VfsError::InvalidPath("禁止删除挂载根目录".to_string()));
        }
        let meta = tokio::fs::metadata(&fs_path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                VfsError::NotFound(norm)
            } else {
                VfsError::Io(err)
            }
        })?;
        if meta.is_dir() {
            tokio::fs::remove_dir_all(&fs_path).await?;
        } else {
            tokio::fs::remove_file(&fs_path).await?;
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
        let (tx, mut rx) = mpsc::channel::<UploadProgressUpdate>(32);
        let fwd = tokio::spawn(async move {
            while let Some(up) = rx.recv().await {
                let _ = progress_tx.send(up.done_bytes).await;
            }
        });
        let ctx = UploadContext::new(
            tx,
            vfs_core::BandwidthThrottle::new(0),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let res = self
            .upload_payload(parent_id, file_name, UploadPayload::local_file(local_path.to_path_buf()), ctx)
            .await;
        let _ = fwd.await;
        res
    }

    async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        if file_name.contains('/') || file_name.contains('\\') || file_name == ".." || file_name.is_empty()
        {
            return Err(VfsError::InvalidPath(format!("非法文件名: {file_name}")));
        }
        let (parent_norm, parent_fs) = self.resolve_fs_path(parent_id)?;
        let dst_fs = parent_fs.join(file_name);

        let mut dst = tokio::fs::File::create(&dst_fs).await?;
        let mut copied = 0_u64;
        let write_res: VfsResult<()> = async {
            match payload {
                UploadPayload::Memory { data, .. } => {
                    let total = data.len() as u64;
                    let mut offset = 0_usize;
                    while offset < data.len() {
                        ctx.wait_if_paused().await?;
                        let end = (offset + 64 * 1024).min(data.len());
                        let slice = &data[offset..end];
                        ctx.throttle.consume(slice.len() as u64).await;
                        dst.write_all(slice).await?;
                        offset = end;
                        copied = offset as u64;
                        ctx.report(UploadProgressUpdate {
                            stage: TransferStage::Uploading,
                            done_bytes: copied,
                            total_bytes: total,
                            part_index: Some(1),
                            part_total: Some(1),
                        });
                    }
                }
                UploadPayload::LocalFile { path, .. } => {
                    let total = tokio::fs::metadata(&path).await?.len();
                    let mut src = tokio::fs::File::open(&path).await?;
                    let mut buf = vec![0_u8; 64 * 1024];
                    loop {
                        ctx.wait_if_paused().await?;
                        let n = src.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }
                        ctx.throttle.consume(n as u64).await;
                        dst.write_all(&buf[..n]).await?;
                        copied += n as u64;
                        ctx.report(UploadProgressUpdate {
                            stage: TransferStage::Uploading,
                            done_bytes: copied,
                            total_bytes: total,
                            part_index: Some(1),
                            part_total: Some(1),
                        });
                    }
                }
            }
            dst.flush().await?;
            Ok(())
        }
        .await;

        if let Err(err) = write_res {
            drop(dst);
            let _ = tokio::fs::remove_file(&dst_fs).await;
            return Err(err);
        }

        let dst_virtual = if parent_norm == "/" {
            format!("/{file_name}")
        } else {
            format!("{parent_norm}/{file_name}")
        };
        self.metadata_to_node(&dst_virtual, &dst_fs).await
    }
}

/// 本地目录驱动工厂
pub struct LocalProviderFactory;

impl ProviderFactory for LocalProviderFactory {
    fn provider_type(&self) -> &'static str {
        "local"
    }

    fn create(&self, config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
        let parsed: LocalProviderConfig = serde_json::from_value(config.clone())
            .map_err(|e| VfsError::Config(format!("解析 LocalProvider 配置失败: {e}")))?;
        Ok(Arc::new(LocalProvider::new(parsed.root_dir)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_provider_crud_and_range_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("hello.txt"), b"0123456789abcdef").expect("write");
        let provider = LocalProvider::new(tmp.path().to_path_buf()).expect("provider");

        let nodes = provider
            .list_dir("/", &ListOptions::default())
            .await
            .expect("list_dir");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "hello.txt");
        assert_eq!(nodes[0].size, 16);

        let mut stream = provider
            .read_range("/hello.txt", 4, 12)
            .await
            .expect("read_range");
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(out, b"456789ab");

        // 校验路径穿越拦截
        let err = provider.stat("/../etc/passwd").await.unwrap_err();
        assert!(matches!(err, VfsError::InvalidPath(_)));
    }
}
