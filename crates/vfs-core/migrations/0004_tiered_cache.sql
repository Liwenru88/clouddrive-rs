-- clouddrive-rs 物理双池分层缓存、空目录同步状态与影视库预热方案表结构
-- 注：disk_cache_segments.tier / file_mtime_unix 与 os_mounts.allow_other 列
--     由 db.rs 启动时通过 PRAGMA table_info 幂等检测并执行 ALTER TABLE 增量补齐。

CREATE TABLE IF NOT EXISTS folder_sync_state (
    mount_id TEXT NOT NULL,
    dir_id TEXT NOT NULL,
    virtual_path TEXT NOT NULL,
    synced_at_unix INTEGER NOT NULL,
    child_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (mount_id, dir_id)
);

CREATE INDEX IF NOT EXISTS idx_folder_sync_state_mount_path
    ON folder_sync_state (mount_id, virtual_path);

CREATE TABLE IF NOT EXISTS warmup_profiles (
    id TEXT PRIMARY KEY NOT NULL,
    mount_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    mode TEXT NOT NULL DEFAULT 'media_hot',
    schedule TEXT NOT NULL DEFAULT 'manual',
    pin_meta_ttl_zero INTEGER NOT NULL DEFAULT 1,
    enabled INTEGER NOT NULL DEFAULT 1,
    last_run_at TEXT,
    last_summary_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (mount_id, folder_path)
);

CREATE INDEX IF NOT EXISTS idx_warmup_profiles_mount
    ON warmup_profiles (mount_id);
