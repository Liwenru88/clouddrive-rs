-- 本地操作系统挂载会话持久化表（支持重启自动恢复挂载）

CREATE TABLE IF NOT EXISTS os_mounts (
    id TEXT PRIMARY KEY NOT NULL,
    source_mount_id TEXT,
    backend TEXT NOT NULL,
    local_dir TEXT NOT NULL UNIQUE,
    volume_name TEXT NOT NULL,
    read_only INTEGER NOT NULL DEFAULT 1,
    auto_mount INTEGER NOT NULL DEFAULT 0,
    ignore_macos_junk INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
