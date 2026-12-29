use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::Utc;
use moka::future::Cache;

use crate::db::MetadataStore;
use crate::error::VfsResult;
use crate::model::{normalize_virtual_path, NodeKind, VfsNode};

/// 目录刷新前后对比产出的变更差集（用于联动回收远端已删除或已修改文件的本地缓存）
#[derive(Debug, Default)]
pub struct DirReconcileDiff {
    /// 本目录中消失的旧文件：`(旧虚拟路径, 旧节点)`
    pub removed_files: Vec<(String, VfsNode)>,
    /// 本目录中消失的旧子文件夹：`(旧虚拟路径, 旧节点)`
    pub removed_dirs: Vec<(String, VfsNode)>,
    /// 同 `node_id` 但体积或修改时间发生变化的旧文件（如远端原地覆盖）
    pub modified_files: Vec<(String, VfsNode)>,
}

fn join_child_path(parent_virtual_path: &str, name: &str) -> String {
    if parent_virtual_path == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", parent_virtual_path.trim_end_matches('/'))
    }
}

#[derive(Debug, Clone)]
struct CachedDirEntry {
    nodes: Vec<VfsNode>,
    cached_at_unix: i64,
}

#[derive(Debug, Clone)]
struct CachedNodeEntry {
    node: VfsNode,
    cached_at_unix: i64,
}

/// 生成从具体路径向上回溯到根目录 `/` 的祖先路径链，用于目录缓存规则与目录 TTL 的最长前缀继承
pub fn ancestor_paths(virtual_path: &str) -> Vec<String> {
    let norm = normalize_virtual_path(virtual_path).unwrap_or_else(|_| "/".to_string());
    if norm == "/" {
        return vec!["/".to_string()];
    }
    let mut out = Vec::new();
    let mut cur = norm;
    loop {
        out.push(cur.clone());
        if cur == "/" {
            break;
        }
        match cur.rsplit_once('/') {
            Some(("", _)) | None => cur = "/".to_string(),
            Some((parent, _)) => cur = parent.to_string(),
        }
    }
    out
}

/// 判断缓存条目在给定 `ttl_secs` 下是否仍有效；约定 `ttl_secs == 0` 表示永不按时间过期
fn is_fresh(now_unix: i64, cached_at_unix: i64, ttl_secs: u64) -> bool {
    ttl_secs == 0 || now_unix.saturating_sub(cached_at_unix) <= ttl_secs as i64
}

/// 双层元数据缓存：L1 为 `moka` 内存 LRU，L2 为 SQLite `vfs_nodes` 持久化表
#[derive(Clone)]
pub struct MetaCache {
    store: MetadataStore,
    dir_cache: Cache<(String, String), CachedDirEntry>,
    path_cache: Cache<(String, String), CachedNodeEntry>,
    /// 近期上传/新建的子节点短时保护表（避免网盘列表接口短暂最终一致性延迟导致刚上传文件闪退）
    recent_children: Cache<(String, String), Vec<VfsNode>>,
}

impl MetaCache {
    pub fn new(store: MetadataStore) -> Self {
        let dir_cache = Cache::builder()
            .max_capacity(8_192)
            .time_to_live(Duration::from_secs(3600))
            .support_invalidation_closures()
            .build();
        let path_cache = Cache::builder()
            .max_capacity(100_000)
            .time_to_live(Duration::from_secs(3600))
            .support_invalidation_closures()
            .build();
        let recent_children = Cache::builder()
            .max_capacity(1_024)
            .time_to_live(Duration::from_secs(20))
            .support_invalidation_closures()
            .build();

        Self {
            store,
            dir_cache,
            path_cache,
            recent_children,
        }
    }

