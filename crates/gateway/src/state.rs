use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use mount::LocalMountManager;
use provider_quark::QuarkQrLoginManager;
use serde_json::json;
use vfs_core::{VfsEngine, VfsError};

/// 网关共享运行状态
#[derive(Clone)]
pub struct GatewayState {
    pub engine: Arc<VfsEngine>,
    pub mount_manager: Arc<LocalMountManager>,
    pub quark_qr: Arc<QuarkQrLoginManager>,
    /// 当绑定非 127.0.0.1 时可选启用 Bearer Token 保护管理接口
    pub bearer_token: Option<String>,
    /// 存放在 `<data_dir>/local_token`（0600 权限）的本机防 CSRF 密钥
    pub local_token: String,
}

impl GatewayState {
    pub fn new(
        engine: Arc<VfsEngine>,
        mount_manager: Arc<LocalMountManager>,
        bearer_token: Option<String>,
    ) -> Self {
        let http_ep = engine.http_endpoint_sync();
        let local_token =
            crate::finder_action::ensure_local_runtime_files(engine.data_dir(), &http_ep)
                .unwrap_or_else(|_| uuid::Uuid::new_v4().simple().to_string());
        Self {
            engine,
            mount_manager,
            quark_qr: Arc::new(QuarkQrLoginManager::new()),
            bearer_token,
            local_token,
        }
    }
}

/// 将领域错误统一转换为结构化 HTTP JSON 响应
pub struct ApiError(pub VfsError);

impl From<VfsError> for ApiError {
    fn from(err: VfsError) -> Self {
        Self(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            VfsError::NotFound(_) | VfsError::MountNotFound(_) => StatusCode::NOT_FOUND,
            VfsError::AlreadyExists(_) | VfsError::Cancelled(_) => StatusCode::CONFLICT,
            VfsError::InvalidPath(_) | VfsError::Config(_) => StatusCode::BAD_REQUEST,
            VfsError::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
            VfsError::AuthExpired(_) => StatusCode::UNAUTHORIZED,
            VfsError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            VfsError::PayloadTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            VfsError::Database(_)
            | VfsError::Io(_)
            | VfsError::Serialization(_)
            | VfsError::Provider(_)
            | VfsError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };

        (status, Json(json!({ "error": self.0.to_string() }))).into_response()
    }
}
