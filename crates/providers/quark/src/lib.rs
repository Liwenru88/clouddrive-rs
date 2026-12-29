pub mod client;
pub mod cookie;
pub mod models;
pub mod qr_login;
pub mod upload;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use vfs_core::{
    ByteStream, DownloadTarget, ListOptions, ProviderContext, ProviderFactory, ProviderHealth,
    StorageProvider, UploadContext, UploadPayload, VfsError, VfsNode, VfsResult,
};

pub use client::QuarkClient;
pub use cookie::CookieJarState;
pub use models::{
    serde_lenient, QuarkProviderConfig, QUARK_DEFAULT_API_BASE, QUARK_DEFAULT_REFERER,
    QUARK_DEFAULT_UA,
};
pub use qr_login::{
    QuarkQrEndpoints, QuarkQrLoginManager, QuarkQrPollReply, QuarkQrSessionReply, QuarkQrStatus,
};

/// 夸克网盘原生驱动（PC/Web Cookie 路线）
pub struct QuarkProvider {
    client: QuarkClient,
}

impl QuarkProvider {
    pub fn new(config: QuarkProviderConfig) -> VfsResult<Self> {
        Self::with_context(config, ProviderContext::default())
    }

    pub fn with_context(config: QuarkProviderConfig, ctx: ProviderContext) -> VfsResult<Self> {
        let client = QuarkClient::new(config, ctx)?;
        Ok(Self { client })
    }

    pub fn cookie_jar(&self) -> &CookieJarState {
        self.client.cookie_jar()
    }
}

#[async_trait]
impl StorageProvider for QuarkProvider {
    fn provider_type(&self) -> &'static str {
        "quark"
    }

    fn root_id(&self) -> &str {
        &self.client.config().root_fid
    }

    async fn health_check(&self) -> VfsResult<ProviderHealth> {
        self.client.health_check().await
    }

    async fn list_dir(&self, dir_id: &str, _options: &ListOptions) -> VfsResult<Vec<VfsNode>> {
        self.client.list_dir(dir_id).await
    }

    async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
        self.client.stat(node_id).await
    }

    async fn resolve_download(&self, node_id: &str) -> VfsResult<DownloadTarget> {
        self.client.resolve_download(node_id, false).await
    }

    async fn resolve_downloads_batch(
        &self,
        node_ids: &[String],
    ) -> VfsResult<HashMap<String, DownloadTarget>> {
        self.client.resolve_downloads_batch(node_ids).await
    }

    async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
        self.client.read_range(node_id, start, end).await
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
        self.client.create_dir(parent_id, name).await
    }

    async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()> {
        self.client.rename(node_id, new_name).await
    }

    async fn delete(&self, node_id: &str) -> VfsResult<()> {
        self.client.delete(node_id).await
    }

    async fn try_rapid_upload(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
    ) -> VfsResult<Option<VfsNode>> {
        self.client
            .try_rapid_upload(parent_id, file_name, local_path)
            .await
    }

    async fn try_rapid_upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: &mut UploadPayload,
        ctx: &UploadContext,
    ) -> VfsResult<Option<VfsNode>> {
        self.client
            .try_rapid_upload_payload(parent_id, file_name, payload, ctx)
            .await
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
        progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode> {
        self.client
            .upload_file(parent_id, file_name, local_path, progress_tx)
            .await
    }

    async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        self.client
            .upload_payload(parent_id, file_name, payload, ctx)
            .await
    }
}

/// 夸克网盘驱动工厂
pub struct QuarkProviderFactory;

