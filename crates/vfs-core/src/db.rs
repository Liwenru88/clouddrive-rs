use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};

use crate::error::{VfsError, VfsResult};
use crate::model::{
    CachePolicy, CacheTier, CredentialSummary, DiskCacheSegmentRecord, ExtensionFilterMode,
    FolderCacheRule, FolderTtlRule, MiddlewareConfig, MountConfig, NodeKind, OsMountRecord,
    SystemPerformanceSettings, TransferOperatorType, TransferSourceMode, TransferStage,
    TransferStatus, TransferTask, VfsNode, WarmupMode, WarmupProfile, WarmupSchedule,
    WarmupSummary,
};

const INIT_MIGRATION_SQL: &str = include_str!("../migrations/0001_init.sql");
const OS_MOUNTS_MIGRATION_SQL: &str = include_str!("../migrations/0002_os_mounts.sql");
const PERF_RULES_MIGRATION_SQL: &str = include_str!("../migrations/0003_perf_rules.sql");
const TIERED_CACHE_MIGRATION_SQL: &str = include_str!("../migrations/0004_tiered_cache.sql");

/// SQLite 持久化存储层，管理挂载点、凭据、目录元数据与传输任务
#[derive(Clone)]
pub struct MetadataStore {
    pool: SqlitePool,
}

impl MetadataStore {
    /// 打开或初始化 SQLite 数据库并执行内嵌建表迁移
    pub async fn open(db_path: &Path) -> VfsResult<Self> {
        if let Some(parent) = db_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let db_url = format!("sqlite://{}", db_path.display());
        let options = SqliteConnectOptions::from_str(&db_url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await?;

        Self::apply_migrations(&pool).await?;

        Ok(Self { pool })
    }

    /// 供单元测试使用的内存 SQLite 实例
    pub async fn open_in_memory() -> VfsResult<Self> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?
            .journal_mode(SqliteJournalMode::Memory);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        Self::apply_migrations(&pool).await?;
        Ok(Self { pool })
    }

