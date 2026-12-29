use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use futures_util::{StreamExt, TryStreamExt};
use moka::future::Cache;
use reqwest::header::{HeaderMap, HeaderValue, COOKIE, ORIGIN, RANGE, REFERER, SET_COOKIE, USER_AGENT};
use reqwest::{Client, Method, Proxy, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::json;
use tracing::{debug, warn};
use vfs_core::{
    ByteStream, DownloadTarget, NodeKind, ProviderContext, ProviderHealth, ProxyConfig, VfsError,
    VfsEvent, VfsNode, VfsResult,
};

use crate::cookie::CookieJarState;
use crate::models::{
    parse_quark_timestamp, QuarkCreateDirData, QuarkDownloadItem, QuarkEnvelope, QuarkFileItem,
    QuarkFileListData, QuarkMemberData, QuarkProviderConfig, QUARK_DEFAULT_UA,
};

const MAX_LIST_PAGES: u32 = 500;
const DEFAULT_PAGE_SIZE: u32 = 100;

/// 夸克 PC/Web HTTP 接口客户端（内置 Set-Cookie 自动续期、直链单飞缓存与 API/数据双代理分流）
pub struct QuarkClient {
    config: QuarkProviderConfig,
    /// 控制面 API 客户端（使用 `api_proxy`）
    api_http: Client,
    /// 数据面 CDN/OSS 客户端（使用 `data_proxy`，未配置时显式直连不绕全局代理）
    data_http: Client,
    cookie_jar: CookieJarState,
    ctx: ProviderContext,
    /// `fid -> DownloadTarget` 10 分钟短时缓存，减少并发分块读取时频繁调 `/file/download`
    download_cache: Cache<String, DownloadTarget>,
}

fn build_http_client(
    proxy_cfg: Option<&ProxyConfig>,
    force_ipv4: bool,
    read_timeout_secs: u64,
    explicit_direct_when_none: bool,
) -> VfsResult<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(read_timeout_secs.max(5)))
        .pool_max_idle_per_host(16);

    if force_ipv4 {
        builder = builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }

    if let Some(cfg) = proxy_cfg.filter(|p| !p.url.trim().is_empty()) {
        let mut proxy = Proxy::all(cfg.url.trim())
            .map_err(|e| VfsError::Config(format!("非法代理地址 {}: {e}", cfg.url)))?;
        if let (Some(u), Some(p)) = (cfg.username.as_deref(), cfg.password.as_deref()) {
            if !u.is_empty() {
                proxy = proxy.basic_auth(u, p);
            }
        }
        builder = builder.proxy(proxy);
    } else if explicit_direct_when_none {
        builder = builder.no_proxy();
    }

    builder
        .build()
        .map_err(|e| VfsError::Provider(format!("初始化 HTTP 客户端失败: {e}")))
}

impl QuarkClient {
    pub fn new(mut config: QuarkProviderConfig, ctx: ProviderContext) -> VfsResult<Self> {
        if config.cookie.trim().is_empty() {
            return Err(VfsError::Config("QuarkProvider 需要提供非空 Cookie".to_string()));
        }
        if config.user_agent.trim().is_empty() {
            config.user_agent = QUARK_DEFAULT_UA.to_string();
        }

        let api_http = build_http_client(
            config.network.api_proxy.as_ref(),
            config.network.force_ipv4,
            config.network.read_timeout_secs,
            false,
        )?;
        let data_http = build_http_client(
            config.network.data_proxy.as_ref(),
            config.network.force_ipv4,
            config.network.read_timeout_secs,
            config.network.api_proxy.is_some(),
        )?;

        let cookie_jar = CookieJarState::from_cookie_header(&config.cookie);
        let download_cache = Cache::builder()
            .max_capacity(2_048)
            .time_to_live(Duration::from_secs(600))
            .build();

        Ok(Self {
            config,
            api_http,
            data_http,
            cookie_jar,
            ctx,
            download_cache,
        })
    }

    pub fn config(&self) -> &QuarkProviderConfig {
        &self.config
    }

    pub fn cookie_jar(&self) -> &CookieJarState {
        &self.cookie_jar
    }

    /// 返回数据面 HTTP 客户端（供 OSS 分片上传直传使用）
    pub(crate) fn http_client(&self) -> &Client {
        &self.data_http
    }

