use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use qrcode::render::svg;
use qrcode::QrCode;
use reqwest::header::{HeaderMap, HeaderValue, COOKIE, ORIGIN, REFERER, SET_COOKIE, USER_AGENT};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::debug;
use uuid::Uuid;
use vfs_core::{VfsError, VfsResult};

use crate::cookie::CookieJarState;
use crate::models::{QUARK_DEFAULT_REFERER, QUARK_DEFAULT_UA};

const QUARK_QR_CLIENT_ID: &str = "532";
const QUARK_QR_SESSION_TTL: Duration = Duration::from_secs(180);
const QUARK_WEB_LOGIN_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// 夸克扫码认证服务端点配置（默认指向官方正式域名，测试可覆写为本地 Mock）
#[derive(Debug, Clone)]
pub struct QuarkQrEndpoints {
    pub cas_base: String,
    pub pan_base: String,
    pub drive_base: String,
}

impl Default for QuarkQrEndpoints {
    fn default() -> Self {
        Self {
            cas_base: "https://uop.quark.cn".to_string(),
            pan_base: "https://pan.quark.cn".to_string(),
            drive_base: "https://drive-pc.quark.cn".to_string(),
        }
    }
}

/// 创建扫码登录会话的返回结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarkQrSessionReply {
    pub session_id: String,
    pub qr_url: String,
    pub qr_svg: String,
    pub expires_in_secs: u64,
}

/// 夸克扫码状态枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuarkQrStatus {
    Waiting,
    Confirmed,
    Expired,
    Failed,
}

/// 轮询扫码状态返回结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarkQrPollReply {
    pub session_id: String,
    pub status: QuarkQrStatus,
    pub message: String,
    /// 扫码确认并换票成功后返回完整 Cookie（含 __pus / __puus）
    pub cookie: Option<String>,
    /// 从夸克账号信息接口提取的用户昵称（可选）
    pub nickname: Option<String>,
    /// 是否已完整获取到 `__puus` 会话凭证
    pub has_puus: bool,
}

#[derive(Debug, Clone)]
struct QrSessionEntry {
    token: String,
    request_id: String,
    created_at: Instant,
}

#[derive(Debug, Deserialize)]
struct CasEnvelope<T> {
    status: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Option<T>,
}

#[derive(Debug, Default, Deserialize)]
struct CasTokenData {
    #[serde(default)]
    members: Option<CasTokenMembers>,
}

#[derive(Debug, Deserialize)]
struct CasTokenMembers {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    service_ticket: Option<String>,
}

/// 夸克官方统一通行证扫码登录管理器（内存短时会话，自动过期清理）
pub struct QuarkQrLoginManager {
    http: Client,
    endpoints: QuarkQrEndpoints,
    sessions: Mutex<HashMap<String, QrSessionEntry>>,
}

impl Default for QuarkQrLoginManager {
    fn default() -> Self {
        Self::new()
    }
}

impl QuarkQrLoginManager {
    pub fn new() -> Self {
        Self::with_endpoints(QuarkQrEndpoints::default())
    }

