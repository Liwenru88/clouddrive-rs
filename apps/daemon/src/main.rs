use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use clap::Parser;
use gateway::{build_gateway_router, serve_grpc, GatewayState};
use mount::{CreateOsMountRequest, LocalMountManager, MountBackendKind};
use provider_local::LocalProviderFactory;
use provider_quark::QuarkProviderFactory;
use provider_webdav::WebDavProviderFactory;
use rust_embed::RustEmbed;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use vfs_core::{GatewayEndpoints, VfsEngine};

#[derive(RustEmbed)]
#[folder = "../desktop/web/dist"]
struct EmbeddedWebUi;

/// SkyDock 无头守护进程启动参数（适用于 NAS / Linux / Docker 及命令行直接挂载）
#[derive(Debug, Parser)]
#[command(name = "clouddrive-daemon", version, about = "SkyDock 无头云盘挂载与流式代理守护进程")]
struct Cli {
    /// HTTP 管理界面、流式代理与 WebDAV 监听地址（默认仅绑定本地回环）
    #[arg(long, env = "CLOUDDRIVE_BIND", default_value = "127.0.0.1:19798")]
    bind: SocketAddr,

    /// gRPC 控制与流接口监听地址
    #[arg(long, env = "CLOUDDRIVE_GRPC_BIND", default_value = "127.0.0.1:19799")]
    grpc_bind: SocketAddr,

    /// 数据库与磁盘分块缓存存储目录
    #[arg(long, env = "CLOUDDRIVE_DATA_DIR", default_value = "./.clouddrive-data")]
    data_dir: PathBuf,

    /// 可选：启动时自动挂载一个本地目录作为演示存储源
    #[arg(long, env = "CLOUDDRIVE_DEMO_LOCAL_DIR")]
    demo_local_dir: Option<PathBuf>,

    /// 演示本地目录对应的虚拟挂载路径
    #[arg(long, default_value = "/local-demo")]
    demo_mount_path: String,

    /// 可选：将网盘挂载到本机真实目录路径（如 ~/QuarkDrive）
    #[arg(long, env = "CLOUDDRIVE_OS_MOUNT_DIR")]
    os_mount_dir: Option<String>,

    /// 本地目录挂载后端方案：nfs | fuse | webdav
    #[arg(long, env = "CLOUDDRIVE_OS_MOUNT_BACKEND", default_value = "nfs")]
    os_mount_backend: String,

    /// 本地挂载源虚拟路径（如 /quark 或 /local-demo；留空则挂载全部网盘聚合根）
    #[arg(long, env = "CLOUDDRIVE_OS_MOUNT_SOURCE")]
    os_mount_source: Option<String>,

    /// 开启本地目录读写模式（默认只读保护）
    #[arg(long, default_value_t = false)]
    os_mount_rw: bool,