    fn base_headers(&self) -> VfsResult<HeaderMap> {
        let mut headers = self.download_headers()?;
        headers.insert(ORIGIN, HeaderValue::from_static("https://pan.quark.cn"));
        Ok(headers)
    }

    /// CDN 分片下载专用请求头（仅带 User-Agent / Referer / Cookie，不附加多余 Origin 防止部分 CDN 节点风控）
    fn download_headers(&self) -> VfsResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&self.config.user_agent)
                .map_err(|e| VfsError::Config(format!("非法 User-Agent: {e}")))?,
        );
        headers.insert(
            REFERER,
            HeaderValue::from_str(&self.config.referer)
                .map_err(|e| VfsError::Config(format!("非法 Referer: {e}")))?,
        );
        let cookie_str = self.cookie_jar.to_cookie_header();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&cookie_str)
                .map_err(|e| VfsError::Config(format!("非法 Cookie 头: {e}")))?,
        );
        Ok(headers)
    }

    /// 检查并合并响应头 `Set-Cookie`，若 `__puus` 等字段刷新则回调持久化存储
    fn capture_set_cookies(&self, headers: &HeaderMap) {
        let set_cookies: Vec<&str> = headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if set_cookies.is_empty() {
            return;
        }
        if self.cookie_jar.merge_set_cookie_headers(set_cookies) {
            let updated = self.cookie_jar.to_cookie_header();
            debug!(mount_id = %self.ctx.mount_id, "检测到夸克 Set-Cookie 续期，正在持久化");
            if let Some(cb) = &self.ctx.on_cookie_updated {
                cb(updated);
            }
        }
    }

    fn emit_cookie_expiring(&self, reason: String) {
        if let Some(events) = &self.ctx.events {
            let _ = events.send(VfsEvent::CookieExpiring {
                mount_id: self.ctx.mount_id.clone(),
                reason,
            });
        }
    }

    pub(crate) async fn request_raw_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<serde_json::Value>,
    ) -> VfsResult<T> {
        let base = self.config.api_base_url.trim_end_matches('/');
        let url = format!("{base}/{path}");
        let headers = self.base_headers()?;

        let mut req = self.api_http.request(method, &url).headers(headers).query(query);
        if let Some(payload) = body {
            req = req.json(&payload);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| VfsError::Provider(format!("请求夸克接口 {path} 失败: {e}")))?;

        let status = resp.status();
        self.capture_set_cookies(resp.headers());

        if status == StatusCode::UNAUTHORIZED {
            let msg = "夸克账号 Cookie 已失效（HTTP 401），请重新更新 Cookie".to_string();
            self.emit_cookie_expiring(msg.clone());
            return Err(VfsError::AuthExpired(msg));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(VfsError::RateLimited("夸克接口触发频率限制（HTTP 429）".to_string()));
        }

        let raw_text = resp
            .text()
            .await
            .map_err(|e| VfsError::Provider(format!("读取夸克响应体失败: {e}")))?;

        serde_json::from_str(&raw_text).map_err(|e| {
            VfsError::Provider(format!(
                "解析夸克响应 JSON 失败 ({path}, HTTP {status}): {e}; 片段: {}",
                raw_text.chars().take(240).collect::<String>()
            ))
        })
    }

    pub(crate) async fn request_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<serde_json::Value>,
    ) -> VfsResult<QuarkEnvelope<T>> {
        let envelope: QuarkEnvelope<T> = self.request_raw_json(method, path, query, body).await?;

        // 夸克业务未登录常见错误码（如 31001 / 40100）
        if envelope.code != 0 {
            if matches!(envelope.code, 31001 | 40100 | 401)
                || envelope.message.contains("登录")
                || envelope.message.to_ascii_lowercase().contains("login")
            {
                let msg = format!(
                    "夸克会话已失效 (code={}): {}",
                    envelope.code, envelope.message
                );
                self.emit_cookie_expiring(msg.clone());
                return Err(VfsError::AuthExpired(msg));
            }
            if envelope.code == 41002 || envelope.message.contains("不存在") {
                return Err(VfsError::NotFound(envelope.message));
            }
            if envelope.code == 23018 {
                return Err(VfsError::Provider(format!(
                    "夸克接口 {path} 拦截大文件下载 (code=23018): {}（请确认 User-Agent 为夸克 PC 客户端且账号 Cookie 有效）",
                    envelope.message
                )));
            }
            return Err(VfsError::Provider(format!(
                "夸克接口 {path} 返回业务错误 (code={}, status={}): {}",
                envelope.code, envelope.status, envelope.message
            )));
        }

        Ok(envelope)
    }

    /// 账号测活与空间容量查询
    pub async fn health_check(&self) -> VfsResult<ProviderHealth> {
        let query = vec![
            ("pr", "ucpro".to_string()),
            ("fr", "pc".to_string()),
            ("fetch_subscribe", "true".to_string()),
            ("_ch", "home".to_string()),
            ("fetch_identity", "true".to_string()),
        ];
        let env: QuarkEnvelope<QuarkMemberData> = self
            .request_json(Method::GET, "member", &query, None)
            .await?;
        let data = env.data.unwrap_or_default();
        let tier = if data.member_type.is_empty() {
            "普通用户".to_string()
        } else {
            data.member_type
        };
        Ok(ProviderHealth {
            ok: true,
            message: format!("夸克账号正常（{tier}）"),
            total_bytes: (data.total_capacity > 0).then_some(data.total_capacity),
            used_bytes: (data.total_capacity > 0 || data.use_capacity > 0)
                .then_some(data.use_capacity),
        })
    }

    /// 列举指定 `pdir_fid` 下的全部子节点（自动翻页拉取）
    pub async fn list_dir(&self, dir_id: &str) -> VfsResult<Vec<VfsNode>> {
        let mut all_nodes = Vec::new();
        let mut page: u32 = 1;

        while page <= MAX_LIST_PAGES {
            let query = vec![
                ("pr", "ucpro".to_string()),
                ("fr", "pc".to_string()),
                ("uc_param_str", String::new()),
                ("pdir_fid", dir_id.to_string()),
                ("_page", page.to_string()),
                ("_size", DEFAULT_PAGE_SIZE.to_string()),
                ("_fetch_total", "1".to_string()),
                ("_fetch_sub_dirs", "0".to_string()),
                ("_sort", "file_type:asc,updated_at:desc".to_string()),
            ];

            let env: QuarkEnvelope<QuarkFileListData> = self
                .request_json(Method::GET, "file/sort", &query, None)
                .await?;
            let total = env.metadata.as_ref().map(|m| m.total).unwrap_or(0);
            let items = env.data.map(|d| d.list).unwrap_or_default();
            let batch_len = items.len();

            for item in items {
                all_nodes.push(quark_item_to_node(item, dir_id));
            }

            if batch_len < DEFAULT_PAGE_SIZE as usize {
                break;
            }
            if total > 0 && all_nodes.len() as u64 >= total {
                break;
            }
            page += 1;
        }

        Ok(all_nodes)
    }

    /// 查询单节点信息（`VfsEngine` 路径解析一般直接命中缓存，此方法用于直接按 fid stat）
    pub async fn stat(&self, node_id: &str) -> VfsResult<VfsNode> {
        if node_id == self.config.root_fid {
            return Ok(VfsNode {
                id: self.config.root_fid.clone(),
                parent_id: self.config.root_fid.clone(),
                name: "quark".to_string(),
                kind: NodeKind::Directory,
                size: 0,
                modified_at: Some(Utc::now()),
                hash: None,
                extra: HashMap::new(),
            });
        }
        let query = vec![
            ("pr", "ucpro".to_string()),
            ("fr", "pc".to_string()),
            ("uc_param_str", String::new()),
            ("fid", node_id.to_string()),
        ];
        let env: QuarkEnvelope<QuarkFileItem> = self
            .request_json(Method::GET, "file/info", &query, None)
            .await?;
        let item = env
            .data
            .ok_or_else(|| VfsError::NotFound(format!("夸克节点不存在: {node_id}")))?;
        let parent = item.pdir_fid.clone();
        Ok(quark_item_to_node(item, &parent))
    }

    /// 获取原画直链与访问必需请求头（默认 `allow_302 = false` 防止播放器触发 412）
    ///
    /// 使用 `moka::Cache::try_get_with` 按 `fid` 做单飞去重，避免大视频多并发分片同时刷 `/file/download`。
    pub async fn resolve_download(
        &self,
        node_id: &str,
        force_refresh: bool,
    ) -> VfsResult<DownloadTarget> {
        let key = node_id.to_string();
        if force_refresh {
            self.download_cache.invalidate(&key).await;
        } else if let Some(cached) = self.download_cache.get(&key).await {
            if cached.expires_at > Utc::now() + ChronoDuration::seconds(30) {
                return Ok(cached);
            }
            self.download_cache.invalidate(&key).await;
        }

        self.download_cache
            .try_get_with(key, async { self.fetch_download_target(node_id).await })
            .await
            .map_err(|arc_err| match Arc::try_unwrap(arc_err) {
                Ok(err) => err,
                Err(shared) => match &*shared {
                    VfsError::NotFound(m) => VfsError::NotFound(m.clone()),
                    VfsError::AuthExpired(m) => VfsError::AuthExpired(m.clone()),
                    VfsError::RateLimited(m) => VfsError::RateLimited(m.clone()),
                    VfsError::Config(m) => VfsError::Config(m.clone()),
                    other => VfsError::Provider(other.to_string()),
                },
            })
    }

    /// 批量解析最多 30 个/批的夸克文件原画直链并自动预灌 `download_cache`（影视库预热控制面 API 下降 ~96.7%）
    pub async fn resolve_downloads_batch(
        &self,
        node_ids: &[String],
    ) -> VfsResult<HashMap<String, DownloadTarget>> {
        const BATCH_SIZE: usize = 30;
        let now_guard = Utc::now() + ChronoDuration::seconds(30);
        let mut out = HashMap::with_capacity(node_ids.len());
        let mut missing = Vec::new();
        let mut seen = std::collections::HashSet::with_capacity(node_ids.len());

        for id in node_ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            if let Some(cached) = self.download_cache.get(id).await {
                if cached.expires_at > now_guard {
                    out.insert(id.clone(), cached);
                    continue;
                }
                self.download_cache.invalidate(id).await;
            }
            missing.push(id.clone());
        }

        if missing.is_empty() {
            return Ok(out);
        }

        let query = vec![
            ("pr", "ucpro".to_string()),
            ("fr", "pc".to_string()),
            ("uc_param_str", String::new()),
        ];

        for chunk in missing.chunks(BATCH_SIZE) {
            let env: QuarkEnvelope<Vec<QuarkDownloadItem>> = match self
                .request_json(
                    Method::POST,
                    "file/download",
                    &query,
                    Some(json!({ "fids": chunk })),
                )
                .await
            {
                Ok(env) => env,
                Err(VfsError::AuthExpired(msg)) => return Err(VfsError::AuthExpired(msg)),
                Err(VfsError::RateLimited(msg)) => return Err(VfsError::RateLimited(msg)),
                Err(err) => {
                    warn!(
                        batch_len = chunk.len(),
                        "夸克批量解链失败，跳过本批并保留其余任务: {err}"
                    );
                    continue;
                }
            };

            let cookie_header = self.cookie_jar.to_cookie_header();
            let expires_at = Utc::now() + ChronoDuration::minutes(12);
            for item in env.data.unwrap_or_default() {
                if item.download_url.trim().is_empty() {
                    continue;
                }
                let mut headers = HashMap::new();
                headers.insert("Cookie".to_string(), cookie_header.clone());
                headers.insert("User-Agent".to_string(), self.config.user_agent.clone());
                headers.insert("Referer".to_string(), self.config.referer.clone());
                let target = DownloadTarget {
                    url: item.download_url,
                    headers,
                    allow_302: self.config.prefer_transcode_302,
                    expires_at,
                };
                self.download_cache
                    .insert(item.fid.clone(), target.clone())
                    .await;
                out.insert(item.fid, target);
            }
        }

        Ok(out)
    }

    async fn fetch_download_target(&self, node_id: &str) -> VfsResult<DownloadTarget> {
        let query = vec![
            ("pr", "ucpro".to_string()),
            ("fr", "pc".to_string()),
            ("uc_param_str", String::new()),
        ];
        let env: QuarkEnvelope<Vec<QuarkDownloadItem>> = self
            .request_json(
                Method::POST,
                "file/download",
                &query,
                Some(json!({ "fids": [node_id] })),
            )
            .await?;

        let items = env.data.unwrap_or_default();
        let item = items
            .into_iter()
            .find(|i| i.fid == node_id)
            .ok_or_else(|| VfsError::NotFound(format!("未获取到夸克文件直链: {node_id}")))?;

        if item.download_url.trim().is_empty() {
            return Err(VfsError::Provider(format!(
                "夸克返回空直链 (fid={node_id}, name={})",
                item.file_name
            )));
        }

        let mut headers = HashMap::new();
        headers.insert("Cookie".to_string(), self.cookie_jar.to_cookie_header());
        headers.insert("User-Agent".to_string(), self.config.user_agent.clone());
        headers.insert("Referer".to_string(), self.config.referer.clone());

        Ok(DownloadTarget {
            url: item.download_url,
            headers,
            // 夸克原画直链强校验请求头，默认强制走本机分块代理
            allow_302: self.config.prefer_transcode_302,
            expires_at: Utc::now() + ChronoDuration::minutes(12),
        })
    }

    /// 携带完整 Cookie/UA/Referer 向夸克 CDN 发起半开区间 `[start, end)` 流式分片读取
    ///
    /// 若命中缓存的直链已过期、返回 403/410/412/429/5xx 或网络瞬断，自动刷新直链并重试；
    /// 若上游忽略 `Range` 返回 `HTTP 200 OK`，对 `start > 0` 拒绝防数据错位，对 `start == 0` 严格截断至请求长度。
    pub async fn read_range(&self, node_id: &str, start: u64, end: u64) -> VfsResult<ByteStream> {
        if start >= end {
            return Ok(Box::pin(futures_util::stream::empty()));
        }

        let expected_len = end.saturating_sub(start);
        let range_val = format!("bytes={start}-{}", end - 1);

        for attempt in 0..3 {
            let force_refresh = attempt > 0;
            let target = self.resolve_download(node_id, force_refresh).await?;
            let mut headers = self.download_headers()?;
            headers.insert(
                RANGE,
                HeaderValue::from_str(&range_val)
                    .map_err(|e| VfsError::InvalidPath(format!("非法 Range 头: {e}")))?,
            );

            let resp = match self.data_http.get(&target.url).headers(headers).send().await {
                Ok(resp) => resp,
                Err(err) if attempt < 2 => {
                    warn!(
                        fid = %node_id,
                        range = %range_val,
                        attempt = attempt + 1,
                        "拉取夸克 CDN 分片网络异常，正在刷新直链重试: {err}"
                    );
                    self.download_cache.invalidate(node_id).await;
                    tokio::time::sleep(Duration::from_millis(250 * (attempt + 1) as u64)).await;
                    continue;
                }
                Err(err) => {
                    return Err(VfsError::Provider(format!(
                        "拉取夸克 CDN 分片失败 (fid={node_id}, range={range_val}): {err}"
                    )));
                }
            };

            self.capture_set_cookies(resp.headers());
            let status = resp.status();

            if status == StatusCode::PARTIAL_CONTENT {
                let raw: ByteStream = Box::pin(
                    resp.bytes_stream()
                        .map_err(|e| VfsError::Provider(format!("夸克流式读取中断: {e}"))),
                );
                return Ok(limit_byte_stream(raw, expected_len));
            }

            if status == StatusCode::OK {
                if start > 0 {
                    if attempt < 2 {
                        warn!(
                            fid = %node_id,
                            range = %range_val,
                            "夸克 CDN 忽略 Range 返回 HTTP 200（start > 0），正在刷新直链重试"
                        );
                        self.download_cache.invalidate(node_id).await;
                        continue;
                    }
                    return Err(VfsError::Provider(format!(
                        "夸克 CDN 忽略 Range 请求并返回 HTTP 200 (fid={node_id}, range={range_val})"
                    )));
                }
                let raw: ByteStream = Box::pin(
                    resp.bytes_stream()
                        .map_err(|e| VfsError::Provider(format!("夸克流式读取中断: {e}"))),
                );
                return Ok(limit_byte_stream(raw, expected_len));
            }

            if status == StatusCode::NOT_FOUND {
                self.download_cache.invalidate(node_id).await;
                if attempt == 0 {
                    warn!(
                        fid = %node_id,
                        range = %range_val,
                        "夸克 CDN 返回 HTTP 404，正在强制刷新直链复核文件是否已被远端删除"
                    );
                    continue;
                }
                return Err(VfsError::NotFound(format!(
                    "夸克文件不存在或已被删除 (HTTP 404, fid={node_id})"
                )));
            }

            let retryable_status = matches!(
                status,
                StatusCode::FORBIDDEN
                    | StatusCode::GONE
                    | StatusCode::PRECONDITION_FAILED
                    | StatusCode::TOO_MANY_REQUESTS
            ) || status.is_server_error();

            if retryable_status && attempt < 2 {
                warn!(
                    fid = %node_id,
                    status = %status,
                    range = %range_val,
                    attempt = attempt + 1,
                    "夸克直链返回可恢复错误，正在失效缓存并刷新直链重试"
                );
                self.download_cache.invalidate(node_id).await;
                if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                    tokio::time::sleep(Duration::from_millis(300 * (attempt + 1) as u64)).await;
                }
                continue;
            }

            return Err(VfsError::Provider(format!(
                "夸克 CDN 拒绝分片请求 (HTTP {status}, fid={node_id}, range={range_val})"
            )));
        }

        Err(VfsError::Provider(format!(
            "夸克 CDN 分片读取重试后仍失败 (fid={node_id}, range={range_val})"
        )))
    }

    pub async fn create_dir(&self, parent_id: &str, name: &str) -> VfsResult<VfsNode> {
        let query = vec![("pr", "ucpro".to_string()), ("fr", "pc".to_string())];
        let env: QuarkEnvelope<QuarkCreateDirData> = self
            .request_json(
                Method::POST,
                "file",
                &query,
                Some(json!({
                    "pdir_fid": parent_id,
                    "file_name": name,
                    "dir_path": "",
                    "dir_init_lock": false
                })),
            )
            .await?;

        let data = env
            .data
            .ok_or_else(|| VfsError::Provider("夸克创建目录响应缺少 fid".to_string()))?;
        Ok(VfsNode {
            id: data.fid,
            parent_id: parent_id.to_string(),
            name: name.to_string(),
            kind: NodeKind::Directory,
            size: 0,
            modified_at: Some(Utc::now()),
            hash: None,
            extra: HashMap::new(),
        })
    }

    pub async fn rename(&self, node_id: &str, new_name: &str) -> VfsResult<()> {
        let query = vec![("pr", "ucpro".to_string()), ("fr", "pc".to_string())];
        let _env: QuarkEnvelope<serde_json::Value> = self
            .request_json(
                Method::POST,
                "file/rename",
                &query,
                Some(json!({
                    "fid": node_id,
                    "file_name": new_name
                })),
            )
            .await?;
        self.download_cache.invalidate(node_id).await;
        Ok(())
    }

    pub async fn delete(&self, node_id: &str) -> VfsResult<()> {
        let query = vec![("pr", "ucpro".to_string()), ("fr", "pc".to_string())];
        let _env: QuarkEnvelope<serde_json::Value> = self
            .request_json(
                Method::POST,
                "file/delete",
                &query,
                Some(json!({
                    "action_type": 2,
                    "filelist": [node_id],
                    "exclude_fids": []
                })),
            )
            .await?;
        self.download_cache.invalidate(node_id).await;
        Ok(())
    }
}