    pub fn with_endpoints(endpoints: QuarkQrEndpoints) -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("构建夸克扫码 HTTP 客户端失败");
        Self {
            http,
            endpoints,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn prune_expired_sessions(&self) {
        if let Ok(mut map) = self.sessions.lock() {
            map.retain(|_, entry| entry.created_at.elapsed() < QUARK_QR_SESSION_TTL + Duration::from_secs(60));
        }
    }

    /// 第一步：向夸克 CAS 请求一次性扫码 Token，生成官方唤起链接与高对比度矢量 SVG 二维码
    pub async fn start_session(&self) -> VfsResult<QuarkQrSessionReply> {
        self.prune_expired_sessions();

        let request_id = Uuid::new_v4().to_string();
        let url = format!(
            "{}/cas/ajax/getTokenForQrcodeLogin",
            self.endpoints.cas_base.trim_end_matches('/')
        );

        let resp = self
            .http
            .get(&url)
            .query(&[
                ("client_id", QUARK_QR_CLIENT_ID),
                ("v", "1.2"),
                ("request_id", request_id.as_str()),
            ])
            .header(USER_AGENT, QUARK_WEB_LOGIN_UA)
            .header(REFERER, QUARK_DEFAULT_REFERER)
            .send()
            .await
            .map_err(|e| VfsError::Provider(format!("请求夸克二维码接口失败: {e}")))?;

        let env: CasEnvelope<CasTokenData> = resp
            .json()
            .await
            .map_err(|e| VfsError::Provider(format!("解析夸克二维码响应失败: {e}")))?;

        if env.status != 2_000_000 {
            return Err(VfsError::Provider(format!(
                "获取夸克扫码 Token 失败 (status={}): {}",
                env.status, env.message
            )));
        }

        let token = env
            .data
            .and_then(|d| d.members)
            .and_then(|m| m.token)
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| VfsError::Provider("夸克返回空的扫码 Token".to_string()))?;

        let qr_url = format!(
            "https://su.quark.cn/4_eMHBJ?token={token}&client_id={QUARK_QR_CLIENT_ID}&ssb=weblogin&uc_param_str=&uc_biz_str=S%3Acustom%7COPT%3ASAREA%400%7COPT%3AIMMERSIVE%401%7COPT%3ABACK_BTN_STYLE%400"
        );
        let qr_svg = render_qr_svg(&qr_url)?;

        let session_id = Uuid::new_v4().to_string();
        if let Ok(mut map) = self.sessions.lock() {
            map.insert(
                session_id.clone(),
                QrSessionEntry {
                    token,
                    request_id,
                    created_at: Instant::now(),
                },
            );
        }

        Ok(QuarkQrSessionReply {
            session_id,
            qr_url,
            qr_svg,
            expires_in_secs: QUARK_QR_SESSION_TTL.as_secs(),
        })
    }

