-- clouddrive-rs 性能优化与精细规则持久化表结构

CREATE TABLE IF NOT EXISTS system_settings (
    key TEXT PRIMARY KEY NOT NULL,
    value_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS folder_cache_rules (
    mount_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    min_file_size_bytes INTEGER NOT NULL DEFAULT 0,
    max_file_size_bytes INTEGER NOT NULL DEFAULT 0,
    extension_filter_mode TEXT NOT NULL DEFAULT 'disabled',
    extensions_json TEXT NOT NULL DEFAULT '[]',
    updated_at TEXT NOT NULL,
    PRIMARY KEY (mount_id, folder_path)
);

CREATE INDEX IF NOT EXISTS idx_folder_cache_rules_mount
    ON folder_cache_rules (mount_id);

CREATE TABLE IF NOT EXISTS folder_properties (
    mount_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    dir_cache_ttl_secs INTEGER,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (mount_id, folder_path)
);

CREATE INDEX IF NOT EXISTS idx_folder_properties_mount
    ON folder_properties (mount_id);

CREATE TABLE IF NOT EXISTS disk_cache_segments (
    cache_key TEXT PRIMARY KEY NOT NULL,
    mount_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    virtual_path TEXT NOT NULL,
    chunk_size INTEGER NOT NULL,
    chunk_idx INTEGER NOT NULL,
    file_path TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    last_access_unix INTEGER NOT NULL,
    created_at_unix INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_disk_cache_segments_lru
    ON disk_cache_segments (last_access_unix ASC);

CREATE INDEX IF NOT EXISTS idx_disk_cache_segments_file
    ON disk_cache_segments (mount_id, node_id);