fn quark_item_to_node(item: QuarkFileItem, fallback_parent: &str) -> VfsNode {
    let is_dir = item.dir || !item.file;
    let raw_ts = if item.l_updated_at > 0 {
        item.l_updated_at
    } else {
        item.updated_at
    };
    let hash = item.md5.or(item.sha1);
    let parent_id = if item.pdir_fid.is_empty() {
        fallback_parent.to_string()
    } else {
        item.pdir_fid
    };

    VfsNode {
        id: item.fid,
        parent_id,
        name: item.file_name,
        kind: if is_dir {
            NodeKind::Directory
        } else {
            NodeKind::File
        },
        size: if is_dir { 0 } else { item.size },
        modified_at: parse_quark_timestamp(raw_ts),
        hash,
        extra: HashMap::new(),
    }
}

/// 严格限制上游字节流输出上限，避免 CDN 忽略 `Range` 返回 `200 OK` 时把整部大文件读爆内存
fn limit_byte_stream(stream: ByteStream, max_bytes: u64) -> ByteStream {
    let limited = futures_util::stream::unfold(
        (stream, max_bytes),
        |(mut inner, remaining)| async move {
            if remaining == 0 {
                return None;
            }
            match inner.next().await {
                None => None,
                Some(Err(err)) => Some((Err(err), (inner, 0))),
                Some(Ok(chunk)) => {
                    let len = chunk.len() as u64;
                    if len <= remaining {
                        Some((Ok(chunk), (inner, remaining - len)))
                    } else {
                        let cut = chunk.slice(..remaining as usize);
                        Some((Ok(cut), (inner, 0)))
                    }
                }
            }
        },
    );
    Box::pin(limited)
}
