pub mod api;
pub mod finder_action;
pub mod grpc;
pub mod http_proxy;
pub mod state;
pub mod webdav;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::HeaderValue;
use axum::routing::MethodRouter;
use axum::Router;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::trace::TraceLayer;

pub use grpc::serve_grpc;
pub use state::GatewayState;

/// 组装核心网关路由：管理 REST/WS API、HTTP Range/302 代理、WebDAV 网关
pub fn build_gateway_router(state: GatewayState) -> Router {
    let dav_handler = webdav::build_webdav_handler(Arc::clone(&state.engine));
    // 使用 MethodRouter::fallback 以完整承接 PROPFIND/PROPPATCH/MKCOL/MOVE/COPY/LOCK 等 WebDAV 扩展方法
    let dav_route = MethodRouter::new()
        .fallback(move |req: Request| webdav::handle_webdav(dav_handler.clone(), req));

    // 管理 API 仅允许本机回环/Tauri Origin 跨域，防止恶意网页对 127.0.0.1 发起 CSRF
    let api_cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _| {
            origin
                .to_str()
                .map(finder_action::is_trusted_loopback_origin)
                .unwrap_or(false)
        }))
        .allow_methods(Any)
        .allow_headers(Any);

    // 流式代理保持宽松 CORS 便于外部播放器与 Web 媒体播放
    let stream_cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let api_routes = Router::new()
        .nest("/api/v1", api::api_router())
        .layer(api_cors);
    let stream_routes = http_proxy::stream_router().layer(stream_cors);

    Router::new()
        .merge(api_routes)
        .merge(stream_routes)
        .route("/dav", dav_route.clone())
        .route("/dav/", dav_route.clone())
        .route("/dav/{*path}", dav_route)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// 绑定并启动 HTTP + WebDAV 网关服务
pub async fn serve_http(router: Router, addr: SocketAddr) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router).await
}