    async fn apply_migrations(pool: &SqlitePool) -> VfsResult<()> {
        sqlx::raw_sql(INIT_MIGRATION_SQL).execute(pool).await?;
        sqlx::raw_sql(OS_MOUNTS_MIGRATION_SQL).execute(pool).await?;
        sqlx::raw_sql(PERF_RULES_MIGRATION_SQL).execute(pool).await?;
        sqlx::raw_sql(TIERED_CACHE_MIGRATION_SQL).execute(pool).await?;

        ensure_column_exists(
            pool,
            "disk_cache_segments",
            "tier",
            "ALTER TABLE disk_cache_segments ADD COLUMN tier TEXT NOT NULL DEFAULT 'stream'",
        )
        .await?;
        ensure_column_exists(
            pool,
            "disk_cache_segments",
            "file_mtime_unix",
            "ALTER TABLE disk_cache_segments ADD COLUMN file_mtime_unix INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        ensure_column_exists(
            pool,
            "os_mounts",
            "allow_other",
            "ALTER TABLE os_mounts ADD COLUMN allow_other INTEGER NOT NULL DEFAULT 0",
        )
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_disk_cache_segments_tier_lru \
             ON disk_cache_segments (tier, last_access_unix ASC)",
        )
        .execute(pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_vfs_nodes_mount_node \
             ON vfs_nodes (mount_id, node_id)",
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    // ==================== 挂载点管理 ====================

    pub async fn list_mounts(&self) -> VfsResult<Vec<MountConfig>> {
        let rows = sqlx::query(
            "SELECT id, name, mount_path, provider_type, config_json, middlewares_json, \
             cache_policy_json, meta_ttl_secs, enabled, created_at, updated_at \
             FROM mounts ORDER BY created_at ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut mounts = Vec::with_capacity(rows.len());
        for row in rows {
            mounts.push(parse_mount_row(&row)?);
        }
        Ok(mounts)
    }

    pub async fn get_mount(&self, id: &str) -> VfsResult<Option<MountConfig>> {
        let row = sqlx::query(
            "SELECT id, name, mount_path, provider_type, config_json, middlewares_json, \
             cache_policy_json, meta_ttl_secs, enabled, created_at, updated_at \
             FROM mounts WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(parse_mount_row).transpose()
    }

    pub async fn upsert_mount(&self, mount: &MountConfig) -> VfsResult<()> {
        let config_str = serde_json::to_string(&mount.config_json)?;
        let mw_str = serde_json::to_string(&mount.middlewares)?;
        let cache_str = serde_json::to_string(&mount.cache_policy)?;

        sqlx::query(
            "INSERT INTO mounts \
             (id, name, mount_path, provider_type, config_json, middlewares_json, \
              cache_policy_json, meta_ttl_secs, enabled, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
              name = excluded.name, \
              mount_path = excluded.mount_path, \
              provider_type = excluded.provider_type, \
              config_json = excluded.config_json, \
              middlewares_json = excluded.middlewares_json, \
              cache_policy_json = excluded.cache_policy_json, \
              meta_ttl_secs = excluded.meta_ttl_secs, \
              enabled = excluded.enabled, \
              updated_at = excluded.updated_at",
        )
        .bind(&mount.id)
        .bind(&mount.name)
        .bind(&mount.mount_path)
        .bind(&mount.provider_type)
        .bind(&config_str)
        .bind(&mw_str)
        .bind(&cache_str)
        .bind(mount.meta_ttl_secs as i64)
        .bind(if mount.enabled { 1_i64 } else { 0_i64 })
        .bind(mount.created_at.to_rfc3339())
        .bind(mount.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn delete_mount(&self, id: &str) -> VfsResult<bool> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM vfs_nodes WHERE mount_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let res = sqlx::query("DELETE FROM mounts WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    /// 原子回写挂载点配置中的 `cookie` 字段（供夸克驱动 `Set-Cookie` 自动续期调用）
    pub async fn update_mount_cookie(&self, mount_id: &str, new_cookie: &str) -> VfsResult<()> {
        let Some(mut mount) = self.get_mount(mount_id).await? else {
            return Ok(());
        };
        if let Some(obj) = mount.config_json.as_object_mut() {
            obj.insert(
                "cookie".to_string(),
                serde_json::Value::String(new_cookie.to_string()),
            );
            mount.updated_at = Utc::now();
            self.upsert_mount(&mount).await?;
        }
        Ok(())
    }

    // ==================== 本地操作系统挂载记录表 ====================

    pub async fn list_os_mounts(&self) -> VfsResult<Vec<OsMountRecord>> {
        let rows = sqlx::query(
            "SELECT id, source_mount_id, backend, local_dir, volume_name, read_only, \
             auto_mount, ignore_macos_junk, allow_other, created_at, updated_at \
             FROM os_mounts ORDER BY created_at ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(parse_os_mount_row(&row)?);
        }
        Ok(out)
    }

    pub async fn upsert_os_mount(&self, rec: &OsMountRecord) -> VfsResult<()> {
        sqlx::query(
            "INSERT INTO os_mounts \
             (id, source_mount_id, backend, local_dir, volume_name, read_only, \
              auto_mount, ignore_macos_junk, allow_other, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
              source_mount_id = excluded.source_mount_id, \
              backend = excluded.backend, \
              local_dir = excluded.local_dir, \
              volume_name = excluded.volume_name, \
              read_only = excluded.read_only, \
              auto_mount = excluded.auto_mount, \
              ignore_macos_junk = excluded.ignore_macos_junk, \
              allow_other = excluded.allow_other, \
              updated_at = excluded.updated_at",
        )
        .bind(&rec.id)
        .bind(&rec.source_mount_id)
        .bind(&rec.backend)
        .bind(&rec.local_dir)
        .bind(&rec.volume_name)
        .bind(if rec.read_only { 1_i64 } else { 0_i64 })
        .bind(if rec.auto_mount { 1_i64 } else { 0_i64 })
        .bind(if rec.ignore_macos_junk { 1_i64 } else { 0_i64 })
        .bind(if rec.allow_other { 1_i64 } else { 0_i64 })
        .bind(rec.created_at.to_rfc3339())
        .bind(rec.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_os_mount(&self, id: &str) -> VfsResult<bool> {
        let res = sqlx::query("DELETE FROM os_mounts WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    // ==================== 节点元数据表 ====================

    pub async fn save_vfs_node(
        &self,
        mount_id: &str,
        virtual_path: &str,
        node: &VfsNode,
        cached_at: i64,
    ) -> VfsResult<()> {
        let extra_json = serde_json::to_string(&node.extra)?;
        let mtime = node.modified_at.map(|dt| dt.to_rfc3339());

        sqlx::query(
            "INSERT INTO vfs_nodes \
             (mount_id, path, node_id, parent_id, name, kind, size, mtime, hash, extra_json, cached_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(mount_id, path) DO UPDATE SET \
              node_id = excluded.node_id, \
              parent_id = excluded.parent_id, \
              name = excluded.name, \
              kind = excluded.kind, \
              size = excluded.size, \
              mtime = excluded.mtime, \
              hash = excluded.hash, \
              extra_json = excluded.extra_json, \
              cached_at = excluded.cached_at",
        )
        .bind(mount_id)
        .bind(virtual_path)
        .bind(&node.id)
        .bind(&node.parent_id)
        .bind(&node.name)
        .bind(node.kind.as_str())
        .bind(node.size as i64)
        .bind(mtime)
        .bind(&node.hash)
        .bind(extra_json)
        .bind(cached_at)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn replace_dir_children(
        &self,
        mount_id: &str,
        parent_id: &str,
        parent_virtual_path: &str,
        children: &[VfsNode],
        cached_at: i64,
    ) -> VfsResult<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM vfs_nodes WHERE mount_id = ? AND parent_id = ?")
            .bind(mount_id)
            .bind(parent_id)
            .execute(&mut *tx)
            .await?;

        for node in children {
            let child_path = if parent_virtual_path == "/" {
                format!("/{}", node.name)
            } else {
                format!("{}/{}", parent_virtual_path.trim_end_matches('/'), node.name)
            };
            let extra_json = serde_json::to_string(&node.extra)?;
            let mtime = node.modified_at.map(|dt| dt.to_rfc3339());

            sqlx::query(
                "INSERT INTO vfs_nodes \
                 (mount_id, path, node_id, parent_id, name, kind, size, mtime, hash, extra_json, cached_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(mount_id, path) DO UPDATE SET \
                  node_id = excluded.node_id, \
                  parent_id = excluded.parent_id, \
                  name = excluded.name, \
                  kind = excluded.kind, \
                  size = excluded.size, \
                  mtime = excluded.mtime, \
                  hash = excluded.hash, \
                  extra_json = excluded.extra_json, \
                  cached_at = excluded.cached_at",
            )
            .bind(mount_id)
            .bind(child_path)
            .bind(&node.id)
            .bind(parent_id)
            .bind(&node.name)
            .bind(node.kind.as_str())
            .bind(node.size as i64)
            .bind(mtime)
            .bind(&node.hash)
            .bind(extra_json)
            .bind(cached_at)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    pub async fn get_vfs_node_by_path(
        &self,
        mount_id: &str,
        virtual_path: &str,
    ) -> VfsResult<Option<(VfsNode, i64)>> {
        let row = sqlx::query(
            "SELECT node_id, parent_id, name, kind, size, mtime, hash, extra_json, cached_at \
             FROM vfs_nodes WHERE mount_id = ? AND path = ?",
        )
        .bind(mount_id)
        .bind(virtual_path)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(parse_node_row).transpose()
    }

    pub async fn list_vfs_children(
        &self,
        mount_id: &str,
        parent_id: &str,
    ) -> VfsResult<Vec<(VfsNode, i64)>> {
        let rows = sqlx::query(
            "SELECT node_id, parent_id, name, kind, size, mtime, hash, extra_json, cached_at \
             FROM vfs_nodes WHERE mount_id = ? AND parent_id = ? ORDER BY kind ASC, name ASC",
        )
        .bind(mount_id)
        .bind(parent_id)
        .fetch_all(&self.pool)
        .await?;

        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            items.push(parse_node_row(&row)?);
        }
        Ok(items)
    }

    pub async fn clear_mount_nodes(&self, mount_id: &str) -> VfsResult<()> {
        sqlx::query("DELETE FROM vfs_nodes WHERE mount_id = ?")
            .bind(mount_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 精准删除单条虚拟路径缓存记录（用于单文件删除时避免清空整盘元数据）
    pub async fn delete_vfs_node_by_path(&self, mount_id: &str, virtual_path: &str) -> VfsResult<()> {
        sqlx::query("DELETE FROM vfs_nodes WHERE mount_id = ? AND path = ?")
            .bind(mount_id)
            .bind(virtual_path)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 精准删除指定目录及其全部子树的元数据缓存（用于目录删除/重命名）
    pub async fn delete_vfs_prefix(&self, mount_id: &str, folder_path: &str) -> VfsResult<()> {
        let prefix = if folder_path == "/" {
            "/%".to_string()
        } else {
            format!("{}/%", folder_path.trim_end_matches('/'))
        };
        sqlx::query("DELETE FROM vfs_nodes WHERE mount_id = ? AND (path = ? OR path LIKE ?)")
            .bind(mount_id)
            .bind(folder_path)
            .bind(prefix)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 检查指定 `node_id` 是否仍在当前挂载点的 `vfs_nodes` 任意路径下存在（用于跨目录移动零误伤保护）
    pub async fn vfs_node_id_exists(&self, mount_id: &str, node_id: &str) -> VfsResult<bool> {
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM vfs_nodes WHERE mount_id = ? AND node_id = ? LIMIT 1",
        )
        .bind(mount_id)
        .bind(node_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(exists.is_some())
    }

    /// 提取指定目录路径及其全部后代节点中的 `(file_node_ids, dir_node_ids)`，用于级联清理已删除子树缓存
    pub async fn list_vfs_subtree_ids(
        &self,
        mount_id: &str,
        folder_path: &str,
    ) -> VfsResult<(Vec<String>, Vec<String>)> {
        let prefix = if folder_path == "/" {
            "/%".to_string()
        } else {
            format!("{}/%", folder_path.trim_end_matches('/'))
        };
        let rows = sqlx::query(
            "SELECT node_id, kind FROM vfs_nodes WHERE mount_id = ? AND (path = ? OR path LIKE ?)",
        )
        .bind(mount_id)
        .bind(folder_path)
        .bind(prefix)
        .fetch_all(&self.pool)
        .await?;

        let mut file_ids = Vec::new();
        let mut dir_ids = Vec::new();
        for row in rows {
            let nid: String = row.try_get("node_id")?;
            let kind: String = row.try_get("kind")?;
            if NodeKind::from_db_str(&kind) == NodeKind::Directory {
                dir_ids.push(nid);
            } else {
                file_ids.push(nid);
            }
        }
        Ok((file_ids, dir_ids))
    }

    /// 当 `vfs_nodes` 超过上限时按最旧 `cached_at` 裁剪多余行，防止数据库无限膨胀
    pub async fn prune_oldest_vfs_nodes(&self, max_entries: u64) -> VfsResult<u64> {
        if max_entries == 0 {
            return Ok(0);
        }
        let current = self.count_vfs_nodes().await?;
        if current <= max_entries {
            return Ok(0);
        }
        let excess = (current - max_entries) as i64;
        let res = sqlx::query(
            "DELETE FROM vfs_nodes WHERE rowid IN (\
                SELECT rowid FROM vfs_nodes ORDER BY cached_at ASC LIMIT ?\
            )",
        )
        .bind(excess)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    /// 执行 SQLite `VACUUM` 整理元数据与缓存表碎片
    pub async fn vacuum(&self) -> VfsResult<()> {
        sqlx::query("VACUUM").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn count_vfs_nodes(&self) -> VfsResult<u64> {
        let row = sqlx::query("SELECT COUNT(*) as cnt FROM vfs_nodes")
            .fetch_one(&self.pool)
            .await?;
        let cnt: i64 = row.try_get("cnt")?;
        Ok(cnt.max(0) as u64)
    }

    // ==================== 系统性能配置 / 目录缓存规则 / 目录 TTL / 磁盘分段索引 ====================

    pub async fn get_system_settings(&self) -> VfsResult<SystemPerformanceSettings> {
        let row = sqlx::query("SELECT value_json FROM system_settings WHERE key = 'performance'")
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(SystemPerformanceSettings::default());
        };
        let raw: String = row.try_get("value_json")?;
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub async fn save_system_settings(&self, settings: &SystemPerformanceSettings) -> VfsResult<()> {
        let value_json = serde_json::to_string(settings)?;
        sqlx::query(
            "INSERT INTO system_settings (key, value_json, updated_at) VALUES ('performance', ?, ?) \
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        )
        .bind(value_json)
        .bind(Utc::now().to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_folder_cache_rules(
        &self,
        mount_id: Option<&str>,
    ) -> VfsResult<Vec<FolderCacheRule>> {
        let rows = if let Some(mid) = mount_id {
            sqlx::query(
                "SELECT mount_id, folder_path, enabled, min_file_size_bytes, max_file_size_bytes, \
                 extension_filter_mode, extensions_json, updated_at \
                 FROM folder_cache_rules WHERE mount_id = ? ORDER BY folder_path ASC",
            )
            .bind(mid)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT mount_id, folder_path, enabled, min_file_size_bytes, max_file_size_bytes, \
                 extension_filter_mode, extensions_json, updated_at \
                 FROM folder_cache_rules ORDER BY mount_id ASC, folder_path ASC",
            )
            .fetch_all(&self.pool)
            .await?
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(parse_folder_cache_rule_row(&row)?);
        }
        Ok(out)
    }

    pub async fn upsert_folder_cache_rule(&self, rule: &FolderCacheRule) -> VfsResult<()> {
        let ext_json = serde_json::to_string(&rule.extensions)?;
        sqlx::query(
            "INSERT INTO folder_cache_rules \
             (mount_id, folder_path, enabled, min_file_size_bytes, max_file_size_bytes, \
              extension_filter_mode, extensions_json, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(mount_id, folder_path) DO UPDATE SET \
              enabled = excluded.enabled, \
              min_file_size_bytes = excluded.min_file_size_bytes, \
              max_file_size_bytes = excluded.max_file_size_bytes, \
              extension_filter_mode = excluded.extension_filter_mode, \
              extensions_json = excluded.extensions_json, \
              updated_at = excluded.updated_at",
        )
        .bind(&rule.mount_id)
        .bind(&rule.folder_path)
        .bind(if rule.enabled { 1_i64 } else { 0_i64 })
        .bind(rule.min_file_size_bytes as i64)
        .bind(rule.max_file_size_bytes as i64)
        .bind(rule.extension_filter_mode.as_str())
        .bind(ext_json)
        .bind(rule.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_folder_cache_rule(
        &self,
        mount_id: &str,
        folder_path: &str,
    ) -> VfsResult<bool> {
        let res =
            sqlx::query("DELETE FROM folder_cache_rules WHERE mount_id = ? AND folder_path = ?")
                .bind(mount_id)
                .bind(folder_path)
                .execute(&self.pool)
                .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn list_folder_ttl_rules(
        &self,
        mount_id: Option<&str>,
    ) -> VfsResult<Vec<FolderTtlRule>> {
        let rows = if let Some(mid) = mount_id {
            sqlx::query(
                "SELECT mount_id, folder_path, dir_cache_ttl_secs, updated_at \
                 FROM folder_properties WHERE mount_id = ? AND dir_cache_ttl_secs IS NOT NULL \
                 ORDER BY folder_path ASC",
            )
            .bind(mid)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT mount_id, folder_path, dir_cache_ttl_secs, updated_at \
                 FROM folder_properties WHERE dir_cache_ttl_secs IS NOT NULL \
                 ORDER BY mount_id ASC, folder_path ASC",
            )
            .fetch_all(&self.pool)
            .await?
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(parse_folder_ttl_row(&row)?);
        }
        Ok(out)
    }

    pub async fn upsert_folder_ttl_rule(&self, rule: &FolderTtlRule) -> VfsResult<()> {
        sqlx::query(
            "INSERT INTO folder_properties (mount_id, folder_path, dir_cache_ttl_secs, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT(mount_id, folder_path) DO UPDATE SET \
              dir_cache_ttl_secs = excluded.dir_cache_ttl_secs, \
              updated_at = excluded.updated_at",
        )
        .bind(&rule.mount_id)
        .bind(&rule.folder_path)
        .bind(rule.dir_cache_ttl_secs as i64)
        .bind(rule.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_folder_ttl_rule(
        &self,
        mount_id: &str,
        folder_path: &str,
    ) -> VfsResult<bool> {
        let res =
            sqlx::query("DELETE FROM folder_properties WHERE mount_id = ? AND folder_path = ?")
                .bind(mount_id)
                .bind(folder_path)
                .execute(&self.pool)
                .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn list_disk_cache_segments(&self) -> VfsResult<Vec<DiskCacheSegmentRecord>> {
        let rows = sqlx::query(
            "SELECT cache_key, mount_id, node_id, virtual_path, chunk_size, chunk_idx, \
             file_path, byte_size, last_access_unix, created_at_unix, tier, file_mtime_unix \
             FROM disk_cache_segments ORDER BY last_access_unix ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(parse_disk_segment_row(&row)?);
        }
        Ok(out)
    }

    pub async fn upsert_disk_cache_segment(&self, rec: &DiskCacheSegmentRecord) -> VfsResult<()> {
        sqlx::query(
            "INSERT INTO disk_cache_segments \
             (cache_key, mount_id, node_id, virtual_path, chunk_size, chunk_idx, \
              file_path, byte_size, last_access_unix, created_at_unix, tier, file_mtime_unix) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(cache_key) DO UPDATE SET \
              virtual_path = excluded.virtual_path, \
              file_path = excluded.file_path, \
              byte_size = excluded.byte_size, \
              last_access_unix = excluded.last_access_unix, \
              tier = excluded.tier, \
              file_mtime_unix = excluded.file_mtime_unix",
        )
        .bind(&rec.cache_key)
        .bind(&rec.mount_id)
        .bind(&rec.node_id)
        .bind(&rec.virtual_path)
        .bind(rec.chunk_size as i64)
        .bind(rec.chunk_idx as i64)
        .bind(&rec.file_path)
        .bind(rec.byte_size as i64)
        .bind(rec.last_access_unix)
        .bind(rec.created_at_unix)
        .bind(rec.tier.as_str())
        .bind(rec.file_mtime_unix)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 单事务批量写入磁盘分段索引（供影视库预热整段落盘复用，降低 SQLite 写放大）
    pub async fn upsert_disk_cache_segments_batch(
        &self,
        records: &[DiskCacheSegmentRecord],
    ) -> VfsResult<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for rec in records {
            sqlx::query(
                "INSERT INTO disk_cache_segments \
                 (cache_key, mount_id, node_id, virtual_path, chunk_size, chunk_idx, \
                  file_path, byte_size, last_access_unix, created_at_unix, tier, file_mtime_unix) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(cache_key) DO UPDATE SET \
                  virtual_path = excluded.virtual_path, \
                  file_path = excluded.file_path, \
                  byte_size = excluded.byte_size, \
                  last_access_unix = excluded.last_access_unix, \
                  tier = excluded.tier, \
                  file_mtime_unix = excluded.file_mtime_unix",
            )
            .bind(&rec.cache_key)
            .bind(&rec.mount_id)
            .bind(&rec.node_id)
            .bind(&rec.virtual_path)
            .bind(rec.chunk_size as i64)
            .bind(rec.chunk_idx as i64)
            .bind(&rec.file_path)
            .bind(rec.byte_size as i64)
            .bind(rec.last_access_unix)
            .bind(rec.created_at_unix)
            .bind(rec.tier.as_str())
            .bind(rec.file_mtime_unix)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn clear_disk_cache_segments_by_tier(&self, tier: CacheTier) -> VfsResult<()> {
        sqlx::query("DELETE FROM disk_cache_segments WHERE tier = ?")
            .bind(tier.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_disk_cache_segments_by_node(
        &self,
        mount_id: &str,
        node_id: &str,
    ) -> VfsResult<()> {
        sqlx::query("DELETE FROM disk_cache_segments WHERE mount_id = ? AND node_id = ?")
            .bind(mount_id)
            .bind(node_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_disk_cache_segments_by_mount(&self, mount_id: &str) -> VfsResult<()> {
        sqlx::query("DELETE FROM disk_cache_segments WHERE mount_id = ?")
            .bind(mount_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ==================== 空目录同步状态表 ====================

    pub async fn upsert_folder_sync_state(
        &self,
        mount_id: &str,
        dir_id: &str,
        virtual_path: &str,
        synced_at_unix: i64,
        child_count: usize,
    ) -> VfsResult<()> {
        sqlx::query(
            "INSERT INTO folder_sync_state (mount_id, dir_id, virtual_path, synced_at_unix, child_count) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT(mount_id, dir_id) DO UPDATE SET \
              virtual_path = excluded.virtual_path, \
              synced_at_unix = excluded.synced_at_unix, \
              child_count = excluded.child_count",
        )
        .bind(mount_id)
        .bind(dir_id)
        .bind(virtual_path)
        .bind(synced_at_unix)
        .bind(child_count as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_folder_sync_state(
        &self,
        mount_id: &str,
        dir_id: &str,
    ) -> VfsResult<Option<(i64, usize)>> {
        let row = sqlx::query(
            "SELECT synced_at_unix, child_count FROM folder_sync_state WHERE mount_id = ? AND dir_id = ?",
        )
        .bind(mount_id)
        .bind(dir_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let ts: i64 = row.try_get("synced_at_unix")?;
        let cnt: i64 = row.try_get("child_count")?;
        Ok(Some((ts, cnt.max(0) as usize)))
    }

    pub async fn delete_folder_sync_prefix(
        &self,
        mount_id: &str,
        folder_path: &str,
    ) -> VfsResult<()> {
        let prefix = if folder_path == "/" {
            "/%".to_string()
        } else {
            format!("{}/%", folder_path.trim_end_matches('/'))
        };
        sqlx::query(
            "DELETE FROM folder_sync_state WHERE mount_id = ? AND (virtual_path = ? OR virtual_path LIKE ?)",
        )
        .bind(mount_id)
        .bind(folder_path)
        .bind(prefix)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_mount_folder_sync_states(&self, mount_id: &str) -> VfsResult<()> {
        sqlx::query("DELETE FROM folder_sync_state WHERE mount_id = ?")
            .bind(mount_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ==================== 影视库预热方案表 ====================

    pub async fn list_warmup_profiles(&self) -> VfsResult<Vec<WarmupProfile>> {
        let rows = sqlx::query(
            "SELECT id, mount_id, folder_path, mode, schedule, pin_meta_ttl_zero, enabled, \
             last_run_at, last_summary_json, created_at, updated_at \
             FROM warmup_profiles ORDER BY created_at ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(parse_warmup_profile_row(&row)?);
        }
        Ok(out)
    }

    pub async fn get_warmup_profile(&self, id: &str) -> VfsResult<Option<WarmupProfile>> {
        let row = sqlx::query(
            "SELECT id, mount_id, folder_path, mode, schedule, pin_meta_ttl_zero, enabled, \
             last_run_at, last_summary_json, created_at, updated_at \
             FROM warmup_profiles WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(parse_warmup_profile_row).transpose()
    }

    pub async fn find_warmup_profile_by_path(
        &self,
        mount_id: &str,
        folder_path: &str,
    ) -> VfsResult<Option<WarmupProfile>> {
        let row = sqlx::query(
            "SELECT id, mount_id, folder_path, mode, schedule, pin_meta_ttl_zero, enabled, \
             last_run_at, last_summary_json, created_at, updated_at \
             FROM warmup_profiles WHERE mount_id = ? AND folder_path = ?",
        )
        .bind(mount_id)
        .bind(folder_path)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(parse_warmup_profile_row).transpose()
    }

    pub async fn upsert_warmup_profile(&self, profile: &WarmupProfile) -> VfsResult<()> {
        let summary_json = profile
            .last_summary
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let last_run = profile.last_run_at.map(|dt| dt.to_rfc3339());
        sqlx::query(
            "INSERT INTO warmup_profiles \
             (id, mount_id, folder_path, mode, schedule, pin_meta_ttl_zero, enabled, \
              last_run_at, last_summary_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(mount_id, folder_path) DO UPDATE SET \
              mode = excluded.mode, \
              schedule = excluded.schedule, \
              pin_meta_ttl_zero = excluded.pin_meta_ttl_zero, \
              enabled = excluded.enabled, \
              updated_at = excluded.updated_at",
        )
        .bind(&profile.id)
        .bind(&profile.mount_id)
        .bind(&profile.folder_path)
        .bind(profile.mode.as_str())
        .bind(profile.schedule.as_str())
        .bind(if profile.pin_meta_ttl_zero { 1_i64 } else { 0_i64 })
        .bind(if profile.enabled { 1_i64 } else { 0_i64 })
        .bind(last_run)
        .bind(summary_json)
        .bind(profile.created_at.to_rfc3339())
        .bind(profile.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_warmup_profile_run_result(
        &self,
        id: &str,
        last_run_at: DateTime<Utc>,
        summary: &WarmupSummary,
    ) -> VfsResult<()> {
        let summary_json = serde_json::to_string(summary)?;
        sqlx::query(
            "UPDATE warmup_profiles SET last_run_at = ?, last_summary_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(last_run_at.to_rfc3339())
        .bind(summary_json)
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_warmup_profile(&self, id: &str) -> VfsResult<bool> {
        let res = sqlx::query("DELETE FROM warmup_profiles WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn touch_disk_cache_segments_batch(
        &self,
        touches: &[(String, i64)],
    ) -> VfsResult<()> {
        if touches.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for (key, ts) in touches {
            sqlx::query("UPDATE disk_cache_segments SET last_access_unix = ? WHERE cache_key = ?")
                .bind(*ts)
                .bind(key)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn delete_disk_cache_segments(&self, cache_keys: &[String]) -> VfsResult<()> {
        if cache_keys.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for key in cache_keys {
            sqlx::query("DELETE FROM disk_cache_segments WHERE cache_key = ?")
                .bind(key)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn clear_disk_cache_segments(&self) -> VfsResult<()> {
        sqlx::query("DELETE FROM disk_cache_segments")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ==================== 凭据表（脱敏查询） ====================

    pub async fn list_credentials(&self) -> VfsResult<Vec<CredentialSummary>> {
        let rows = sqlx::query(
            "SELECT id, provider_type, account_label, status, updated_at \
             FROM credentials ORDER BY updated_at DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let updated_str: String = row.try_get("updated_at")?;
            let updated_at = DateTime::parse_from_rfc3339(&updated_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            out.push(CredentialSummary {
                id: row.try_get("id")?,
                provider_type: row.try_get("provider_type")?,
                account_label: row.try_get("account_label")?,
                status: row.try_get("status")?,
                updated_at,
            });
        }
        Ok(out)
    }

    pub async fn save_credential_blob(
        &self,
        id: &str,
        provider_type: &str,
        account_label: &str,
        encrypted_blob: &[u8],
        status: &str,
    ) -> VfsResult<()> {
        sqlx::query(
            "INSERT INTO credentials (id, provider_type, account_label, encrypted_blob, status, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
              account_label = excluded.account_label, \
              encrypted_blob = excluded.encrypted_blob, \
              status = excluded.status, \
              updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(provider_type)
        .bind(account_label)
        .bind(encrypted_blob)
        .bind(status)
        .bind(Utc::now().to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ==================== 传输任务表 ====================

    pub async fn upsert_transfer_task(&self, task: &TransferTask) -> VfsResult<()> {
        sqlx::query(
            "INSERT INTO transfer_tasks \
             (id, task_type, mount_id, src_path, dst_path, total_bytes, done_bytes, status, error, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
              total_bytes = excluded.total_bytes, \
              done_bytes = excluded.done_bytes, \
              status = excluded.status, \
              error = excluded.error, \
              updated_at = excluded.updated_at",
        )
        .bind(&task.id)
        .bind(&task.task_type)
        .bind(&task.mount_id)
        .bind(&task.src_path)
        .bind(&task.dst_path)
        .bind(task.total_bytes as i64)
        .bind(task.done_bytes as i64)
        .bind(task.status.as_str())
        .bind(&task.error)
        .bind(task.created_at.to_rfc3339())
        .bind(task.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_transfer_tasks(&self) -> VfsResult<Vec<TransferTask>> {
        let rows = sqlx::query(
            "SELECT id, task_type, mount_id, src_path, dst_path, total_bytes, done_bytes, \
             status, error, created_at, updated_at \
             FROM transfer_tasks ORDER BY created_at DESC LIMIT 200",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut tasks = Vec::with_capacity(rows.len());
        for row in rows {
            tasks.push(parse_transfer_row(&row)?);
        }
        Ok(tasks)
    }

    /// 定期裁剪已终态（`completed` / `failed`）的历史传输任务记录，绝不触碰活跃/暂停任务。
    /// - `retention_days > 0`：清理 `updated_at` 早于 N 天前的终态记录；
    /// - `max_keep_terminal > 0`：超出保留条数的最旧终态记录一并裁剪。
    pub async fn prune_transfer_tasks(
        &self,
        retention_days: u64,
        max_keep_terminal: u64,
    ) -> VfsResult<u64> {
        let mut deleted = 0u64;

        if retention_days > 0 {
            let cutoff = (Utc::now() - chrono::Duration::days(retention_days as i64)).to_rfc3339();
            let res = sqlx::query(
                "DELETE FROM transfer_tasks \
                 WHERE status IN ('completed', 'failed') AND updated_at < ?",
            )
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
            deleted = deleted.saturating_add(res.rows_affected());
        }

        if max_keep_terminal > 0 {
            let res = sqlx::query(
                "DELETE FROM transfer_tasks WHERE id IN (\
                    SELECT id FROM transfer_tasks \
                    WHERE status IN ('completed', 'failed') \
                    ORDER BY updated_at DESC LIMIT -1 OFFSET ?\
                )",
            )
            .bind(max_keep_terminal as i64)
            .execute(&self.pool)
            .await?;
            deleted = deleted.saturating_add(res.rows_affected());
        }

        Ok(deleted)
    }
}

fn parse_mount_row(row: &sqlx::sqlite::SqliteRow) -> VfsResult<MountConfig> {
    let config_str: String = row.try_get("config_json")?;
    let mw_str: String = row.try_get("middlewares_json")?;
    let cache_str: String = row.try_get("cache_policy_json")?;
    let meta_ttl: i64 = row.try_get("meta_ttl_secs")?;
    let enabled: i64 = row.try_get("enabled")?;
    let created_str: String = row.try_get("created_at")?;
    let updated_str: String = row.try_get("updated_at")?;

    Ok(MountConfig {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        mount_path: row.try_get("mount_path")?,
        provider_type: row.try_get("provider_type")?,
        config_json: serde_json::from_str(&config_str)?,
        middlewares: serde_json::from_str::<MiddlewareConfig>(&mw_str).unwrap_or_default(),
        cache_policy: serde_json::from_str::<CachePolicy>(&cache_str).unwrap_or_default(),
        meta_ttl_secs: meta_ttl.max(5) as u64,
        enabled: enabled != 0,
        created_at: DateTime::parse_from_rfc3339(&created_str)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|e| VfsError::Internal(format!("解析 created_at 失败: {e}")))?,
        updated_at: DateTime::parse_from_rfc3339(&updated_str)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|e| VfsError::Internal(format!("解析 updated_at 失败: {e}")))?,
    })
}

fn parse_node_row(row: &sqlx::sqlite::SqliteRow) -> VfsResult<(VfsNode, i64)> {
    let kind_str: String = row.try_get("kind")?;
    let size: i64 = row.try_get("size")?;
    let mtime_opt: Option<String> = row.try_get("mtime")?;
    let extra_str: String = row.try_get("extra_json")?;
    let cached_at: i64 = row.try_get("cached_at")?;

    let modified_at = mtime_opt.and_then(|s| {
        DateTime::parse_from_rfc3339(&s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    });
    let extra = serde_json::from_str::<HashMap<String, String>>(&extra_str).unwrap_or_default();

    Ok((
        VfsNode {
            id: row.try_get("node_id")?,
            parent_id: row.try_get("parent_id")?,
            name: row.try_get("name")?,
            kind: NodeKind::from_db_str(&kind_str),
            size: size.max(0) as u64,
            modified_at,
            hash: row.try_get("hash")?,
            extra,
        },
        cached_at,
    ))
}

fn parse_os_mount_row(row: &sqlx::sqlite::SqliteRow) -> VfsResult<OsMountRecord> {
    let read_only: i64 = row.try_get("read_only")?;
    let auto_mount: i64 = row.try_get("auto_mount")?;
    let ignore_junk: i64 = row.try_get("ignore_macos_junk")?;
    let allow_other: i64 = row.try_get("allow_other").unwrap_or(0);
    let created_str: String = row.try_get("created_at")?;
    let updated_str: String = row.try_get("updated_at")?;

    Ok(OsMountRecord {
        id: row.try_get("id")?,
        source_mount_id: row.try_get("source_mount_id")?,
        backend: row.try_get("backend")?,
        local_dir: row.try_get("local_dir")?,
        volume_name: row.try_get("volume_name")?,
        read_only: read_only != 0,
        auto_mount: auto_mount != 0,
        ignore_macos_junk: ignore_junk != 0,
        allow_other: allow_other != 0,
        created_at: DateTime::parse_from_rfc3339(&created_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn parse_transfer_row(row: &sqlx::sqlite::SqliteRow) -> VfsResult<TransferTask> {
    let status_str: String = row.try_get("status")?;
    let task_type: String = row.try_get("task_type")?;
    let total_bytes: i64 = row.try_get("total_bytes")?;
    let done_bytes: i64 = row.try_get("done_bytes")?;
    let created_str: String = row.try_get("created_at")?;
    let updated_str: String = row.try_get("updated_at")?;
    let operator_type = match task_type.as_str() {
        "mount_write" => TransferOperatorType::MountWrite,
        "copy" => TransferOperatorType::Copy,
        "download" => TransferOperatorType::Download,
        "backup" => TransferOperatorType::Backup,
        _ => TransferOperatorType::ManualUpload,
    };

    let status = TransferStatus::from_db_str(&status_str);
    let src_path: String = row.try_get("src_path")?;
    let source_mode = if src_path.starts_with("memory://") {
        TransferSourceMode::Memory
    } else if task_type == "copy" {
        TransferSourceMode::DiskSpool
    } else {
        TransferSourceMode::LocalStream
    };
    let stage = match status {
        TransferStatus::Pending => TransferStage::Queued,
        TransferStatus::Running | TransferStatus::Paused => {
            if task_type == "download" {
                TransferStage::Downloading
            } else {
                TransferStage::Uploading
            }
        }
        TransferStatus::Completed => TransferStage::Completed,
        TransferStatus::Failed => TransferStage::Failed,
    };

    Ok(TransferTask {
        id: row.try_get("id")?,
        task_type,
        mount_id: row.try_get("mount_id")?,
        src_path,
        dst_path: row.try_get("dst_path")?,
        total_bytes: total_bytes.max(0) as u64,
        done_bytes: done_bytes.max(0) as u64,
        status,
        error: row.try_get("error")?,
        priority: operator_type.default_priority(),
        operator_type,
        stage,
        source_mode,
        speed_bps: 0,
        eta_secs: None,
        part_index: None,
        part_total: None,
        rapid_uploaded: false,
        created_at: DateTime::parse_from_rfc3339(&created_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn parse_folder_cache_rule_row(row: &sqlx::sqlite::SqliteRow) -> VfsResult<FolderCacheRule> {
    let enabled: i64 = row.try_get("enabled")?;
    let min_size: i64 = row.try_get("min_file_size_bytes")?;
    let max_size: i64 = row.try_get("max_file_size_bytes")?;
    let mode_str: String = row.try_get("extension_filter_mode")?;
    let ext_json: String = row.try_get("extensions_json")?;
    let updated_str: String = row.try_get("updated_at")?;
    Ok(FolderCacheRule {
        mount_id: row.try_get("mount_id")?,
        folder_path: row.try_get("folder_path")?,
        enabled: enabled != 0,
        min_file_size_bytes: min_size.max(0) as u64,
        max_file_size_bytes: max_size.max(0) as u64,
        extension_filter_mode: ExtensionFilterMode::from_db_str(&mode_str),
        extensions: serde_json::from_str(&ext_json).unwrap_or_default(),
        updated_at: DateTime::parse_from_rfc3339(&updated_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn parse_folder_ttl_row(row: &sqlx::sqlite::SqliteRow) -> VfsResult<FolderTtlRule> {
    let ttl: i64 = row.try_get("dir_cache_ttl_secs")?;
    let updated_str: String = row.try_get("updated_at")?;
    Ok(FolderTtlRule {
        mount_id: row.try_get("mount_id")?,
        folder_path: row.try_get("folder_path")?,
        dir_cache_ttl_secs: ttl.max(0) as u64,
        updated_at: DateTime::parse_from_rfc3339(&updated_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn parse_disk_segment_row(row: &sqlx::sqlite::SqliteRow) -> VfsResult<DiskCacheSegmentRecord> {
    let chunk_size: i64 = row.try_get("chunk_size")?;
    let chunk_idx: i64 = row.try_get("chunk_idx")?;
    let byte_size: i64 = row.try_get("byte_size")?;
    let tier_str: String = row
        .try_get("tier")
        .unwrap_or_else(|_| "stream".to_string());
    let file_mtime_unix: i64 = row.try_get("file_mtime_unix").unwrap_or(0);
    Ok(DiskCacheSegmentRecord {
        cache_key: row.try_get("cache_key")?,
        mount_id: row.try_get("mount_id")?,
        node_id: row.try_get("node_id")?,
        virtual_path: row.try_get("virtual_path")?,
        chunk_size: chunk_size.max(1) as u64,
        chunk_idx: chunk_idx.max(0) as u64,
        file_path: row.try_get("file_path")?,
        byte_size: byte_size.max(0) as u64,
        last_access_unix: row.try_get("last_access_unix")?,
        created_at_unix: row.try_get("created_at_unix")?,
        tier: CacheTier::from_db_str(&tier_str),
        file_mtime_unix,
    })
}

fn parse_warmup_profile_row(row: &sqlx::sqlite::SqliteRow) -> VfsResult<WarmupProfile> {
    let mode_str: String = row.try_get("mode")?;
    let schedule_str: String = row.try_get("schedule")?;
    let pin_ttl: i64 = row.try_get("pin_meta_ttl_zero")?;
    let enabled: i64 = row.try_get("enabled")?;
    let last_run_opt: Option<String> = row.try_get("last_run_at")?;
    let summary_opt: Option<String> = row.try_get("last_summary_json")?;
    let created_str: String = row.try_get("created_at")?;
    let updated_str: String = row.try_get("updated_at")?;

    Ok(WarmupProfile {
        id: row.try_get("id")?,
        mount_id: row.try_get("mount_id")?,
        folder_path: row.try_get("folder_path")?,
        mode: WarmupMode::from_db_str(&mode_str),
        schedule: WarmupSchedule::from_db_str(&schedule_str),
        pin_meta_ttl_zero: pin_ttl != 0,
        enabled: enabled != 0,
        last_run_at: last_run_opt.and_then(|s| {
            DateTime::parse_from_rfc3339(&s)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        }),
        last_summary: summary_opt.and_then(|s| serde_json::from_str::<WarmupSummary>(&s).ok()),
        created_at: DateTime::parse_from_rfc3339(&created_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

/// 幂等检查 SQLite 指定表是否已含目标列，缺失时再执行 `ALTER TABLE` 增量加列
async fn ensure_column_exists(
    pool: &SqlitePool,
    table: &str,
    column: &str,
    alter_sql: &str,
) -> VfsResult<()> {
    let pragma = format!("PRAGMA table_info({table})");
    let rows = sqlx::query(&pragma).fetch_all(pool).await?;
    let exists = rows.iter().any(|row| {
        row.try_get::<String, _>("name")
            .map(|name| name == column)
            .unwrap_or(false)
    });
    if !exists {
        sqlx::query(alter_sql).execute(pool).await?;
    }
    Ok(())
}
