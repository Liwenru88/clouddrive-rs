use thiserror::Error;

/// VFS 核心错误定义（库层使用强类型错误，应用层可转为 anyhow 或 HTTP 状态码）
#[derive(Debug, Error)]
pub enum VfsError {
    #[error("节点不存在: {0}")]
    NotFound(String),

    #[error("挂载点不存在: {0}")]
    MountNotFound(String),

    #[error("挂载点已存在或路径冲突: {0}")]
    AlreadyExists(String),

    #[error("非法虚拟路径: {0}")]
    InvalidPath(String),

    #[error("操作不受当前驱动支持: {0}")]
    Unsupported(String),

    #[error("权限不足或凭据已失效: {0}")]
    AuthExpired(String),

    #[error("触发上游风控或本地限流: {0}")]
    RateLimited(String),

    #[error("配置错误: {0}")]
    Config(String),

    #[error("文件过大超出挂载内存直传限制 ({file_name}): {reason}")]
    PayloadTooLarge {
        file_name: String,
        observed_bytes: u64,
        limit_bytes: u64,
        reason: String,
    },

    #[error("传输任务已取消: {0}")]
    Cancelled(String),

    #[error("存储驱动错误: {0}")]
    Provider(String),

    #[error("数据库操作失败: {0}")]
    Database(#[from] sqlx::Error),

    #[error("本地 I/O 错误: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON 序列化/反序列化失败: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("内部错误: {0}")]
    Internal(String),
}

pub type VfsResult<T> = Result<T, VfsError>;
