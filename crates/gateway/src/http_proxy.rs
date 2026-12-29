use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::TryStreamExt;
use vfs_core::VfsError;

use crate::state::{ApiError, GatewayState};

/// 构建流式下载代理、302 重定向与 `.strm` 生成路由
pub fn stream_router() -> Router<GatewayState> {
    Router::new()
        .route("/stream/{mount_id}/{*path}", get(handle_stream).head(handle_stream))
        .route("/strm/{mount_id}/{*path}", get(handle_strm))
}

async fn handle_stream(
    method: Method,
    headers: HeaderMap,
    State(state): State<GatewayState>,
    Path((mount_id, raw_path)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let virtual_path = format!("/{}", raw_path.trim_start_matches('/'));

    // 仅在策略允许且驱动可能走 302 重定向时才前置解链；代理模式直接走 stat + ChunkCache（缓存命中 0 次上游 API）
    if state.engine.should_try_302_redirect(&mount_id).await? {
        let (_, target) = state
            .engine
            .resolve_download(&mount_id, &virtual_path)
            .await?;
        if target.allow_302
            && (target.url.starts_with("http://") || target.url.starts_with("https://"))
        {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            if let Ok(loc) = HeaderValue::from_str(&target.url) {
                resp.headers_mut().insert(header::LOCATION, loc);
            }
            return Ok(resp);
        }
    }

    let handle = state
        .engine
        .prepare_read_handle(&mount_id, &virtual_path)
        .await?;
    let node = &handle.node;

    let total_size = node.size;
    let mime = mime_guess::from_path(&node.name)
        .first_or_octet_stream()
        .to_string();

    let (status, start, end_exclusive) = match headers.get(header::RANGE) {
        Some(range_header) => {
            let range_str = range_header
                .to_str()
                .map_err(|_| ApiError(VfsError::InvalidPath("非法的 Range 请求头".to_string())))?;
            match parse_http_range(range_str, total_size) {
                Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
                None => {
                    let mut resp = Response::new(Body::empty());
                    *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                    if let Ok(val) = HeaderValue::from_str(&format!("bytes */{total_size}")) {
                        resp.headers_mut().insert(header::CONTENT_RANGE, val);
                    }
                    return Ok(resp);
                }
            }
        }
        None => (StatusCode::OK, 0, total_size),
    };

    let content_len = end_exclusive.saturating_sub(start);
    let body = if method == Method::HEAD || content_len == 0 {
        Body::empty()
    } else {
        let stream = state
            .engine
            .read_range_stream_resolved(&handle, start, end_exclusive)
            .await?;
        let mapped = stream.map_err(std::io::Error::other);
        Body::from_stream(mapped)
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    let h = response.headers_mut();
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(ct) = HeaderValue::from_str(&mime) {
        h.insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(cl) = HeaderValue::from_str(&content_len.to_string()) {
        h.insert(header::CONTENT_LENGTH, cl);
    }
    if status == StatusCode::PARTIAL_CONTENT && content_len > 0 {
        let end_inclusive = end_exclusive - 1;
        if let Ok(cr) =
            HeaderValue::from_str(&format!("bytes {start}-{end_inclusive}/{total_size}"))
        {
            h.insert(header::CONTENT_RANGE, cr);
        }
    }
    let mtime_unix = node.modified_at.map(|dt| dt.timestamp()).unwrap_or(0);
    let etag_val = format!("\"{}-{}-{}\"", node.id.replace('"', ""), total_size, mtime_unix);
    if let Ok(etag) = HeaderValue::from_str(&etag_val) {
        h.insert(header::ETAG, etag);
    }

    Ok(response)
}

/// 生成供 Emby / Jellyfin / Infuse 消费的 `.strm` 播放描述内容
async fn handle_strm(
    State(state): State<GatewayState>,
    Path((mount_id, raw_path)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let status = state.engine.status().await?;
    let clean = raw_path.trim_start_matches('/');
    let stream_url = format!("{}/stream/{mount_id}/{clean}", status.http_endpoint.trim_end_matches('/'));
    Ok((
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        stream_url,
    ))
}

/// 解析单个 HTTP `Range: bytes=...` 请求头，返回半开区间 `[start, end_exclusive)`
pub fn parse_http_range(header_val: &str, total_size: u64) -> Option<(u64, u64)> {
    if total_size == 0 {
        return None;
    }
    let spec = header_val.trim().strip_prefix("bytes=")?;
    // 仅处理单段 Range；若含逗号则取首段
    let first = spec.split(',').next()?.trim();
    let (start_str, end_str) = first.split_once('-')?;

    if start_str.is_empty() {
        // 后缀范围: bytes=-500
        let suffix: u64 = end_str.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_size.saturating_sub(suffix);
        return Some((start, total_size));
    }

    let start: u64 = start_str.trim().parse().ok()?;
    if start >= total_size {
        return None;
    }

    let end_inclusive = if end_str.trim().is_empty() {
        total_size - 1
    } else {
        end_str.trim().parse::<u64>().ok()?.min(total_size - 1)
    };

    if end_inclusive < start {
        return None;
    }

    Some((start, end_inclusive + 1))
}

#[cfg(test)]
mod tests {
    use super::parse_http_range;

    #[test]
    fn parses_standard_and_suffix_ranges() {
        assert_eq!(parse_http_range("bytes=0-15", 100), Some((0, 16)));
        assert_eq!(parse_http_range("bytes=10-", 100), Some((10, 100)));
        assert_eq!(parse_http_range("bytes=-20", 100), Some((80, 100)));
        assert_eq!(parse_http_range("bytes=0-999", 100), Some((0, 100)));
        assert_eq!(parse_http_range("bytes=100-120", 100), None);
    }
}
