use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use vfs_core::ProviderNetworkConfig;

pub const QUARK_DEFAULT_API_BASE: &str = "https://drive-pc.quark.cn/1/clouddrive";
/// 模拟夸克 PC 桌面客户端 Electron UA（网页版 Chrome UA 在下载 >50~100MB 大文件时会触发 23018 拦截）
pub const QUARK_DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/3.20.0 \
    Chrome/112.0.5615.165 Electron/24.1.3.8 Safari/537.36 Channel/pckk_other_ch";
pub const QUARK_DEFAULT_REFERER: &str = "https://pan.quark.cn/";

/// 夸克网盘原生驱动配置（PC/Web Cookie 路线，支持 API / 数据代理分流与强制 IPv4）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarkProviderConfig {
    /// 从 pan.quark.cn 提取的完整 Cookie 串
    pub cookie: String,
    /// 根目录 fid（默认 "0"）
    #[serde(default = "default_root_fid")]
    pub root_fid: String,
    /// 公网带宽受限时可选优先转码直链 302（默认 false，原画走本机分块代理防 412）
    #[serde(default)]
    pub prefer_transcode_302: bool,
    #[serde(default = "default_user_agent")]
    pub user_agent: String,
    #[serde(default = "default_referer")]
    pub referer: String,
    /// 可选自定义 API 基址（默认 https://drive-pc.quark.cn/1/clouddrive，用于 Mock 测试）
    #[serde(default = "default_api_base")]
    pub api_base_url: String,
    /// 网络分流配置（扁平化支持 api_proxy / data_proxy / force_ipv4 / read_timeout_secs）
    #[serde(flatten, default)]
    pub network: ProviderNetworkConfig,
}

fn default_root_fid() -> String {
    "0".to_string()
}

fn default_user_agent() -> String {
    QUARK_DEFAULT_UA.to_string()
}

fn default_referer() -> String {
    QUARK_DEFAULT_REFERER.to_string()
}

fn default_api_base() -> String {
    QUARK_DEFAULT_API_BASE.to_string()
}

/// 宽松反序列化工具：应对非官方接口偶发的字符串/数字/空值类型漂移
pub mod serde_lenient {
    use super::*;

    pub fn deserialize_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum NumOrStr {
            U64(u64),
            I64(i64),
            F64(f64),
            Str(String),
            Null,
        }

        match NumOrStr::deserialize(deserializer)? {
            NumOrStr::U64(v) => Ok(v),
            NumOrStr::I64(v) => Ok(v.max(0) as u64),
            NumOrStr::F64(v) => Ok(v.max(0.0) as u64),
            NumOrStr::Str(s) => Ok(s.trim().parse::<u64>().unwrap_or(0)),
            NumOrStr::Null => Ok(0),
        }
    }

    pub fn deserialize_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Val {
            I64(i64),
            U64(u64),
            Str(String),
            Null,
        }
        match Val::deserialize(deserializer)? {
            Val::I64(v) => Ok(v),
            Val::U64(v) => Ok(v as i64),
            Val::Str(s) => Ok(s.trim().parse::<i64>().unwrap_or(0)),
            Val::Null => Ok(0),
        }
    }

    pub fn deserialize_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Val {
            Bool(bool),
            Int(i64),
            Str(String),
            Null,
        }
        match Val::deserialize(deserializer)? {
            Val::Bool(b) => Ok(b),
            Val::Int(n) => Ok(n != 0),
            Val::Str(s) => Ok(matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1")),
            Val::Null => Ok(false),
        }
    }

    pub fn deserialize_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Val {
            Str(String),
            Num(i64),
            Null,
        }
        match Val::deserialize(deserializer)? {
            Val::Str(s) if !s.is_empty() => Ok(Some(s)),
            Val::Num(n) => Ok(Some(n.to_string())),
            _ => Ok(None),
        }
    }
}

/// 将夸克毫秒或秒级时间戳安全转换为 UTC `DateTime`
pub fn parse_quark_timestamp(raw: u64) -> Option<DateTime<Utc>> {
    if raw == 0 {
        return None;
    }
    if raw > 10_000_000_000 {
        let secs = (raw / 1000) as i64;
        let nanos = ((raw % 1000) * 1_000_000) as u32;
        Utc.timestamp_opt(secs, nanos).single()
    } else {
        Utc.timestamp_opt(raw as i64, 0).single()
    }
}

/// 夸克 API 通用返回外层封包
#[derive(Debug, Deserialize)]
pub struct QuarkEnvelope<T> {
    #[serde(default, deserialize_with = "serde_lenient::deserialize_i64")]
    pub status: i64,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_i64")]
    pub code: i64,
    #[serde(default)]
    pub message: String,
    pub data: Option<T>,
    pub metadata: Option<QuarkListMetadata>,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuarkListMetadata {
    #[serde(rename = "_total", default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub total: u64,
    #[serde(rename = "_count", default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub count: u64,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuarkMemberData {
    #[serde(default)]
    pub member_type: String,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub total_capacity: u64,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub use_capacity: u64,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuarkFileListData {
    #[serde(default)]
    pub list: Vec<QuarkFileItem>,
}

#[derive(Debug, Deserialize)]
pub struct QuarkFileItem {
    pub fid: String,
    #[serde(default)]
    pub pdir_fid: String,
    pub file_name: String,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub size: u64,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_bool")]
    pub dir: bool,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_bool")]
    pub file: bool,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub l_updated_at: u64,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub updated_at: u64,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_opt_string")]
    pub md5: Option<String>,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_opt_string")]
    pub sha1: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct QuarkDownloadItem {
    pub fid: String,
    #[serde(default)]
    pub file_name: String,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub size: u64,
    #[serde(default)]
    pub download_url: String,
}

#[derive(Debug, Deserialize)]
pub struct QuarkCreateDirData {
    pub fid: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuarkUploadPreData {
    #[serde(default)]
    pub task_id: String,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_bool")]
    pub finish: bool,
    #[serde(default)]
    pub upload_id: String,
    #[serde(default)]
    pub obj_key: String,
    #[serde(default)]
    pub upload_url: String,
    #[serde(default)]
    pub fid: String,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub auth_info: String,
    #[serde(default)]
    pub callback: serde_json::Value,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuarkUploadPreMetadata {
    #[serde(default, deserialize_with = "serde_lenient::deserialize_u64")]
    pub part_size: u64,
}

#[derive(Debug, Deserialize)]
pub struct QuarkUploadPreEnvelope {
    #[serde(default, deserialize_with = "serde_lenient::deserialize_i64")]
    pub status: i64,
    #[serde(default, deserialize_with = "serde_lenient::deserialize_i64")]
    pub code: i64,
    #[serde(default)]
    pub message: String,
    pub data: Option<QuarkUploadPreData>,
    pub metadata: Option<QuarkUploadPreMetadata>,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuarkUpdateHashData {
    #[serde(default, deserialize_with = "serde_lenient::deserialize_bool")]
    pub finish: bool,
    #[serde(default)]
    pub fid: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuarkUploadAuthData {
    #[serde(default)]
    pub auth_key: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuarkUploadFinishData {
    #[serde(default)]
    pub fid: String,
}