impl ProviderFactory for QuarkProviderFactory {
    fn provider_type(&self) -> &'static str {
        "quark"
    }

    fn create(&self, config: &serde_json::Value) -> VfsResult<Arc<dyn StorageProvider>> {
        self.create_with_context(config, ProviderContext::default())
    }

    fn create_with_context(
        &self,
        config: &serde_json::Value,
        ctx: ProviderContext,
    ) -> VfsResult<Arc<dyn StorageProvider>> {
        let parsed: QuarkProviderConfig = serde_json::from_value(config.clone())
            .map_err(|e| VfsError::Config(format!("解析 QuarkProvider 配置失败: {e}")))?;
        Ok(Arc::new(QuarkProvider::with_context(parsed, ctx)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Query, State};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use futures_util::StreamExt;
    use serde::Deserialize;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[test]
    fn cookie_jar_merges_puus_renewal() {
        let jar = CookieJarState::from_cookie_header("__pus=abc; __puus=old_token; kps=xyz");
        let changed = jar.merge_set_cookie_headers([
            "__puus=new_token_123; Path=/; HttpOnly; Secure",
            "__pus=abc; Path=/",
        ]);
        assert!(changed);
        let merged = jar.to_cookie_header();
        assert!(merged.contains("__puus=new_token_123"));
        assert!(merged.contains("kps=xyz"));
        assert!(!jar.merge_set_cookie_headers(["__puus=new_token_123; Path=/"]));
    }

    #[test]
    fn lenient_u64_handles_string_and_number() {
        #[derive(Deserialize)]
        struct Sample {
            #[serde(deserialize_with = "serde_lenient::deserialize_u64")]
            size: u64,
        }
        let a: Sample = serde_json::from_str(r#"{"size": "1048576"}"#).expect("str");
        let b: Sample = serde_json::from_str(r#"{"size": 2048}"#).expect("num");
        let c: Sample = serde_json::from_str(r#"{"size": null}"#).expect("null");
        assert_eq!(a.size, 1048576);
        assert_eq!(b.size, 2048);
        assert_eq!(c.size, 0);
    }

    struct MockQuarkState {
        base_url: String,
        download_calls: AtomicUsize,
    }

    #[tokio::test]
    async fn quark_provider_end_to_end_with_mock_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("local_addr");
        let base_url = format!("http://{addr}");

        let state = Arc::new(MockQuarkState {
            base_url: base_url.clone(),
            download_calls: AtomicUsize::new(0),
        });

        let app = Router::new()
            .route(
                "/1/clouddrive/member",
                get(|| async {
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        header::SET_COOKIE,
                        header::HeaderValue::from_static("__puus=renewed_puus_999; Path=/"),
                    );
                    (
                        headers,
                        Json(json!({
                            "status": 200,
                            "code": 0,
                            "message": "ok",
                            "data": {
                                "member_type": "SVIP",
                                "total_capacity": "6597069766656",
                                "use_capacity": 1073741824
                            }
                        })),
                    )
                }),
            )
            .route(
                "/1/clouddrive/file/sort",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let page = q.get("_page").map(|s| s.as_str()).unwrap_or("1");
                    if page == "1" {
                        Json(json!({
                            "status": 200,
                            "code": 0,
                            "data": {
                                "list": [
                                    {
                                        "fid": "f_movie",
                                        "pdir_fid": "0",
                                        "file_name": "4k_demo.mkv",
                                        "size": "32",
                                        "dir": false,
                                        "file": true,
                                        "l_updated_at": 1735000000000_u64
                                    }
                                ]
                            },
                            "metadata": { "_total": 1, "_count": 1 }
                        }))
                    } else {
                        Json(json!({
                            "status": 200,
                            "code": 0,
                            "data": { "list": [] },
                            "metadata": { "_total": 1, "_count": 0 }
                        }))
                    }
                }),
            )
            .route(
                "/1/clouddrive/file/download",
                post(|State(st): State<Arc<MockQuarkState>>| async move {
                    let call_idx = st.download_calls.fetch_add(1, Ordering::SeqCst);
                    let url = if call_idx == 0 {
                        format!("{}/cdn/stale", st.base_url)
                    } else {
                        format!("{}/cdn/fresh", st.base_url)
                    };
                    Json(json!({
                        "status": 200,
                        "code": 0,
                        "data": [
                            {
                                "fid": "f_movie",
                                "file_name": "4k_demo.mkv",
                                "size": 32,
                                "download_url": url
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/cdn/stale",
                get(|| async { StatusCode::PRECONDITION_FAILED }),
            )
            .route(
                "/cdn/fresh",
                get(|headers: HeaderMap| async move {
                    // 校验必需的 Cookie / Referer / Range 请求头防 412
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let referer = headers
                        .get(header::REFERER)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let range = headers
                        .get(header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !cookie.contains("__puus=renewed_puus_999")
                        || !referer.contains("pan.quark.cn")
                        || range != "bytes=4-11"
                    {
                        return StatusCode::PRECONDITION_FAILED.into_response();
                    }
                    (StatusCode::PARTIAL_CONTENT, "456789ab").into_response()
                }),
            )
            .with_state(state.clone());

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let persisted_cookies = Arc::new(Mutex::new(Vec::<String>::new()));
        let persisted_clone = Arc::clone(&persisted_cookies);
        let ctx = ProviderContext {
            mount_id: "quark-test".to_string(),
            on_cookie_updated: Some(Arc::new(move |new_cookie| {
                persisted_clone.lock().expect("lock").push(new_cookie);
            })),
            events: None,
        };

        let cfg = QuarkProviderConfig {
            cookie: "__pus=init; __puus=old_puus".to_string(),
            root_fid: "0".to_string(),
            prefer_transcode_302: false,
            user_agent: QUARK_DEFAULT_UA.to_string(),
            referer: QUARK_DEFAULT_REFERER.to_string(),
            api_base_url: format!("{base_url}/1/clouddrive"),
            network: Default::default(),
        };

        let provider = QuarkProvider::with_context(cfg, ctx).expect("create quark");

        // 1. 测活：解析 SVIP 容量并捕获 Set-Cookie 自动续期回写
        let health = provider.health_check().await.expect("health");
        assert!(health.ok);
        assert_eq!(health.total_bytes, Some(6597069766656));
        assert_eq!(health.used_bytes, Some(1073741824));
        let saved = persisted_cookies.lock().expect("lock");
        assert_eq!(saved.len(), 1);
        assert!(saved[0].contains("__puus=renewed_puus_999"));
        drop(saved);

        // 2. 列目录
        let nodes = provider
            .list_dir("0", &ListOptions::default())
            .await
            .expect("list_dir");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, "f_movie");
        assert_eq!(nodes[0].size, 32);

        // 3. 分片流式读取：首次 CDN 返回 412 -> 自动刷新直链并携带续期后的 Cookie 重试成功
        let mut stream = provider
            .read_range("f_movie", 4, 12)
            .await
            .expect("read_range with 412 recovery");
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(out, b"456789ab");
        assert_eq!(state.download_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn quark_provider_upload_supports_rapid_and_multipart_oss() {
        use axum::body::Bytes;
        use axum::routing::put;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://{addr}");

        let oss_parts = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let oss_completed = Arc::new(AtomicUsize::new(0));
        let finish_called = Arc::new(AtomicUsize::new(0));

        let parts_clone = Arc::clone(&oss_parts);
        let completed_clone = Arc::clone(&oss_completed);
        let finish_clone = Arc::clone(&finish_called);
        let oss_base = format!("{base_url}/oss");

        let app = Router::new()
            .route(
                "/1/clouddrive/file/upload/pre",
                post({
                    let oss_base = oss_base.clone();
                    move |Json(body): Json<serde_json::Value>| {
                        let oss_base = oss_base.clone();
                        async move {
                            let fname = body["file_name"].as_str().unwrap_or("");
                            Json(json!({
                                "status": 200,
                                "code": 0,
                                "data": {
                                    "task_id": if fname == "rapid.bin" { "t_rapid" } else { "t_multi" },
                                    "finish": false,
                                    "upload_id": "up_123",
                                    "obj_key": "obj/test.bin",
                                    "upload_url": oss_base,
                                    "fid": "fid_pre_1",
                                    "bucket": "pds-bucket",
                                    "auth_info": "auth_tok",
                                    "callback": {"callbackUrl": "https://example.com/cb"}
                                },
                                "metadata": { "part_size": 8 }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/1/clouddrive/file/update/hash",
                post(|Json(body): Json<serde_json::Value>| async move {
                    let is_rapid = body["task_id"].as_str() == Some("t_rapid");
                    Json(json!({
                        "status": 200,
                        "code": 0,
                        "data": {
                            "finish": is_rapid,
                            "fid": if is_rapid { "fid_rapid_ok" } else { "" }
                        }
                    }))
                }),
            )
            .route(
                "/1/clouddrive/file/upload/auth",
                post(|Json(body): Json<serde_json::Value>| async move {
                    let meta = body["auth_meta"].as_str().unwrap_or("");
                    assert!(meta.contains("x-oss-date:"));
                    Json(json!({
                        "status": 200,
                        "code": 0,
                        "data": { "auth_key": "OSS fake:sig" }
                    }))
                }),
            )
            .route(
                "/oss/obj/test.bin",
                put({
                    let parts_clone = Arc::clone(&parts_clone);
                    move |body: Bytes| {
                        let parts_clone = Arc::clone(&parts_clone);
                        async move {
                            parts_clone.lock().expect("lock").push(body.to_vec());
                            let mut h = HeaderMap::new();
                            h.insert(header::ETAG, header::HeaderValue::from_static("\"etag-part\""));
                            (StatusCode::OK, h)
                        }
                    }
                })
                .post({
                    let completed_clone = Arc::clone(&completed_clone);
                    move |headers: HeaderMap, body: Bytes| {
                        let completed_clone = Arc::clone(&completed_clone);
                        async move {
                            assert!(headers.contains_key("x-oss-callback"));
                            assert!(headers.contains_key("content-md5"));
                            let xml = String::from_utf8_lossy(&body);
                            assert!(xml.contains("<CompleteMultipartUpload>"));
                            completed_clone.fetch_add(1, Ordering::SeqCst);
                            StatusCode::OK
                        }
                    }
                }),
            )
            .route(
                "/1/clouddrive/file/upload/finish",
                post({
                    let finish_clone = Arc::clone(&finish_clone);
                    move || {
                        let finish_clone = Arc::clone(&finish_clone);
                        async move {
                            finish_clone.fetch_add(1, Ordering::SeqCst);
                            Json(json!({
                                "status": 200,
                                "code": 0,
                                "data": { "fid": "fid_multi_ok" }
                            }))
                        }
                    }
                }),
            );

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = QuarkProviderConfig {
            cookie: "__pus=ok; __puus=ok".to_string(),
            root_fid: "0".to_string(),
            prefer_transcode_302: false,
            user_agent: QUARK_DEFAULT_UA.to_string(),
            referer: QUARK_DEFAULT_REFERER.to_string(),
            api_base_url: format!("{base_url}/1/clouddrive"),
            network: Default::default(),
        };
        let provider = QuarkProvider::new(cfg).expect("provider");

        let tmp = std::env::temp_dir().join(format!("quark_up_{}.bin", std::process::id()));
        std::fs::write(&tmp, b"0123456789abcdefghij").expect("write tmp");

        // 1. 测试 Stage 1 预处理秒传路径（try_rapid_upload）
        let rapid_hit = provider
            .try_rapid_upload("0", "rapid.bin", &tmp)
            .await
            .expect("try_rapid_upload hit");
        assert_eq!(
            rapid_hit.expect("should hit rapid").id,
            "fid_rapid_ok"
        );
        let rapid_miss = provider
            .try_rapid_upload("0", "multi.bin", &tmp)
            .await
            .expect("try_rapid_upload miss");
        assert!(rapid_miss.is_none());

        // 2. 测试常规 upload_file 秒传路径
        let (tx1, _rx1) = mpsc::channel(8);
        let node1 = provider
            .upload_file("0", "rapid.bin", &tmp, tx1)
            .await
            .expect("rapid upload");
        assert_eq!(node1.id, "fid_rapid_ok");
        assert_eq!(oss_parts.lock().expect("lock").len(), 0);

        // 2. 测试多分片 OSS PUT (20 bytes / 8 bytes = 3 parts) + Complete + Finish
        let (tx2, mut rx2) = mpsc::channel(8);
        let node2 = provider
            .upload_file("0", "multi.bin", &tmp, tx2)
            .await
            .expect("multipart upload");
        assert_eq!(node2.id, "fid_multi_ok");
        assert_eq!(oss_parts.lock().expect("lock").len(), 3);
        assert_eq!(oss_completed.load(Ordering::SeqCst), 1);
        assert_eq!(finish_called.load(Ordering::SeqCst), 1);
        let mut last_progress = 0;
        while let Ok(p) = rx2.try_recv() {
            last_progress = p;
        }
        assert_eq!(last_progress, 20);

        let _ = std::fs::remove_file(&tmp);
    }

    #[tokio::test]
    async fn quark_download_uses_pc_client_ua_dedups_concurrent_resolves_and_guards_200_ok() {
        assert!(QUARK_DEFAULT_UA.contains("quark-cloud-drive/"));
        assert!(QUARK_DEFAULT_UA.contains("Electron/"));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://{addr}");

        let download_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_route = Arc::clone(&download_calls);
        let cdn_url = format!("{base_url}/cdn/range200");

        let app = Router::new()
            .route(
                "/1/clouddrive/file/download",
                post(move |headers: HeaderMap| {
                    let calls = Arc::clone(&calls_for_route);
                    let cdn_url = cdn_url.clone();
                    async move {
                        let ua = headers
                            .get(header::USER_AGENT)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if !ua.contains("quark-cloud-drive/") {
                            return Json(json!({
                                "status": 400,
                                "code": 23018,
                                "message": "download file size limit"
                            }));
                        }
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                        Json(json!({
                            "status": 200,
                            "code": 0,
                            "data": [{
                                "fid": "f_big",
                                "file_name": "big_movie.mp4",
                                "size": 1024,
                                "download_url": cdn_url
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/cdn/range200",
                get(|headers: HeaderMap| async move {
                    // CDN 下载不应携带多余的 Origin 头
                    if headers.contains_key(header::ORIGIN) {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    let payload: Vec<u8> = (0..1024_u32).map(|i| (i % 251) as u8).collect();
                    (StatusCode::OK, payload).into_response()
                }),
            );

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = QuarkProviderConfig {
            cookie: "__pus=ok; __puus=ok".to_string(),
            root_fid: "0".to_string(),
            prefer_transcode_302: false,
            user_agent: String::new(), // 验证空 UA 自动回退至夸克桌面客户端 UA
            referer: QUARK_DEFAULT_REFERER.to_string(),
            api_base_url: format!("{base_url}/1/clouddrive"),
            network: Default::default(),
        };
        let provider = Arc::new(QuarkProvider::new(cfg).expect("provider"));

        // 1. 6 路并发取链应被单飞去重为 1 次 /file/download
        let mut handles = Vec::new();
        for _ in 0..6 {
            let p = Arc::clone(&provider);
            handles.push(tokio::spawn(async move { p.resolve_download("f_big").await }));
        }
        for h in handles {
            let target = h.await.expect("join").expect("resolve");
            assert!(target.url.ends_with("/cdn/range200"));
        }
        assert_eq!(download_calls.load(Ordering::SeqCst), 1);

        // 2. CDN 返回 HTTP 200 OK 且 start == 0 时严格截断为 16 字节，不读爆内存
        let mut s0 = provider
            .read_range("f_big", 0, 16)
            .await
            .expect("read_range start=0 with 200 ok");
        let mut out0 = Vec::new();
        while let Some(part) = s0.next().await {
            out0.extend_from_slice(&part.expect("part"));
        }
        assert_eq!(out0.len(), 16);
        let expected_prefix: Vec<u8> = (0..16_u8).collect();
        assert_eq!(out0, expected_prefix);

        // 3. CDN 返回 HTTP 200 OK 且 start > 0 时必须报错拒绝，防止返回从 0 开始的错位数据
        let err = provider
            .read_range("f_big", 16, 32)
            .await
            .err()
            .expect("start>0 with 200 OK must error");
        assert!(err.to_string().contains("HTTP 200"));
    }

    #[tokio::test]
    async fn quark_streaming_upload_sends_explicit_content_length_reports_subchunk_progress_and_cancels()
    {
        use axum::body::Bytes;
        use axum::routing::put;
        use std::sync::atomic::AtomicBool;
        use vfs_core::{BandwidthThrottle, TransferStage, UploadProgressUpdate};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://{addr}");
        let oss_base = format!("{base_url}/oss");
        let seen_content_lengths = Arc::new(Mutex::new(Vec::<u64>::new()));
        let cl_clone = Arc::clone(&seen_content_lengths);

        let app = Router::new()
            .route(
                "/1/clouddrive/file/upload/pre",
                post({
                    let oss_base = oss_base.clone();
                    move || {
                        let oss_base = oss_base.clone();
                        async move {
                            Json(json!({
                                "status": 200,
                                "code": 0,
                                "data": {
                                    "task_id": "t_stream",
                                    "finish": false,
                                    "upload_id": "up_stream",
                                    "obj_key": "obj/stream.bin",
                                    "upload_url": oss_base,
                                    "fid": "fid_stream_pre",
                                    "bucket": "pds-bucket",
                                    "auth_info": "auth_tok",
                                    "callback": {"callbackUrl": "https://example.com/cb"}
                                },
                                "metadata": { "part_size": 1048576 }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/1/clouddrive/file/update/hash",
                post(|| async {
                    Json(json!({
                        "status": 200,
                        "code": 0,
                        "data": { "finish": false, "fid": "" }
                    }))
                }),
            )
            .route(
                "/1/clouddrive/file/upload/auth",
                post(|| async {
                    Json(json!({
                        "status": 200,
                        "code": 0,
                        "data": { "auth_key": "OSS fake:sig" }
                    }))
                }),
            )
            .route(
                "/oss/obj/stream.bin",
                put({
                    let cl_clone = Arc::clone(&cl_clone);
                    move |headers: HeaderMap, body: Bytes| {
                        let cl_clone = Arc::clone(&cl_clone);
                        async move {
                            // 阿里云 OSS 必须收到显式 Content-Length，而非 chunked
                            let cl = headers
                                .get(header::CONTENT_LENGTH)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.parse::<u64>().ok())
                                .expect("OSS PUT must include explicit Content-Length");
                            assert_eq!(cl, body.len() as u64);
                            cl_clone.lock().expect("lock").push(cl);
                            let mut h = HeaderMap::new();
                            h.insert(header::ETAG, header::HeaderValue::from_static("\"etag-stream\""));
                            (StatusCode::OK, h)
                        }
                    }
                })
                .post(|| async { StatusCode::OK }),
            )
            .route(
                "/1/clouddrive/file/upload/finish",
                post(|| async {
                    Json(json!({
                        "status": 200,
                        "code": 0,
                        "data": { "fid": "fid_stream_done" }
                    }))
                }),
            );

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = QuarkProviderConfig {
            cookie: "__pus=ok; __puus=ok".to_string(),
            root_fid: "0".to_string(),
            prefer_transcode_302: false,
            user_agent: QUARK_DEFAULT_UA.to_string(),
            referer: QUARK_DEFAULT_REFERER.to_string(),
            api_base_url: format!("{base_url}/1/clouddrive"),
            network: Default::default(),
        };
        let provider = QuarkProvider::new(cfg).expect("provider");

        // 1. 768 KiB 纯内存零拷贝流式上传（单片 1 MiB 内应产生多次 64 KiB 级递进进度事件）
        let raw = vec![0x5A_u8; 768 * 1024];
        let mut payload = UploadPayload::memory(Bytes::from(raw.clone()), None, None);
        let (tx, mut rx) = mpsc::channel::<UploadProgressUpdate>(64);
        let ctx = UploadContext::new(
            tx,
            BandwidthThrottle::new(0),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );

        let rapid = provider
            .try_rapid_upload_payload("0", "stream.bin", &mut payload, &ctx)
            .await
            .expect("stage1");
        assert!(rapid.is_none());
        assert!(
            payload.precomputed_hash().is_some(),
            "Stage 1 完成后应把哈希缓存到 payload 避免 Stage 2 重复扫描"
        );

        let node = provider
            .upload_payload("0", "stream.bin", payload, ctx)
            .await
            .expect("upload_payload");
        assert_eq!(node.id, "fid_stream_done");
        assert_eq!(*seen_content_lengths.lock().expect("lock"), vec![768 * 1024]);

        let mut uploading_points = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev.stage == TransferStage::Uploading {
                uploading_points.push(ev.done_bytes);
            }
        }
        assert!(
            uploading_points.len() >= 2,
            "单分片 768 KiB 内应至少上报 2 次以上递进进度点，实际={uploading_points:?}"
        );
        assert_eq!(*uploading_points.last().unwrap(), 768 * 1024);

        // 2. 限速 256 KB/s 时在 60ms 后取消上传，应在分片中途迅速中断并返回 VfsError::Cancelled
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel_flag);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            cancel_trigger.store(true, Ordering::SeqCst);
        });
        let (tx2, _rx2) = mpsc::channel(16);
        let ctx2 = UploadContext::new(
            tx2,
            BandwidthThrottle::new(256),
            Arc::new(AtomicBool::new(false)),
            cancel_flag,
        );
        let cancel_res = provider
            .upload_payload("0", "cancel.bin", UploadPayload::memory(Bytes::from(raw), None, None), ctx2)
            .await;
        assert!(
            matches!(cancel_res, Err(VfsError::Cancelled(_))),
            "取消令牌触发后应返回 VfsError::Cancelled，实际={cancel_res:?}"
        );
    }

    #[tokio::test]
    async fn quark_batch_resolve_downloads_splits_by_30_and_populates_cache() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://{addr}");

        let batch_sizes = Arc::new(Mutex::new(Vec::<usize>::new()));
        let batch_sizes_srv = Arc::clone(&batch_sizes);

        let app = Router::new().route(
            "/1/clouddrive/file/download",
            post(move |Json(body): Json<serde_json::Value>| {
                let sizes = Arc::clone(&batch_sizes_srv);
                async move {
                    let fids: Vec<String> = body["fids"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect();
                    sizes.lock().expect("lock").push(fids.len());
                    let data: Vec<serde_json::Value> = fids
                        .into_iter()
                        .map(|fid| {
                            json!({
                                "fid": fid,
                                "file_name": format!("{fid}.mp4"),
                                "download_url": format!("http://cdn.example/{fid}")
                            })
                        })
                        .collect();
                    Json(json!({ "status": 200, "code": 0, "data": data }))
                }
            }),
        );

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let provider = QuarkProvider::new(QuarkProviderConfig {
            cookie: "__pus=ok; __puus=ok".to_string(),
            root_fid: "0".to_string(),
            api_base_url: format!("{base_url}/1/clouddrive"),
            user_agent: QUARK_DEFAULT_UA.to_string(),
            referer: QUARK_DEFAULT_REFERER.to_string(),
            prefer_transcode_302: false,
            network: vfs_core::ProviderNetworkConfig::default(),
        })
        .expect("provider");

        let fids: Vec<String> = (0..65).map(|i| format!("fid_{i:03}")).collect();
        let resolved = provider
            .resolve_downloads_batch(&fids)
            .await
            .expect("batch resolve");
        assert_eq!(resolved.len(), 65);
        assert_eq!(
            *batch_sizes.lock().expect("lock"),
            vec![30, 30, 5],
            "65 个 fid 应严格按 30/30/5 拆成 3 次批量接口请求"
        );

        // 随后单个 resolve_download 与二次批量解链均应直接命中 download_cache，0 次新增上游请求
        let single = provider.resolve_download("fid_042").await.expect("cached single");
        assert_eq!(single.url, "http://cdn.example/fid_042");
        let resolved_again = provider
            .resolve_downloads_batch(&fids)
            .await
            .expect("cached batch");
        assert_eq!(resolved_again.len(), 65);
        assert_eq!(*batch_sizes.lock().expect("lock"), vec![30, 30, 5]);
    }

    #[tokio::test]
    async fn quark_cdn_404_refreshes_link_and_maps_deleted_file_to_not_found() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://{addr}");

        let dl_calls = Arc::new(AtomicUsize::new(0));
        let dl_calls_srv = Arc::clone(&dl_calls);
        let base_for_dl = base_url.clone();

        let app = Router::new()
            .route(
                "/1/clouddrive/file/download",
                post(move |Json(body): Json<serde_json::Value>| {
                    let calls = Arc::clone(&dl_calls_srv);
                    let base = base_for_dl.clone();
                    async move {
                        let fid = body["fids"][0].as_str().unwrap_or_default().to_string();
                        let attempt = calls.fetch_add(1, Ordering::SeqCst);
                        if fid == "fid_deleted_after_cache" && attempt == 0 {
                            // 第一次返回旧直链，随后文件在网盘外部被删除
                            Json(json!({
                                "status": 200,
                                "code": 0,
                                "data": [{
                                    "fid": fid,
                                    "file_name": "gone.mp4",
                                    "download_url": format!("{base}/cdn/404")
                                }]
                            }))
                        } else if fid == "fid_deleted_after_cache" {
                            // 第二次强刷直链复核时，夸克 API 返回 41002 文件不存在
                            Json(json!({
                                "status": 400,
                                "code": 41002,
                                "message": "文件不存在",
                                "data": null
                            }))
                        } else {
                            // 即使直链仍返回，CDN 持续 404 也应明确映射为 VfsError::NotFound
                            Json(json!({
                                "status": 200,
                                "code": 0,
                                "data": [{
                                    "fid": fid,
                                    "file_name": "always404.mp4",
                                    "download_url": format!("{base}/cdn/404")
                                }]
                            }))
                        }
                    }
                }),
            )
            .route("/cdn/404", get(|| async { StatusCode::NOT_FOUND }));

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let provider = QuarkProvider::new(QuarkProviderConfig {
            cookie: "__pus=ok; __puus=ok".to_string(),
            root_fid: "0".to_string(),
            api_base_url: format!("{base_url}/1/clouddrive"),
            user_agent: QUARK_DEFAULT_UA.to_string(),
            referer: QUARK_DEFAULT_REFERER.to_string(),
            prefer_transcode_302: false,
            network: vfs_core::ProviderNetworkConfig::default(),
        })
        .expect("provider");

        // 1. 先缓存直链，随后读取触发 CDN 404 -> 自动强刷直链复核 -> 确认返回 VfsError::NotFound
        let _ = provider
            .resolve_download("fid_deleted_after_cache")
            .await
            .expect("seed cache");
        let err1 = provider
            .read_range("fid_deleted_after_cache", 0, 1024)
            .await
            .err()
            .expect("should return NotFound");
        assert!(
            matches!(err1, VfsError::NotFound(_)),
            "CDN 404 强刷复核确认文件不存在后必须返回 VfsError::NotFound，实际={err1:?}"
        );
        assert_eq!(
            dl_calls.load(Ordering::SeqCst),
            2,
            "命中旧直链遇 404 后必须自动触发第二次 file/download 强刷复核"
        );

        // 2. 即便强刷后新直链仍返回 HTTP 404，也必须返回 VfsError::NotFound
        let err2 = provider
            .read_range("fid_always_cdn_404", 0, 1024)
            .await
            .err()
            .expect("should return NotFound");
        assert!(
            matches!(err2, VfsError::NotFound(_)),
            "复核后仍 HTTP 404 应映射为 VfsError::NotFound，实际={err2:?}"
        );
    }
}
