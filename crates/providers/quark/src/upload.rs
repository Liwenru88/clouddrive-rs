use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use bytes::Bytes;
use chrono::Utc;
use futures_util::stream;
use md5::{Digest as Md5Digest, Md5};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, ETAG};
use reqwest::{Body, Method};
use serde_json::json;
use sha1::Sha1;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;
use tracing::{debug, info};
use vfs_core::{
    BandwidthThrottle, FileHashes, NodeKind, TransferStage, UploadContext, UploadPayload,
    UploadProgressUpdate, VfsError, VfsNode, VfsResult,
};

use crate::client::QuarkClient;
use crate::models::{
    QuarkEnvelope, QuarkUpdateHashData, QuarkUploadAuthData, QuarkUploadFinishData,
    QuarkUploadPreEnvelope,
};

const OSS_USER_AGENT: &str =
    "aliyun-sdk-js/6.6.1 Chrome 98.0.4758.80 on Windows 10 64-bit";
const DEFAULT_PART_SIZE: u64 = 4 * 1024 * 1024;
/// 流式分片发送与字节级进度上报子块大小（64 KiB）
const STREAM_SUBCHUNK_BYTES: usize = 64 * 1024;
/// 进度节流周期（150ms 或累计增量 >= 256 KiB）
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);
const PROGRESS_MIN_DELTA: u64 = 256 * 1024;

impl QuarkClient {
    /// 兼容旧签名：Stage 1 本地路径秒传预检
    pub async fn try_rapid_upload(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
    ) -> VfsResult<Option<VfsNode>> {
        let mut payload = UploadPayload::local_file(local_path.to_path_buf());
        let (tx, _rx) = mpsc::channel(4);
        let ctx = UploadContext::new(
            tx,
            BandwidthThrottle::new(0),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        self.try_rapid_upload_payload(parent_id, file_name, &mut payload, &ctx)
            .await
    }

    /// Stage 1 预处理（统一零落盘载荷版）：
    /// - 若载荷已带预计算哈希（顺序写内存直传）直接跳过扫描；
    /// - 否则按 256 KiB 流式算 MD5/SHA1 并实时汇报 `Hashing` 进度，算完缓存进 `payload` 供 Stage 2 复用；
    /// - 尝试夸克秒传预检，命中即返回 `Some(VfsNode)`。
    pub async fn try_rapid_upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        payload: &mut UploadPayload,
        ctx: &UploadContext,
    ) -> VfsResult<Option<VfsNode>> {
        let hashes = ensure_payload_hashes(payload, ctx).await?;
        ctx.wait_if_paused().await?;
        ctx.report_reliable(UploadProgressUpdate {
            stage: TransferStage::RapidCheck,
            done_bytes: hashes.size,
            total_bytes: hashes.size,
            part_index: None,
            part_total: None,
        })
        .await;

        let mime_type = mime_guess::from_path(file_name)
            .first_or_octet_stream()
            .to_string();
        let now_ms = Utc::now().timestamp_millis();

        let pre_env = self
            .request_upload_pre(parent_id, file_name, &mime_type, hashes.size, now_ms)
            .await?;
        let Some(pre) = pre_env.data else {
            return Ok(None);
        };
        if pre.finish {
            info!(file = %file_name, size = hashes.size, "夸克 Stage 1 预检直接命中秒传");
            return Ok(Some(build_uploaded_node(
                pre.fid,
                parent_id,
                file_name,
                hashes.size,
                hashes.md5_hex,
            )));
        }

        let query = vec![
            ("pr", "ucpro".to_string()),
            ("fr", "pc".to_string()),
            ("uc_param_str", String::new()),
        ];
        let hash_env: QuarkEnvelope<QuarkUpdateHashData> = self
            .request_json(
                Method::POST,
                "file/update/hash",
                &query,
                Some(json!({
                    "md5": hashes.md5_hex,
                    "sha1": hashes.sha1_hex,
                    "task_id": pre.task_id,
                })),
            )
            .await?;
        if let Some(hash_data) = hash_env.data {
            if hash_data.finish {
                info!(file = %file_name, size = hashes.size, "夸克 Stage 1 哈希预检命中云端秒传");
                let final_fid = if hash_data.fid.is_empty() {
                    pre.fid
                } else {
                    hash_data.fid
                };
                return Ok(Some(build_uploaded_node(
                    final_fid,
                    parent_id,
                    file_name,
                    hashes.size,
                    hashes.md5_hex,
                )));
            }
        }
        Ok(None)
    }