    /// 可选：对外暴露网关时的 Bearer 鉴权令牌
    #[arg(long, env = "CLOUDDRIVE_AUTH_TOKEN")]
    auth_token: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            EnvFilter::new(
                "info,clouddrive_daemon=debug,gateway=debug,mount=debug,vfs_core=debug,nfsserve::nfs_handlers=off",
            )
        }))
        .init();

    let cli = Cli::parse();

    if !cli.bind.ip().is_loopback() && cli.auth_token.is_none() {
        warn!(
            bind = %cli.bind,
            "当前监听了非回环地址且未配置 --auth-token，生产环境建议配置认证并前置 HTTPS 反向代理"
        );
    }

    let endpoints = GatewayEndpoints {
        http_endpoint: format!("http://{}", cli.bind),
        webdav_endpoint: format!("http://{}/dav/", cli.bind),
        grpc_endpoint: format!("http://{}", cli.grpc_bind),
    };

    let engine = VfsEngine::open(cli.data_dir.clone(), endpoints).await?;
    engine.register_factory(Arc::new(LocalProviderFactory)).await;
    engine.register_factory(Arc::new(QuarkProviderFactory)).await;
    engine.register_factory(Arc::new(WebDavProviderFactory)).await;
    engine.load_mounts_from_db().await?;

    if let Some(demo_dir) = cli.demo_local_dir {
        let mount = engine
            .ensure_local_demo_mount("本地演示目录", &cli.demo_mount_path, demo_dir)
            .await?;
        info!(mount_id = %mount.id, mount_path = %mount.mount_path, "已启用本地演示挂载点");
    }

    let mount_manager = LocalMountManager::new(Arc::clone(&engine));
    let gateway_router = build_gateway_router(GatewayState::new(
        Arc::clone(&engine),
        Arc::clone(&mount_manager),
        cli.auth_token,
    ));
    let app = gateway_router.fallback(serve_embedded_spa);

    // 先绑定 HTTP 监听端口再执行本地挂载（确保 WebDAV 挂载方案立即可达 /dav/）
    let http_listener = tokio::net::TcpListener::bind(cli.bind).await?;
    info!("HTTP 管理界面与流式代理已启动: http://{}/", cli.bind);
    info!("WebDAV 网关已启动: http://{}/dav/", cli.bind);
    info!("gRPC 服务已启动: http://{}", cli.grpc_bind);

    let mut http_task = tokio::spawn(async move { axum::serve(http_listener, app).await });
    let grpc_engine = Arc::clone(&engine);
    let grpc_bind = cli.grpc_bind;
    let mut grpc_task = tokio::spawn(async move { serve_grpc(grpc_engine, grpc_bind).await });

    // 恢复已配置的自动本地挂载，并处理 CLI 指定的一次性本地目录挂载
    mount_manager.restore_auto_mounts().await;

    if let Some(local_dir) = cli.os_mount_dir {
        let backend = MountBackendKind::from_str_id(&cli.os_mount_backend).ok_or_else(|| {
            anyhow::anyhow!(
                "不支持的 --os-mount-backend={}，可选值为 nfs / fuse / webdav",
                cli.os_mount_backend
            )
        })?;
        let source_mount_id = if let Some(ref src_path) = cli.os_mount_source {
            let found = engine.find_mount_by_path(src_path).await?.ok_or_else(|| {
                anyhow::anyhow!("未找到指定的挂载源路径: {src_path}")
            })?;
            Some(found.id)
        } else {
            None
        };

        let session = mount_manager
            .mount_with_options(
                CreateOsMountRequest {
                    source_mount_id,
                    backend,
                    local_dir,
                    volume_name: None,
                    read_only: !cli.os_mount_rw,
                    auto_mount: false,
                    ignore_macos_junk: true,
                    allow_other: false,
                },
                false,
            )
            .await?;
        info!(
            backend = session.backend.as_str(),
            dir = %session.local_dir,
            read_only = session.read_only,
            "已挂载至本机目录"
        );
    }

    tokio::select! {
        res = &mut http_task => {
            if let Ok(Err(err)) = res {
                error!("HTTP 网关异常退出: {err}");
            }
        }
        res = &mut grpc_task => {
            if let Ok(Err(err)) = res {
                error!("gRPC 网关异常退出: {err}");
            }
        }
        _ = shutdown_signal() => {
            info!("收到退出信号，正在卸载全部本地挂载目录并关闭服务...");
        }
    }

    mount_manager.unmount_all().await;
    http_task.abort();
    grpc_task.abort();
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// 从 `rust-embed` 内嵌产物中响应静态资源，未知前端路由回退到 `index.html`
async fn serve_embedded_spa(uri: Uri) -> Response {
    let raw_path = uri.path().trim_start_matches('/');
    let asset_path = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };

    let file = EmbeddedWebUi::get(asset_path).or_else(|| EmbeddedWebUi::get("index.html"));
    match file {
        Some(content) => {
            let mime = mime_guess::from_path(asset_path).first_or_octet_stream();
            let mut resp = Response::new(Body::from(content.data.into_owned()));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(ct) = HeaderValue::from_str(mime.as_ref()) {
                resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            }
            resp
        }
        None => (
            StatusCode::NOT_FOUND,
            "未找到前端构建产物，请先在 apps/desktop/web 中执行 pnpm build",
        )
            .into_response(),
    }
}