    /// 第二步：轮询扫码状态；一旦手机端确认登录，自动在服务端完成 `service_ticket -> __pus -> __puus` 完整凭证兑换
    pub async fn poll_session(&self, session_id: &str) -> VfsResult<QuarkQrPollReply> {
        self.prune_expired_sessions();

        let entry = {
            let map = self
                .sessions
                .lock()
                .map_err(|_| VfsError::Internal("扫码会话锁已中毒".to_string()))?;
            map.get(session_id).cloned()
        };

        let Some(entry) = entry else {
            return Ok(QuarkQrPollReply {
                session_id: session_id.to_string(),
                status: QuarkQrStatus::Expired,
                message: "二维码会话已过期或不存在，请刷新二维码重新扫码".to_string(),
                cookie: None,
                nickname: None,
                has_puus: false,
            });
        };

        if entry.created_at.elapsed() >= QUARK_QR_SESSION_TTL {
            if let Ok(mut map) = self.sessions.lock() {
                map.remove(session_id);
            }
            return Ok(QuarkQrPollReply {
                session_id: session_id.to_string(),
                status: QuarkQrStatus::Expired,
                message: "二维码已过期，请点击刷新重新获取".to_string(),
                cookie: None,
                nickname: None,
                has_puus: false,
            });
        }

        let url = format!(
            "{}/cas/ajax/getServiceTicketByQrcodeToken",
            self.endpoints.cas_base.trim_end_matches('/')
        );
        let resp = self
            .http
            .get(&url)
            .query(&[
                ("client_id", QUARK_QR_CLIENT_ID),
                ("v", "1.2"),
                ("token", entry.token.as_str()),
                ("request_id", entry.request_id.as_str()),
            ])
            .header(USER_AGENT, QUARK_WEB_LOGIN_UA)
            .header(REFERER, QUARK_DEFAULT_REFERER)
            .send()
            .await
            .map_err(|e| VfsError::Provider(format!("轮询夸克扫码状态失败: {e}")))?;

        let jar = CookieJarState::default();
        merge_response_cookies(&jar, resp.headers());

        let env: CasEnvelope<CasTokenData> = resp
            .json()
            .await
            .map_err(|e| VfsError::Provider(format!("解析夸克扫码状态响应失败: {e}")))?;

        match env.status {
            50_004_001 => Ok(QuarkQrPollReply {
                session_id: session_id.to_string(),
                status: QuarkQrStatus::Waiting,
                message: "等待手机夸克 App 扫描并确认登录…".to_string(),
                cookie: None,
                nickname: None,
                has_puus: false,
            }),
            50_004_002 => {
                if let Ok(mut map) = self.sessions.lock() {
                    map.remove(session_id);
                }
                Ok(QuarkQrPollReply {
                    session_id: session_id.to_string(),
                    status: QuarkQrStatus::Expired,
                    message: "二维码已失效，请点击刷新获取新二维码".to_string(),
                    cookie: None,
                    nickname: None,
                    has_puus: false,
                })
            }
            2_000_000 => {
                let ticket = env
                    .data
                    .and_then(|d| d.members)
                    .and_then(|m| m.service_ticket)
                    .filter(|t| !t.trim().is_empty())
                    .ok_or_else(|| {
                        VfsError::Provider("夸克确认成功但未返回 service_ticket".to_string())
                    })?;

                // 消费完立即移除会话，避免重复换票
                if let Ok(mut map) = self.sessions.lock() {
                    map.remove(session_id);
                }

                let (cookie, nickname, has_puus) =
                    self.exchange_service_ticket(&ticket, &jar).await?;
                Ok(QuarkQrPollReply {
                    session_id: session_id.to_string(),
                    status: QuarkQrStatus::Confirmed,
                    message: if let Some(ref nick) = nickname {
                        format!("扫码成功，已获取账号「{nick}」的完整登录凭证")
                    } else {
                        "扫码成功，已自动换取完整夸克登录凭证".to_string()
                    },
                    cookie: Some(cookie),
                    nickname,
                    has_puus,
                })
            }
            other => {
                if let Ok(mut map) = self.sessions.lock() {
                    map.remove(session_id);
                }
                Ok(QuarkQrPollReply {
                    session_id: session_id.to_string(),
                    status: QuarkQrStatus::Failed,
                    message: format!("扫码登录异常 (status={other}): {}", env.message),
                    cookie: None,
                    nickname: None,
                    has_puus: false,
                })
            }
        }
    }

    /// 第三步：携带 `service_ticket` 依次访问 `pan.quark.cn/account/info` 与 `drive-pc.quark.cn` 接口，
    /// 捕获并合并 `__pus`、`__puus` 等核心 HttpOnly Cookie 与账号昵称。
    async fn exchange_service_ticket(
        &self,
        service_ticket: &str,
        jar: &CookieJarState,
    ) -> VfsResult<(String, Option<String>, bool)> {
        // 1. 通过 account/info 换取基础登录态 Cookie（含 __pus）及账号昵称
        let info_url = format!(
            "{}/account/info",
            self.endpoints.pan_base.trim_end_matches('/')
        );
        let mut info_req = self
            .http
            .get(&info_url)
            .query(&[("st", service_ticket), ("lw", "scan")])
            .header(USER_AGENT, QUARK_WEB_LOGIN_UA)
            .header(REFERER, QUARK_DEFAULT_REFERER)
            .header(ORIGIN, "https://pan.quark.cn");
        let existing_cookie = jar.to_cookie_header();
        if !existing_cookie.is_empty() {
            info_req = info_req.header(COOKIE, existing_cookie);
        }

        let info_resp = info_req
            .send()
            .await
            .map_err(|e| VfsError::Provider(format!("换取夸克登录 Cookie 失败: {e}")))?;
        merge_response_cookies(jar, info_resp.headers());

        let nickname = info_resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| extract_nickname(&v));

        // 2. 调用 drive-pc 配置接口触发签发 `__puus` 核心网盘会话 Cookie
        self.trigger_drive_cookie_endpoint(
            jar,
            "/1/clouddrive/config",
            &[("pr", "ucpro"), ("fr", "pc"), ("uc_param_str", "")],
        )
        .await;