    /// 兼容旧签名：本地文件上传
    pub async fn upload_file(
        &self,
        parent_id: &str,
        file_name: &str,
        local_path: &Path,
        progress_tx: mpsc::Sender<u64>,
    ) -> VfsResult<VfsNode> {
        let (tx, mut rx) = mpsc::channel::<UploadProgressUpdate>(32);
        let fwd = tokio::spawn(async move {
            while let Some(up) = rx.recv().await {
                if up.stage == TransferStage::Uploading || up.stage == TransferStage::Completed {
                    let _ = progress_tx.send(up.done_bytes).await;
                }
            }
        });
        let ctx = UploadContext::new(
            tx,
            BandwidthThrottle::new(0),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let res = self
            .upload_payload(
                parent_id,
                file_name,
                UploadPayload::local_file(local_path.to_path_buf()),
                ctx,
            )
            .await;
        let _ = fwd.await;
        res
    }

    /// 统一零落盘载荷三段式异步上传：
    /// 复用预计算哈希 / 流式算哈希 → 秒传校验 → 64 KiB 流式分片直传 OSS（显式 Content-Length + 平滑限速 + 毫秒级取消）→ CompleteMultipartUpload → finish 入库
    pub async fn upload_payload(
        &self,
        parent_id: &str,
        file_name: &str,
        mut payload: UploadPayload,
        ctx: UploadContext,
    ) -> VfsResult<VfsNode> {
        let hashes = ensure_payload_hashes(&mut payload, &ctx).await?;
        let file_size = hashes.size;
        let md5_hex = hashes.md5_hex;
        let sha1_hex = hashes.sha1_hex;
        ctx.wait_if_paused().await?;

        let mime_type = mime_guess::from_path(file_name)
            .first_or_octet_stream()
            .to_string();
        let now_ms = Utc::now().timestamp_millis();

        // 1. 预上传（/file/upload/pre）获取 task_id、OSS bucket/obj_key/upload_id/auth_info 与分片大小
        let pre_env = self
            .request_upload_pre(parent_id, file_name, &mime_type, file_size, now_ms)
            .await?;
        let part_size = pre_env
            .metadata
            .as_ref()
            .map(|m| m.part_size)
            .filter(|&s| s > 0)
            .unwrap_or(DEFAULT_PART_SIZE);
        let pre = pre_env
            .data
            .ok_or_else(|| VfsError::Provider("夸克预上传响应缺少 data 字段".to_string()))?;

        if pre.finish {
            ctx.report_reliable(UploadProgressUpdate {
                stage: TransferStage::Completed,
                done_bytes: file_size,
                total_bytes: file_size,
                part_index: Some(1),
                part_total: Some(1),
            })
            .await;
            return Ok(build_uploaded_node(
                pre.fid,
                parent_id,
                file_name,
                file_size,
                md5_hex,
            ));
        }

        // 2. 秒传哈希校验（/file/update/hash）
        let query = vec![
            ("pr", "ucpro".to_string()),
            ("fr", "pc".to_string()),
            ("uc_param_str", String::new()),
        ];
        let hash_env: QuarkEnvelope<QuarkUpdateHashData> = self
            .request_json(
                Method::POST,
                "file/update/hash",
                &query,
                Some(json!({
                    "md5": md5_hex,
                    "sha1": sha1_hex,
                    "task_id": pre.task_id,
                })),
            )
            .await?;
        if let Some(hash_data) = hash_env.data {
            if hash_data.finish {
                info!(file = %file_name, size = file_size, "夸克上传命中云端秒传");
                ctx.report_reliable(UploadProgressUpdate {
                    stage: TransferStage::Completed,
                    done_bytes: file_size,
                    total_bytes: file_size,
                    part_index: Some(1),
                    part_total: Some(1),
                })
                .await;
                let final_fid = if hash_data.fid.is_empty() {
                    pre.fid
                } else {
                    hash_data.fid
                };
                return Ok(build_uploaded_node(
                    final_fid,
                    parent_id,
                    file_name,
                    file_size,
                    md5_hex,
                ));
            }
        }

        // 3. 分片向阿里云 OSS 流式直传（64 KiB 子块计数 + 显式 Content-Length）
        let mut part_etags: Vec<(u32, String)> = Vec::new();
        let mut uploaded_bytes = 0_u64;
        let total_parts = if file_size == 0 {
            1
        } else {
            file_size.div_ceil(part_size) as u32
        };

        for part_number in 1..=total_parts {
            ctx.wait_if_paused().await?;
            let part_len = if file_size == 0 {
                0
            } else {
                part_size.min(file_size.saturating_sub(uploaded_bytes))
            };

            let oss_date = oss_gmt_date();
            let canonical_resource = format!(
                "/{}/{}?partNumber={part_number}&uploadId={}",
                pre.bucket, pre.obj_key, pre.upload_id
            );
            let auth_meta = format!(
                "PUT\n\n{mime_type}\n{oss_date}\nx-oss-date:{oss_date}\nx-oss-user-agent:{OSS_USER_AGENT}\n{canonical_resource}"
            );
            let auth_key = self
                .request_upload_auth(&pre.task_id, &pre.auth_info, &auth_meta)
                .await?;

            let part_url = format!(
                "{}?partNumber={part_number}&uploadId={}",
                build_oss_object_url(&pre.upload_url, &pre.bucket, &pre.obj_key),
                pre.upload_id
            );

            let mut headers = HeaderMap::new();
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&auth_key)
                    .map_err(|e| VfsError::Provider(format!("非法 OSS Authorization 头: {e}")))?,
            );
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_str(&mime_type)
                    .map_err(|e| VfsError::Provider(format!("非法 Content-Type 头: {e}")))?,
            );
            // 阿里云 OSS 分片 PUT 要求已知 Content-Length，避免 wrap_stream 退化为 chunked 编码被拒收
            headers.insert(CONTENT_LENGTH, HeaderValue::from(part_len));
            headers.insert(
                "x-oss-date",
                HeaderValue::from_str(&oss_date)
                    .map_err(|e| VfsError::Provider(format!("非法 x-oss-date 头: {e}")))?,
            );
            headers.insert("x-oss-user-agent", HeaderValue::from_static(OSS_USER_AGENT));