    /// 读取目录列表缓存（先查 L1 内存，未命中时回查 L2 SQLite；`ttl_secs == 0` 永不过期）
    pub async fn get_dir(
        &self,
        mount_id: &str,
        dir_id: &str,
        ttl_secs: u64,
    ) -> VfsResult<Option<Vec<VfsNode>>> {
        let now = Utc::now().timestamp();
        let key = (mount_id.to_string(), dir_id.to_string());

        if let Some(entry) = self.dir_cache.get(&key).await {
            if is_fresh(now, entry.cached_at_unix, ttl_secs) {
                return Ok(Some(entry.nodes));
            }
        }

        let rows = self.store.list_vfs_children(mount_id, dir_id).await?;
        if rows.is_empty() {
            // 检查空目录同步状态表：已同步且在有效 TTL 内的空目录直接命中，杜绝反复穿透上游 API
            if let Some((synced_at, child_count)) =
                self.store.get_folder_sync_state(mount_id, dir_id).await?
            {
                if child_count == 0 && is_fresh(now, synced_at, ttl_secs) {
                    self.dir_cache
                        .insert(
                            key,
                            CachedDirEntry {
                                nodes: Vec::new(),
                                cached_at_unix: synced_at,
                            },
                        )
                        .await;
                    return Ok(Some(Vec::new()));
                }
            }
            return Ok(None);
        }

        let oldest = rows.iter().map(|(_, ts)| *ts).min().unwrap_or(0);
        if !is_fresh(now, oldest, ttl_secs) {
            return Ok(None);
        }

        let nodes: Vec<VfsNode> = rows.into_iter().map(|(node, _)| node).collect();
        self.dir_cache
            .insert(
                key,
                CachedDirEntry {
                    nodes: nodes.clone(),
                    cached_at_unix: oldest,
                },
            )
            .await;

        Ok(Some(nodes))
    }

    /// 写入目录列表、同步刷新路径索引并返回新旧差集（同时立即清理消失/改名条目的 L1 `path_cache` 鬼影）
    pub async fn put_dir_with_diff(
        &self,
        mount_id: &str,
        parent_id: &str,
        parent_virtual_path: &str,
        children: &[VfsNode],
        max_meta_entries: u64,
    ) -> VfsResult<DirReconcileDiff> {
        let now = Utc::now().timestamp();
        let old_children: Vec<VfsNode> = {
            let db_rows = self.store.list_vfs_children(mount_id, parent_id).await?;
            if !db_rows.is_empty() {
                db_rows.into_iter().map(|(n, _)| n).collect()
            } else {
                self.dir_cache
                    .get(&(mount_id.to_string(), parent_id.to_string()))
                    .await
                    .map(|e| e.nodes)
                    .unwrap_or_default()
            }
        };

        self.store
            .replace_dir_children(mount_id, parent_id, parent_virtual_path, children, now)
            .await?;
        let _ = self
            .store
            .upsert_folder_sync_state(mount_id, parent_id, parent_virtual_path, now, children.len())
            .await;

        self.dir_cache
            .insert(
                (mount_id.to_string(), parent_id.to_string()),
                CachedDirEntry {
                    nodes: children.to_vec(),
                    cached_at_unix: now,
                },
            )
            .await;

        for node in children {
            let child_path = join_child_path(parent_virtual_path, &node.name);
            self.path_cache
                .insert(
                    (mount_id.to_string(), child_path),
                    CachedNodeEntry {
                        node: node.clone(),
                        cached_at_unix: now,
                    },
                )
                .await;
        }

        let mut diff = DirReconcileDiff::default();
        if !old_children.is_empty() {
            let new_names: HashSet<&str> = children.iter().map(|n| n.name.as_str()).collect();
            let new_by_id: HashMap<&str, &VfsNode> =
                children.iter().map(|n| (n.id.as_str(), n)).collect();

            for old in old_children {
                let old_path = join_child_path(parent_virtual_path, &old.name);
                if !new_names.contains(old.name.as_str()) {
                    self.path_cache
                        .invalidate(&(mount_id.to_string(), old_path.clone()))
                        .await;
                }
                match new_by_id.get(old.id.as_str()) {
                    None => {
                        if old.kind == NodeKind::Directory {
                            diff.removed_dirs.push((old_path, old));
                        } else {
                            diff.removed_files.push((old_path, old));
                        }
                    }
                    Some(new_node) => {
                        if old.kind == NodeKind::File
                            && (old.size != new_node.size
                                || old.modified_at != new_node.modified_at)
                        {
                            diff.modified_files.push((old_path, old));
                        }
                    }
                }
            }
        }

        if max_meta_entries > 0 {
            let _ = self.store.prune_oldest_vfs_nodes(max_meta_entries).await;
        }

        Ok(diff)
    }