        // 3. 若仍未下发 `__puus`，继续通过 member 与根目录列表接口触发签发
        if !jar.contains("__puus") {
            self.trigger_drive_cookie_endpoint(
                jar,
                "/1/clouddrive/member",
                &[
                    ("pr", "ucpro"),
                    ("fr", "pc"),
                    ("uc_param_str", ""),
                    ("fetch_subscribe", "true"),
                    ("__ch", "0"),
                    ("fetch_identity", "true"),
                ],
            )
            .await;
        }
        if !jar.contains("__puus") {
            self.trigger_drive_cookie_endpoint(
                jar,
                "/1/clouddrive/file/sort",
                &[
                    ("pr", "ucpro"),
                    ("fr", "pc"),
                    ("uc_param_str", ""),
                    ("pdir_fid", "0"),
                    ("_page", "1"),
                    ("_size", "1"),
                    ("_fetch_total", "1"),
                    ("_fetch_sub_dirs", "0"),
                ],
            )
            .await;
        }

        let cookie = jar.to_cookie_header();
        if cookie.trim().is_empty() {
            return Err(VfsError::Provider(
                "扫码换票成功但未捕获到任何 Cookie，请改用手动粘贴 Cookie 登录".to_string(),
            ));
        }

        let has_puus = jar.contains("__puus");
        debug!(has_puus, has_pus = jar.contains("__pus"), "夸克扫码换取 Cookie 完成");
        Ok((cookie, nickname, has_puus))
    }

    async fn trigger_drive_cookie_endpoint(
        &self,
        jar: &CookieJarState,
        path: &str,
        query: &[(&str, &str)],
    ) {
        let url = format!("{}{path}", self.endpoints.drive_base.trim_end_matches('/'));
        let cookie_header = jar.to_cookie_header();
        if cookie_header.is_empty() {
            return;
        }
        let Ok(cookie_val) = HeaderValue::from_str(&cookie_header) else {
            return;
        };
        if let Ok(resp) = self
            .http
            .get(&url)
            .query(query)
            .header(USER_AGENT, QUARK_DEFAULT_UA)
            .header(REFERER, QUARK_DEFAULT_REFERER)
            .header(ORIGIN, "https://pan.quark.cn")
            .header(COOKIE, cookie_val)
            .send()
            .await
        {
            merge_response_cookies(jar, resp.headers());
        }
    }
}

fn merge_response_cookies(jar: &CookieJarState, headers: &HeaderMap) {
    let set_cookies: Vec<&str> = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    if !set_cookies.is_empty() {
        jar.merge_set_cookie_headers(set_cookies);
    }
}