            debug!(
                file = %file_name,
                part = part_number,
                total_parts,
                bytes = part_len,
                "流式上传夸克 OSS 分片"
            );

            let body = build_part_streaming_body(
                &payload,
                uploaded_bytes,
                part_len,
                file_size,
                part_number,
                total_parts,
                ctx.clone(),
            )
            .await?;

            let resp = self
                .http_client()
                .put(&part_url)
                .headers(headers)
                .body(body)
                .send()
                .await
                .map_err(|e| {
                    if ctx.is_cancelled() {
                        VfsError::Cancelled(format!("上传分片 #{part_number} 时已取消"))
                    } else {
                        VfsError::Provider(format!("上传 OSS 分片 #{part_number} 失败: {e}"))
                    }
                })?;

            let status = resp.status();
            let etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            if !status.is_success() {
                let err_body = resp.text().await.unwrap_or_default();
                return Err(VfsError::Provider(format!(
                    "OSS 分片 #{part_number} 上传失败 (HTTP {status}): {}",
                    err_body.chars().take(240).collect::<String>()
                )));
            }

            part_etags.push((part_number, etag));
            uploaded_bytes = uploaded_bytes.saturating_add(part_len);
            ctx.report_reliable(UploadProgressUpdate {
                stage: TransferStage::Uploading,
                done_bytes: uploaded_bytes,
                total_bytes: file_size,
                part_index: Some(part_number),
                part_total: Some(total_parts),
            })
            .await;
        }

        // 4. 向 OSS 提交 CompleteMultipartUpload（附带 Content-MD5 与 x-oss-callback）
        ctx.wait_if_paused().await?;
        ctx.report_reliable(UploadProgressUpdate {
            stage: TransferStage::Completing,
            done_bytes: file_size,
            total_bytes: file_size,
            part_index: Some(total_parts),
            part_total: Some(total_parts),
        })
        .await;

        let xml_body = build_complete_multipart_xml(&part_etags);
        let content_md5 = BASE64_STD.encode(Md5::digest(xml_body.as_bytes()));
        let callback_json = serde_json::to_string(&pre.callback)?;
        let callback_b64 = BASE64_STD.encode(callback_json.as_bytes());
        let oss_date = oss_gmt_date();
        let complete_resource = format!(
            "/{}/{}?uploadId={}",
            pre.bucket, pre.obj_key, pre.upload_id
        );
        // 阿里云 OSS 要求 x-oss-* 头按字典序排列：x-oss-callback, x-oss-date, x-oss-user-agent
        let complete_auth_meta = format!(
            "POST\n{content_md5}\napplication/xml\n{oss_date}\nx-oss-callback:{callback_b64}\nx-oss-date:{oss_date}\nx-oss-user-agent:{OSS_USER_AGENT}\n{complete_resource}"
        );
        let complete_auth_key = self
            .request_upload_auth(&pre.task_id, &pre.auth_info, &complete_auth_meta)
            .await?;

        let complete_url = format!(
            "{}?uploadId={}",
            build_oss_object_url(&pre.upload_url, &pre.bucket, &pre.obj_key),
            pre.upload_id
        );

        let mut complete_headers = HeaderMap::new();
        complete_headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&complete_auth_key)
                .map_err(|e| VfsError::Provider(format!("非法 OSS Complete Authorization: {e}")))?,
        );
        complete_headers.insert(
            "content-md5",
            HeaderValue::from_str(&content_md5)
                .map_err(|e| VfsError::Provider(format!("非法 Content-MD5: {e}")))?,
        );
        complete_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/xml"));
        complete_headers.insert(
            "x-oss-callback",
            HeaderValue::from_str(&callback_b64)
                .map_err(|e| VfsError::Provider(format!("非法 x-oss-callback: {e}")))?,
        );
        complete_headers.insert(
            "x-oss-date",
            HeaderValue::from_str(&oss_date)
                .map_err(|e| VfsError::Provider(format!("非法 x-oss-date: {e}")))?,
        );
        complete_headers.insert("x-oss-user-agent", HeaderValue::from_static(OSS_USER_AGENT));

        let complete_resp = self
            .http_client()
            .post(&complete_url)
            .headers(complete_headers)
            .body(xml_body)
            .send()
            .await
            .map_err(|e| VfsError::Provider(format!("提交 OSS CompleteMultipartUpload 失败: {e}")))?;

        if !complete_resp.status().is_success() {
            let st = complete_resp.status();
            let err_body = complete_resp.text().await.unwrap_or_default();
            return Err(VfsError::Provider(format!(
                "OSS 合并分片失败 (HTTP {st}): {}",
                err_body.chars().take(240).collect::<String>()
            )));
        }

        // 5. 通知夸克业务层完成上传入库（/file/upload/finish）
        let finish_env: QuarkEnvelope<QuarkUploadFinishData> = self
            .request_json(
                Method::POST,
                "file/upload/finish",
                &query,
                Some(json!({
                    "obj_key": pre.obj_key,
                    "task_id": pre.task_id,
                })),
            )
            .await?;

        let final_fid = finish_env
            .data
            .map(|d| d.fid)
            .filter(|f| !f.is_empty())
            .unwrap_or(pre.fid);

        info!(file = %file_name, fid = %final_fid, size = file_size, "夸克分片上传并入库成功");
        Ok(build_uploaded_node(
            final_fid,
            parent_id,
            file_name,
            file_size,
            md5_hex,
        ))
    }

    async fn request_upload_pre(
        &self,
        parent_id: &str,
        file_name: &str,
        mime_type: &str,
        file_size: u64,
        now_ms: i64,
    ) -> VfsResult<QuarkUploadPreEnvelope> {
        let query = vec![
            ("pr", "ucpro".to_string()),
            ("fr", "pc".to_string()),
            ("uc_param_str", String::new()),
        ];
        let body = json!({
            "ccp_hash_update": true,
            "dir_name": "",
            "file_name": file_name,
            "format_type": mime_type,
            "l_created_at": now_ms,
            "l_updated_at": now_ms,
            "pdir_fid": parent_id,
            "size": file_size,
        });

        let env: QuarkUploadPreEnvelope = self
            .request_raw_json(Method::POST, "file/upload/pre", &query, Some(body))
            .await?;

        if env.code != 0 {
            return Err(VfsError::Provider(format!(
                "夸克预上传失败 (code={}, status={}): {}",
                env.code, env.status, env.message
            )));
        }
        Ok(env)
    }

    async fn request_upload_auth(
        &self,
        task_id: &str,
        auth_info: &str,
        auth_meta: &str,
    ) -> VfsResult<String> {
        let query = vec![
            ("pr", "ucpro".to_string()),
            ("fr", "pc".to_string()),
            ("uc_param_str", String::new()),
        ];
        let env: QuarkEnvelope<QuarkUploadAuthData> = self
            .request_json(
                Method::POST,
                "file/upload/auth",
                &query,
                Some(json!({
                    "auth_info": auth_info,
                    "auth_meta": auth_meta,
                    "task_id": task_id,
                })),
            )
            .await?;

        let key = env
            .data
            .map(|d| d.auth_key)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| VfsError::Provider("夸克未返回有效的 OSS auth_key".to_string()))?;
        Ok(key)
    }
}