    /// 写入目录列表并同步刷新路径索引（兼容不需要差集的调用方）
    pub async fn put_dir(
        &self,
        mount_id: &str,
        parent_id: &str,
        parent_virtual_path: &str,
        children: &[VfsNode],
        max_meta_entries: u64,
    ) -> VfsResult<()> {
        let _ = self
            .put_dir_with_diff(
                mount_id,
                parent_id,
                parent_virtual_path,
                children,
                max_meta_entries,
            )
            .await?;
        Ok(())
    }

    /// 立即失效单条虚拟路径的 L1 `path_cache`
    pub async fn invalidate_path(&self, mount_id: &str, virtual_path: &str) {
        self.path_cache
            .invalidate(&(mount_id.to_string(), virtual_path.to_string()))
            .await;
    }

    /// 按 POSIX 虚拟路径读取单个节点缓存（`ttl_secs == 0` 永不按时间过期）
    pub async fn get_by_path(
        &self,
        mount_id: &str,
        virtual_path: &str,
        ttl_secs: u64,
    ) -> VfsResult<Option<VfsNode>> {
        let now = Utc::now().timestamp();
        let key = (mount_id.to_string(), virtual_path.to_string());

        if let Some(entry) = self.path_cache.get(&key).await {
            if is_fresh(now, entry.cached_at_unix, ttl_secs) {
                return Ok(Some(entry.node));
            }
        }

        if let Some((node, cached_at)) = self
            .store
            .get_vfs_node_by_path(mount_id, virtual_path)
            .await?
        {
            if is_fresh(now, cached_at, ttl_secs) {
                self.path_cache
                    .insert(
                        key,
                        CachedNodeEntry {
                            node: node.clone(),
                            cached_at_unix: cached_at,
                        },
                    )
                    .await;
                return Ok(Some(node));
            }
        }

        Ok(None)
    }

    /// 仅更新 L1 路径索引（不向 L2 目录表写入孤立单行，避免被 `get_dir` 误判为完整目录）
    pub async fn put_node(
        &self,
        mount_id: &str,
        virtual_path: &str,
        node: &VfsNode,
    ) -> VfsResult<()> {
        let now = Utc::now().timestamp();
        self.path_cache
            .insert(
                (mount_id.to_string(), virtual_path.to_string()),
                CachedNodeEntry {
                    node: node.clone(),
                    cached_at_unix: now,
                },
            )
            .await;
        Ok(())
    }

    /// 上传或新建目录成功后立即回填元数据缓存
    pub async fn upsert_child_node(
        &self,
        mount_id: &str,
        parent_id: &str,
        virtual_path: &str,
        node: &VfsNode,
    ) -> VfsResult<()> {
        let now = Utc::now().timestamp();
        let mut normalized = node.clone();
        normalized.parent_id = parent_id.to_string();

        self.path_cache
            .insert(
                (mount_id.to_string(), virtual_path.to_string()),
                CachedNodeEntry {
                    node: normalized.clone(),
                    cached_at_unix: now,
                },
            )
            .await;

        let dir_key = (mount_id.to_string(), parent_id.to_string());
        let mut recent = self.recent_children.get(&dir_key).await.unwrap_or_default();
        upsert_vec_node(&mut recent, normalized.clone());
        self.recent_children.insert(dir_key.clone(), recent).await;

        if let Some(mut entry) = self.dir_cache.get(&dir_key).await {
            upsert_vec_node(&mut entry.nodes, normalized.clone());
            self.dir_cache.insert(dir_key, entry).await;
            self.store
                .save_vfs_node(mount_id, virtual_path, &normalized, now)
                .await?;
        } else if !self
            .store
            .list_vfs_children(mount_id, parent_id)
            .await?
            .is_empty()
        {
            self.store
                .save_vfs_node(mount_id, virtual_path, &normalized, now)
                .await?;
        }

        Ok(())
    }

