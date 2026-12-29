use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use url::Url;
use vfs_core::{
    ByteStream, DownloadTarget, ListOptions, ProviderFactory, ProviderHealth, StorageProvider,
    VfsError, VfsNode, VfsResult,
};

/// 通用 WebDAV / OpenList 桥接驱动配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebDavProviderConfig {
    pub endpoint: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default = "default_base_path")]
    pub base_path: String,
    #[serde(default)]
    pub allow_insecure_tls: bool,
}

fn default_base_path() -> String {
    "/".to_string()
}

/// 通用 WebDAV 驱动骨架（支持桥接 OpenList 及任意标准 WebDAV 服务，Phase 2 补齐网络实现）
pub struct WebDavProvider {
    config: WebDavProviderConfig,
}

impl WebDavProvider {
    pub fn new(config: WebDavProviderConfig) -> VfsResult<Self> {
        Url::parse(&config.endpoint)
            .map_err(|e| VfsError::Config(format!("非法 WebDAV 地址 {}: {e}", config.endpoint)))?;
        Ok(Self { config })
    }
}

#[async_trait]
impl StorageProvider for WebDavProvider {
    fn provider_type(&self) -> &'static str {
        "webdav"
    }

    fn root_id(&self) -> &str {
        "/"
    }

    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        Ok(ProviderHealth {
            ok: true,
            message: format!(
                "WebDAVProvider 骨架已配置（目标 {}，完整 PROPFIND/Range 对接计划在 Phase 2）",
                self.config.endpoint
            ),
            total_bytes: None,
            used_bytes: None,
        })
    }

    async fn list_dir(&self, _dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
        Err(VfsError::Unsupported(
            "WebDAVProvider::list_dir 将在 Phase 2 桥接阶段实现".to_string(),
        ))
    }

    async fn stat(&self, _node_id: &str) -> VfsResult<VfsNode> {
        Err(VfsError::Unsupported(
            "WebDAVProvider::stat 将在 Phase 2 桥接阶段实现".to_string(),
        ))
    }

    async fn resolve_download(&self, _node_id: &str) -> VfsResult<DownloadTarget> {
        Err(VfsError::Unsupported(
            "WebDAVProvider::resolve_download 将在 Phase 2 桥接阶段实现".to_string(),
        ))
    }

    async fn read_range(&self, _node_id: &str, _start: u64, _end: u64) -> VfsResult<ByteStream> {
        Err(VfsError::Unsupported(
            "WebDAVProvider::read_range 将在 Phase 2 桥接阶段实现".to_string(),
        ))
    }

    async fn rename(&self, _node_id: &str, _new_name: &str) -> VfsResult<()> {
        Err(VfsError::Unsupported(
            "WebDAVProvider::rename 将在 Phase 2 桥接阶段实现".to_string(),
        ))
    }

    async fn delete(&self, _node_id: &str) -> VfsResult<()> {
        Err(VfsError::Unsupported(
            "WebDAVProvider::delete 将在 Phase 2 桥接阶段实现".to_string(),
        ))
    }

    async fn upload_file(
        &self,
        _parent_id: &str,
        _file_name: &str,
        _local_path: &Path,
        _progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode> {
        Err(VfsError::Unsupported(
            "WebDAVProvider::upload_file 将在 Phase 2 桥接阶段实现".to_string(),
        ))
    }
}

/// WebDAV 驱动工厂
pub struct WebDavProviderFactory;

impl ProviderFactory for WebDavProviderFactory {
    fn provider_type(&self) -> &'static str {
        "webdav"
    }

    fn create(&self, config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
        let parsed: WebDavProviderConfig = serde_json::from_value(config.clone())
            .map_err(|e| VfsError::Config(format!("解析 WebDAVProvider 配置失败: {e}")))?;
        Ok(Arc::new(WebDavProvider::new(parsed)?))
    }
}