/// 构造 64 KiB 粒度的流式 OSS 分片请求体（零拷贝内存切片或流式读取原文件），
/// 内置平滑限速、毫秒级暂停/取消检查与字节级进度上报。
async fn build_part_streaming_body(
    payload: &UploadPayload,
    part_offset: u64,
    part_len: u64,
    total_file_size: u64,
    part_number: u32,
    total_parts: u32,
    ctx: UploadContext,
) -> VfsResult<Body> {
    if part_len == 0 {
        return Ok(Body::from(Bytes::new()));
    }

    enum PartSource {
        Memory {
            slice: Bytes,
            pos: usize,
        },
        File {
            file: tokio::fs::File,
            remaining: u64,
        },
    }

    let source = match payload {
        UploadPayload::Memory { data, .. } => {
            let start = part_offset as usize;
            let end = (part_offset + part_len) as usize;
            if end > data.len() {
                return Err(VfsError::Internal("内存上传分片越界".to_string()));
            }
            PartSource::Memory {
                slice: data.slice(start..end),
                pos: 0,
            }
        }
        UploadPayload::LocalFile { path, .. } => {
            let mut file = tokio::fs::File::open(path).await?;
            file.seek(SeekFrom::Start(part_offset)).await?;
            PartSource::File {
                file,
                remaining: part_len,
            }
        }
    };

    struct StreamState {
        source: PartSource,
        sent_global: u64,
        last_reported_bytes: u64,
        last_report_at: Instant,
        total_file_size: u64,
        part_number: u32,
        total_parts: u32,
        ctx: UploadContext,
    }

    let init = StreamState {
        source,
        sent_global: part_offset,
        last_reported_bytes: part_offset,
        last_report_at: Instant::now() - PROGRESS_INTERVAL,
        total_file_size,
        part_number,
        total_parts,
        ctx,
    };

    let s = stream::unfold(init, |mut st| async move {
        if st.ctx.is_cancelled() {
            return Some((
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "上传已取消",
                )),
                st,
            ));
        }
        if let Err(_) = st.ctx.wait_if_paused().await {
            return Some((
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "上传已取消",
                )),
                st,
            ));
        }

        let next_chunk: Result<Option<Bytes>, std::io::Error> = match &mut st.source {
            PartSource::Memory { slice, pos } => {
                if *pos >= slice.len() {
                    Ok(None)
                } else {
                    let end = (*pos + STREAM_SUBCHUNK_BYTES).min(slice.len());
                    let chunk = slice.slice(*pos..end);
                    *pos = end;
                    Ok(Some(chunk))
                }
            }
            PartSource::File { file, remaining } => {
                if *remaining == 0 {
                    Ok(None)
                } else {
                    let to_read = (*remaining).min(STREAM_SUBCHUNK_BYTES as u64) as usize;
                    let mut buf = vec![0_u8; to_read];
                    match file.read(&mut buf).await {
                        Ok(0) => Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "本地源文件在上传期间被截断",
                        )),
                        Ok(n) => {
                            buf.truncate(n);
                            *remaining = remaining.saturating_sub(n as u64);
                            Ok(Some(Bytes::from(buf)))
                        }
                        Err(err) => Err(err),
                    }
                }
            }
        };

        match next_chunk {
            Ok(None) => None,
            Err(err) => Some((Err(err), st)),
            Ok(Some(chunk)) => {
                let len = chunk.len() as u64;
                st.ctx.throttle.consume(len).await;
                if st.ctx.is_cancelled() {
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "上传已取消",
                        )),
                        st,
                    ));
                }
                st.sent_global = st.sent_global.saturating_add(len);
                let delta = st.sent_global.saturating_sub(st.last_reported_bytes);
                if st.last_report_at.elapsed() >= PROGRESS_INTERVAL || delta >= PROGRESS_MIN_DELTA {
                    st.last_report_at = Instant::now();
                    st.last_reported_bytes = st.sent_global;
                    st.ctx.report(UploadProgressUpdate {
                        stage: TransferStage::Uploading,
                        done_bytes: st.sent_global,
                        total_bytes: st.total_file_size,
                        part_index: Some(st.part_number),
                        part_total: Some(st.total_parts),
                    });
                }
                Some((Ok(chunk), st))
            }
        }
    });

    Ok(Body::wrap_stream(s))
}