    /// 将近期刚上传/新建的子节点合并进刚从上游拉取的目录列表中（上游已有同名节点时以上游为准）
    pub async fn merge_recent_children(
        &self,
        mount_id: &str,
        parent_id: &str,
        mut upstream: Vec<VfsNode>,
    ) -> Vec<VfsNode> {
        let key = (mount_id.to_string(), parent_id.to_string());
        let Some(recent) = self.recent_children.get(&key).await else {
            return upstream;
        };
        for item in recent {
            if !upstream.iter().any(|u| u.name == item.name) {
                upstream.push(item);
            }
        }
        upstream
    }

    /// 局部精准移除单个已删除文件（保留同挂载点其他所有已缓存目录，避免整盘冷启动抖动）
    pub async fn remove_file_node(
        &self,
        mount_id: &str,
        parent_id: &str,
        virtual_path: &str,
        file_name: &str,
    ) -> VfsResult<()> {
        self.store
            .delete_vfs_node_by_path(mount_id, virtual_path)
            .await?;
        self.path_cache
            .invalidate(&(mount_id.to_string(), virtual_path.to_string()))
            .await;

        let dir_key = (mount_id.to_string(), parent_id.to_string());
        if let Some(mut entry) = self.dir_cache.get(&dir_key).await {
            entry.nodes.retain(|n| n.name != file_name);
            self.dir_cache.insert(dir_key.clone(), entry).await;
        }
        if let Some(mut recent) = self.recent_children.get(&dir_key).await {
            recent.retain(|n| n.name != file_name);
            if recent.is_empty() {
                self.recent_children.invalidate(&dir_key).await;
            } else {
                self.recent_children.insert(dir_key, recent).await;
            }
        }
        Ok(())
    }

    /// 局部精准更新已重命名的单个文件（不清空同挂载点其他目录缓存）
    pub async fn rename_file_node(
        &self,
        mount_id: &str,
        parent_id: &str,
        old_path: &str,
        new_path: &str,
        old_name: &str,
        _new_name: &str,
        updated_node: &VfsNode,
    ) -> VfsResult<()> {
        self.remove_file_node(mount_id, parent_id, old_path, old_name)
            .await?;
        self.upsert_child_node(mount_id, parent_id, new_path, updated_node)
            .await?;
        Ok(())
    }

    /// 精准失效指定目录路径及其全部子树缓存（用于目录删除/重命名或单目录手动过期）
    pub async fn invalidate_folder_prefix(
        &self,
        mount_id: &str,
        parent_id: Option<&str>,
        folder_path: &str,
        folder_name: Option<&str>,
        folder_node_id: Option<&str>,
    ) -> VfsResult<()> {
        let norm = normalize_virtual_path(folder_path)?;
        if norm == "/" {
            return self.invalidate_mount(mount_id).await;
        }

        self.store.delete_vfs_prefix(mount_id, &norm).await?;
        let _ = self.store.delete_folder_sync_prefix(mount_id, &norm).await;
        let mid = mount_id.to_string();
        let prefix_slash = format!("{}/", norm.trim_end_matches('/'));
        let exact = norm.clone();
        if let Err(err) = self
            .path_cache
            .invalidate_entries_if(move |k, _| {
                k.0 == mid && (k.1 == exact || k.1.starts_with(&prefix_slash))
            })
        {
            tracing::warn!(mount_id = %mount_id, "局部失效 path_cache 失败: {err}");
        }

        if let Some(fid) = folder_node_id {
            self.dir_cache
                .invalidate(&(mount_id.to_string(), fid.to_string()))
                .await;
            self.recent_children
                .invalidate(&(mount_id.to_string(), fid.to_string()))
                .await;
        }

        if let (Some(pid), Some(fname)) = (parent_id, folder_name) {
            let pkey = (mount_id.to_string(), pid.to_string());
            if let Some(mut entry) = self.dir_cache.get(&pkey).await {
                entry.nodes.retain(|n| n.name != fname);
                self.dir_cache.insert(pkey.clone(), entry).await;
            }
            if let Some(mut recent) = self.recent_children.get(&pkey).await {
                recent.retain(|n| n.name != fname);
                if recent.is_empty() {
                    self.recent_children.invalidate(&pkey).await;
                } else {
                    self.recent_children.insert(pkey, recent).await;
                }
            }
        } else {
            // 未知被过期目录的深层子目录 node_id 时，保守失效该挂载点内存目录表（保留其他挂载点）
            let mid2 = mount_id.to_string();
            let _ = self
                .dir_cache
                .invalidate_entries_if(move |k, _| k.0 == mid2);
        }

        Ok(())
    }

