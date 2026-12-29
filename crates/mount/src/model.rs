use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 平台本地挂载后端类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountBackendKind {
    /// 方案 1：本地回环 NFSv3 免驱动挂载（nfsserve + mount_nfs）
    Nfs,
    /// 方案 2：macFUSE / Linux FUSE 本地挂载（fuser 0.23，零编译期 libfuse 依赖）
    Fuse,
    /// 方案 3：WebDAV 本地目录挂载（mount_webdav 挂载内置 /dav/ 网关）
    #[serde(rename = "webdav_mount")]
    WebDavMount,
    /// 通过标准 WebDAV 网关 URL 接入系统访达 ⌘K / Infuse
    WebDavGateway,
    /// macOS 原生 FileProvider Extension（Phase 4 经由 gRPC 对接）
    MacOsFileProviderGrpc,
}

impl MountBackendKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nfs => "nfs",
            Self::Fuse => "fuse",
            Self::WebDavMount => "webdav_mount",
            Self::WebDavGateway => "web_dav_gateway",
            Self::MacOsFileProviderGrpc => "mac_os_file_provider_grpc",
        }
    }

    pub fn from_str_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nfs" | "nfsv3" => Some(Self::Nfs),
            "fuse" | "macfuse" => Some(Self::Fuse),
            "webdav" | "webdav_mount" | "dav" => Some(Self::WebDavMount),
            "web_dav_gateway" => Some(Self::WebDavGateway),
            "mac_os_file_provider_grpc" | "fileprovider" => Some(Self::MacOsFileProviderGrpc),
            _ => None,
        }
    }
}

/// 单个本地挂载后端的宿主机环境探测结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendProbe {
    pub backend: MountBackendKind,
    pub label: String,
    pub available: bool,
    pub requires_driver: bool,
    pub summary: String,
    pub install_hint: Option<String>,
}

/// 创建并挂载本地目录的请求参数
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateOsMountRequest {
    /// 目标云盘的 mount_id；为 None 时挂载所有已启用网盘的聚合根目录
    #[serde(default)]
    pub source_mount_id: Option<String>,
    /// 挂载方案：nfs / fuse / webdav_mount
    pub backend: MountBackendKind,
    /// 本机挂载目标目录（支持 ~ 展开，例如 ~/QuarkDrive）
    pub local_dir: String,
    /// 卷显示名称（留空则自动使用源网盘名或 SkyDock）
    #[serde(default)]
    pub volume_name: Option<String>,
    /// 是否只读挂载（默认 true，防止访达误写或删除云端文件）
    #[serde(default = "default_true")]
    pub read_only: bool,
    /// 启动时是否自动恢复挂载
    #[serde(default)]
    pub auto_mount: bool,
    /// 是否拦截 macOS 访达隐藏垃圾文件（.DS_Store / ._* 等，默认 true）
    #[serde(default = "default_true")]
    pub ignore_macos_junk: bool,
    /// 允许其他系统用户与局域网 SMB 共享访问（macFUSE SessionACL::All，默认 false）
    #[serde(default)]
    pub allow_other: bool,
}

fn default_true() -> bool {
    true
}

/// 本地目录挂载会话状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsMountStatus {
    Mounted,
    Unmounted,
    Error,
}

/// 对外暴露的本地目录挂载会话视图
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OsMountSession {
    pub id: String,
    pub source_mount_id: Option<String>,
    pub backend: MountBackendKind,
    pub local_dir: String,
    pub volume_name: String,
    pub read_only: bool,
    pub auto_mount: bool,
    pub ignore_macos_junk: bool,
    #[serde(default)]
    pub allow_other: bool,
    pub status: OsMountStatus,
    pub detail: String,
    pub endpoint: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 局域网只读 NFSv3 共享网关实时运行状态
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanNfsStatus {
    pub enabled: bool,
    pub running: bool,
    pub port: u16,
    pub source_mount_id: Option<String>,
    pub read_only: bool,
    pub lan_ips: Vec<String>,
    pub export_urls: Vec<String>,
    pub mount_commands: Vec<String>,
    pub error: Option<String>,
}