/// 确保拿到载荷的完整 MD5/SHA1 摘要，结果写回 `payload` 避免 Stage 1 与 Stage 2 重复扫描；
/// 对大文件按 256 KiB 流式扫描并实时推送 `TransferStage::Hashing` 进度。
async fn ensure_payload_hashes(
    payload: &mut UploadPayload,
    ctx: &UploadContext,
) -> VfsResult<FileHashes> {
    if let Some(existing) = payload.precomputed_hash() {
        return Ok(existing.clone());
    }

    let computed = match payload {
        UploadPayload::Memory { data, .. } => {
            let total = data.len() as u64;
            let mut md5_hasher = Md5::new();
            let mut sha1_hasher = Sha1::new();
            let mut offset = 0_usize;
            let mut last_emit = Instant::now();
            while offset < data.len() {
                ctx.wait_if_paused().await?;
                let end = (offset + 256 * 1024).min(data.len());
                let slice = &data[offset..end];
                md5_hasher.update(slice);
                sha1_hasher.update(slice);
                offset = end;
                if total >= 1024 * 1024 && last_emit.elapsed() >= PROGRESS_INTERVAL {
                    last_emit = Instant::now();
                    ctx.report(UploadProgressUpdate {
                        stage: TransferStage::Hashing,
                        done_bytes: offset as u64,
                        total_bytes: total,
                        part_index: None,
                        part_total: None,
                    });
                }
            }
            FileHashes {
                size: total,
                md5_hex: format!("{:x}", md5_hasher.finalize()),
                sha1_hex: format!("{:x}", sha1_hasher.finalize()),
            }
        }
        UploadPayload::LocalFile { path, .. } => {
            let total_est = tokio::fs::metadata(&*path).await?.len();
            let mut file = tokio::fs::File::open(&*path).await?;
            let mut md5_hasher = Md5::new();
            let mut sha1_hasher = Sha1::new();
            let mut buf = vec![0_u8; 256 * 1024];
            let mut scanned = 0_u64;
            let mut last_emit = Instant::now() - PROGRESS_INTERVAL;

            loop {
                ctx.wait_if_paused().await?;
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                md5_hasher.update(&buf[..n]);
                sha1_hasher.update(&buf[..n]);
                scanned = scanned.saturating_add(n as u64);
                if last_emit.elapsed() >= PROGRESS_INTERVAL {
                    last_emit = Instant::now();
                    ctx.report(UploadProgressUpdate {
                        stage: TransferStage::Hashing,
                        done_bytes: scanned,
                        total_bytes: total_est.max(scanned),
                        part_index: None,
                        part_total: None,
                    });
                }
            }
            FileHashes {
                size: scanned,
                md5_hex: format!("{:x}", md5_hasher.finalize()),
                sha1_hex: format!("{:x}", sha1_hasher.finalize()),
            }
        }
    };

    payload.set_precomputed_hash(computed.clone());
    Ok(computed)
}

