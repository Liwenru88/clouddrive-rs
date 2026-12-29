-- clouddrive-rs 核心元数据与任务表结构初始化

CREATE TABLE IF NOT EXISTS mounts (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    mount_path TEXT NOT NULL UNIQUE,
    provider_type TEXT NOT NULL,
    config_json TEXT NOT NULL,
    middlewares_json TEXT NOT NULL,
    cache_policy_json TEXT NOT NULL,
    meta_ttl_secs INTEGER NOT NULL DEFAULT 300,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS credentials (
    id TEXT PRIMARY KEY NOT NULL,
    provider_type TEXT NOT NULL,
    account_label TEXT NOT NULL,
    encrypted_blob BLOB NOT NULL,
    status TEXT NOT NULL DEFAULT 'active',
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS vfs_nodes (
    mount_id TEXT NOT NULL,
    path TEXT NOT NULL,
    node_id TEXT NOT NULL,
    parent_id TEXT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    size INTEGER NOT NULL DEFAULT 0,
    mtime TEXT,
    hash TEXT,
    extra_json TEXT NOT NULL DEFAULT '{}',
    cached_at INTEGER NOT NULL,
    PRIMARY KEY (mount_id, path)
);

CREATE INDEX IF NOT EXISTS idx_vfs_nodes_mount_parent
    ON vfs_nodes (mount_id, parent_id);

CREATE INDEX IF NOT EXISTS idx_vfs_nodes_mount_node_id
    ON vfs_nodes (mount_id, node_id);

CREATE TABLE IF NOT EXISTS transfer_tasks (
    id TEXT PRIMARY KEY NOT NULL,
    task_type TEXT NOT NULL,
    mount_id TEXT NOT NULL,
    src_path TEXT NOT NULL,
    dst_path TEXT NOT NULL,
    total_bytes INTEGER NOT NULL DEFAULT 0,
    done_bytes INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_transfer_tasks_status
    ON transfer_tasks (status, updated_at);