fn extract_nickname(val: &serde_json::Value) -> Option<String> {
    let candidates = [
        val.pointer("/data/nickname"),
        val.pointer("/data/accountInfo/nickname"),
        val.pointer("/data/user_name"),
        val.pointer("/data/name"),
    ];
    for c in candidates {
        if let Some(s) = c.and_then(|v| v.as_str()).map(str::trim) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn render_qr_svg(content: &str) -> VfsResult<String> {
    let code = QrCode::new(content.as_bytes())
        .map_err(|e| VfsError::Internal(format!("生成夸克登录二维码失败: {e}")))?;
    Ok(code
        .render::<svg::Color>()
        .min_dimensions(220, 220)
        .quiet_zone(true)
        .dark_color(svg::Color("#0f172a"))
        .light_color(svg::Color("#ffffff"))
        .build())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use axum::extract::Query;
    use axum::http::header::SET_COOKIE;
    use axum::http::{HeaderMap, HeaderValue};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn quark_qr_login_full_lifecycle_waiting_confirmed_and_expired() {
        let poll_counter = Arc::new(AtomicUsize::new(0));
        let poll_counter_for_route = Arc::clone(&poll_counter);

        let app = Router::new()
            .route(
                "/cas/ajax/getTokenForQrcodeLogin",
                get(|| async {
                    Json(json!({
                        "status": 2000000,
                        "message": "ok",
                        "data": { "members": { "token": "sta_mock_qr_token_001" } }
                    }))
                }),
            )
            .route(
                "/cas/ajax/getServiceTicketByQrcodeToken",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let counter = Arc::clone(&poll_counter_for_route);
                    async move {
                        let call = counter.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(
                            params.get("token").map(String::as_str),
                            Some("sta_mock_qr_token_001")
                        );
                        match call {
                            0 => Json(json!({
                                "status": 50004001,
                                "message": "Query result is empty"
                            })),
                            1 => Json(json!({
                                "status": 2000000,
                                "message": "ok",
                                "data": { "members": { "service_ticket": "st_mock_ticket_999" } }
                            })),
                            _ => Json(json!({
                                "status": 50004002,
                                "message": "Qrcode expired"
                            })),
                        }
                    }
                }),
            )
            .route(
                "/account/info",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    assert_eq!(
                        params.get("st").map(String::as_str),
                        Some("st_mock_ticket_999")
                    );
                    let mut headers = HeaderMap::new();
                    headers.append(
                        SET_COOKIE,
                        HeaderValue::from_static("__pus=mock_pus_val; Path=/; HttpOnly"),
                    );
                    headers.append(
                        SET_COOKIE,
                        HeaderValue::from_static("__kp=mock_kp_val; Path=/"),
                    );
                    (
                        headers,
                        Json(json!({
                            "success": true,
                            "data": { "nickname": "极速测试用户" }
                        })),
                    )
                        .into_response()
                }),
            )
            .route(
                "/1/clouddrive/config",
                get(|req_headers: HeaderMap| async move {
                    let cookie = req_headers
                        .get(COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert!(
                        cookie.contains("__pus=mock_pus_val"),
                        "config 请求应携带 __pus Cookie: {cookie}"
                    );
                    let mut headers = HeaderMap::new();
                    headers.append(
                        SET_COOKIE,
                        HeaderValue::from_static("__puus=mock_puus_val; Path=/; HttpOnly"),
                    );
                    (headers, Json(json!({ "status": 200, "code": 0 }))).into_response()
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let mgr = QuarkQrLoginManager::with_endpoints(QuarkQrEndpoints {
            cas_base: base.clone(),
            pan_base: base.clone(),
            drive_base: base,
        });

        // 1. 生成二维码与 SVG
        let session = mgr.start_session().await.expect("start_session");
        assert!(session.qr_url.contains("sta_mock_qr_token_001"));
        assert!(session.qr_svg.contains("<svg"));
        assert_eq!(session.expires_in_secs, 180);

        // 2. 首次轮询：等待扫码
        let p1 = mgr.poll_session(&session.session_id).await.expect("poll 1");
        assert_eq!(p1.status, QuarkQrStatus::Waiting);
        assert!(p1.cookie.is_none());

        // 3. 第二次轮询：扫码确认并自动换取含 __pus + __puus 的完整 Cookie 与昵称
        let p2 = mgr.poll_session(&session.session_id).await.expect("poll 2");
        assert_eq!(p2.status, QuarkQrStatus::Confirmed);
        assert_eq!(p2.nickname.as_deref(), Some("极速测试用户"));
        assert!(p2.has_puus);
        let cookie = p2.cookie.expect("cookie present");
        assert!(cookie.contains("__pus=mock_pus_val"));
        assert!(cookie.contains("__puus=mock_puus_val"));
        assert!(cookie.contains("__kp=mock_kp_val"));

        // 4. 消费后的会话不可复用，返回 Expired
        let p3 = mgr.poll_session(&session.session_id).await.expect("poll 3");
        assert_eq!(p3.status, QuarkQrStatus::Expired);

        // 5. 新会话遇到上游 50004002 返回 Expired
        let session2 = mgr.start_session().await.expect("start_session 2");
        let p4 = mgr.poll_session(&session2.session_id).await.expect("poll 4");
        assert_eq!(p4.status, QuarkQrStatus::Expired);

        server.abort();
    }
}