fn oss_gmt_date() -> String {
    Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// 组装 OSS 对象请求地址，兼容真实夸克 OSS（`https://{bucket}.{endpoint}/{obj_key}`）与本地 Mock 测试地址
fn build_oss_object_url(upload_url: &str, bucket: &str, obj_key: &str) -> String {
    let trimmed = upload_url.trim().trim_end_matches('/');
    let key = obj_key.trim_start_matches('/');
    if trimmed.starts_with("http://127.0.0.1") || trimmed.starts_with("http://localhost") {
        return format!("{trimmed}/{key}");
    }
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    if !bucket.is_empty() && !without_scheme.starts_with(&format!("{bucket}.")) {
        format!("https://{bucket}.{without_scheme}/{key}")
    } else {
        format!("https://{without_scheme}/{key}")
    }
}

fn build_complete_multipart_xml(parts: &[(u32, String)]) -> String {
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<CompleteMultipartUpload>\n");
    for (num, etag) in parts {
        let clean_etag = etag.trim();
        let quoted = if clean_etag.starts_with('"') {
            clean_etag.to_string()
        } else {
            format!("\"{clean_etag}\"")
        };
        xml.push_str(&format!(
            "  <Part><PartNumber>{num}</PartNumber><ETag>{quoted}</ETag></Part>\n"
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}

fn build_uploaded_node(
    fid: String,
    parent_id: &str,
    file_name: &str,
    size: u64,
    md5_hex: String,
) -> VfsNode {
    VfsNode {
        id: fid,
        parent_id: parent_id.to_string(),
        name: file_name.to_string(),
        kind: NodeKind::File,
        size,
        modified_at: Some(Utc::now()),
        hash: Some(md5_hex),
        extra: HashMap::new(),
    }
}