    /// 精准清理远端已删除子树的全部元数据和子目录缓存（仅移除已知 `dir_ids`，绝不误清同云盘无关目录缓存）
    pub async fn purge_removed_subtree(
        &self,
        mount_id: &str,
        folder_path: &str,
        dir_ids: &[String],
        parent_entry: Option<(&str, &str)>,
    ) -> VfsResult<()> {
        let norm = normalize_virtual_path(folder_path)?;
        if norm == "/" {
            return self.invalidate_mount(mount_id).await;
        }

        self.store.delete_vfs_prefix(mount_id, &norm).await?;
        let _ = self.store.delete_folder_sync_prefix(mount_id, &norm).await;

        let mid = mount_id.to_string();
        let prefix_slash = format!("{}/", norm.trim_end_matches('/'));
        let exact = norm.clone();
        if let Err(err) = self
            .path_cache
            .invalidate_entries_if(move |k, _| {
                k.0 == mid && (k.1 == exact || k.1.starts_with(&prefix_slash))
            })
        {
            tracing::warn!(mount_id = %mount_id, "清理已删除子树 path_cache 失败: {err}");
        }
        self.path_cache.run_pending_tasks().await;

        for did in dir_ids {
            let key = (mount_id.to_string(), did.clone());
            self.dir_cache.invalidate(&key).await;
            self.recent_children.invalidate(&key).await;
        }

        if let Some((pid, fname)) = parent_entry {
            let pkey = (mount_id.to_string(), pid.to_string());
            if let Some(mut entry) = self.dir_cache.get(&pkey).await {
                entry.nodes.retain(|n| n.name != fname);
                self.dir_cache.insert(pkey.clone(), entry).await;
            }
            if let Some(mut recent) = self.recent_children.get(&pkey).await {
                recent.retain(|n| n.name != fname);
                if recent.is_empty() {
                    self.recent_children.invalidate(&pkey).await;
                } else {
                    self.recent_children.insert(pkey, recent).await;
                }
            }
        }

        Ok(())
    }

    /// 失效指定挂载点的全部元数据缓存
    pub async fn invalidate_mount(&self, mount_id: &str) -> VfsResult<()> {
        self.store.clear_mount_nodes(mount_id).await?;
        let _ = self.store.clear_mount_folder_sync_states(mount_id).await;
        let target = mount_id.to_string();
        if let Err(err) = self.dir_cache.invalidate_entries_if(move |k, _| k.0 == target) {
            tracing::warn!(mount_id = %mount_id, "失效 dir_cache 失败: {err}");
        }
        let target2 = mount_id.to_string();
        if let Err(err) = self
            .path_cache
            .invalidate_entries_if(move |k, _| k.0 == target2)
        {
            tracing::warn!(mount_id = %mount_id, "失效 path_cache 失败: {err}");
        }
        let target3 = mount_id.to_string();
        if let Err(err) = self
            .recent_children
            .invalidate_entries_if(move |k, _| k.0 == target3)
        {
            tracing::warn!(mount_id = %mount_id, "失效 recent_children 失败: {err}");
        }
        Ok(())
    }

    pub async fn vacuum(&self) -> VfsResult<()> {
        self.store.vacuum().await
    }

    pub async fn entry_count(&self) -> u64 {
        self.store.count_vfs_nodes().await.unwrap_or(0)
    }
}

fn upsert_vec_node(nodes: &mut Vec<VfsNode>, node: VfsNode) {
    if let Some(existing) = nodes
        .iter_mut()
        .find(|n| n.name == node.name || (!node.id.is_empty() && n.id == node.id))
    {
        *existing = node;
    } else {
        nodes.push(node);
    }
}
