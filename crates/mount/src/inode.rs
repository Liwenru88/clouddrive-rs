use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

/// NFSv3 与 FUSE 约定的根目录固定 inode 号
pub const ROOT_INO: u64 = 1;

/// 虚拟文件系统寻址目标：兼容“单网盘挂载”与“全网盘聚合根挂载”两种形态
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VirtualTarget {
    /// `None` 仅用于聚合根节点 `/`；`Some(mount_id)` 指向具体挂载点内的虚拟路径
    pub mount_id: Option<String>,
    /// 挂载点内规范化 POSIX 路径（根目录为 `"/"`）
    pub path: String,
}

impl VirtualTarget {
    pub fn aggregated_root() -> Self {
        Self {
            mount_id: None,
            path: "/".to_string(),
        }
    }

    pub fn mount_path(mount_id: String, path: String) -> Self {
        Self {
            mount_id: Some(mount_id),
            path,
        }
    }
}

struct InodeMaps {
    ino_to_target: HashMap<u64, VirtualTarget>,
    target_to_ino: HashMap<VirtualTarget, u64>,
}

/// 跨 NFSv3 与 FUSE 复用的线程安全双向 Inode 映射表
pub struct InodeTable {
    maps: RwLock<InodeMaps>,
    next_ino: AtomicU64,
}

impl InodeTable {
    /// 初始化 Inode 表；`root_mount_id` 为 `Some` 表示直接以该网盘为根目录，为 `None` 表示聚合根
    pub fn new(root_mount_id: Option<String>) -> Self {
        let root_target = VirtualTarget {
            mount_id: root_mount_id,
            path: "/".to_string(),
        };
        let mut by_ino = HashMap::new();
        let mut by_target = HashMap::new();
        by_ino.insert(ROOT_INO, root_target.clone());
        by_target.insert(root_target, ROOT_INO);

        Self {
            maps: RwLock::new(InodeMaps {
                ino_to_target: by_ino,
                target_to_ino: by_target,
            }),
            next_ino: AtomicU64::new(ROOT_INO + 1),
        }
    }

    pub fn get(&self, ino: u64) -> Option<VirtualTarget> {
        self.maps
            .read()
            .ok()
            .and_then(|maps| maps.ino_to_target.get(&ino).cloned())
    }

    /// 幂等获取或分配稳定的 64 位 inode 号
    pub fn get_or_alloc(&self, target: VirtualTarget) -> u64 {
        if let Ok(guard) = self.maps.read() {
            if let Some(&existing) = guard.target_to_ino.get(&target) {
                return existing;
            }
        }

        let Ok(mut guard) = self.maps.write() else {
            return ROOT_INO;
        };
        if let Some(&existing) = guard.target_to_ino.get(&target) {
            return existing;
        }

        let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
        guard.target_to_ino.insert(target.clone(), ino);
        guard.ino_to_target.insert(ino, target);
        ino
    }

    /// 拼接父路径与子节点名称
    pub fn join_child_path(parent_path: &str, name: &str) -> String {
        if parent_path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{}", parent_path.trim_end_matches('/'), name)
        }
    }

    /// 按 inode 号精准移除单个映射（用于清理已丢弃的临时文件句柄，永不移除根目录）
    pub fn remove_ino(&self, ino: u64) {
        if ino == ROOT_INO {
            return;
        }
        let Ok(mut guard) = self.maps.write() else {
            return;
        };
        if let Some(target) = guard.ino_to_target.remove(&ino) {
            guard.target_to_ino.remove(&target);
        }
    }

    /// 重命名节点时同步刷新前缀匹配的所有子路径映射，保持已分配 inode 稳定
    pub fn rename_prefix(&self, mount_id: &str, old_path: &str, new_path: &str) {
        let Ok(mut guard) = self.maps.write() else {
            return;
        };

        let old_prefix = format!("{}/", old_path.trim_end_matches('/'));
        let mut updates = Vec::new();
        for (&ino, target) in guard.ino_to_target.iter() {
            if target.mount_id.as_deref() != Some(mount_id) {
                continue;
            }
            if target.path == old_path {
                updates.push((ino, target.clone(), new_path.to_string()));
            } else if let Some(rest) = target.path.strip_prefix(&old_prefix) {
                let updated = format!("{}/{}", new_path.trim_end_matches('/'), rest);
                updates.push((ino, target.clone(), updated));
            }
        }

        for (ino, old_target, updated_path) in updates {
            guard.target_to_ino.remove(&old_target);
            let new_target = VirtualTarget::mount_path(mount_id.to_string(), updated_path);
            guard.target_to_ino.insert(new_target.clone(), ino);
            guard.ino_to_target.insert(ino, new_target);
        }
    }

    /// 删除节点后移除对应路径及子路径的映射
    pub fn remove_prefix(&self, mount_id: &str, path: &str) {
        let Ok(mut guard) = self.maps.write() else {
            return;
        };
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let to_drop: Vec<(u64, VirtualTarget)> = guard
            .ino_to_target
            .iter()
            .filter(|(&ino, t)| {
                ino != ROOT_INO
                    && t.mount_id.as_deref() == Some(mount_id)
                    && (t.path == path || t.path.starts_with(&prefix))
            })
            .map(|(&ino, t)| (ino, t.clone()))
            .collect();

        for (ino, target) in to_drop {
            guard.ino_to_target.remove(&ino);
            guard.target_to_ino.remove(&target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inode_table_allocates_stably_and_updates_on_rename() {
        let table = InodeTable::new(Some("m1".to_string()));
        assert_eq!(
            table.get(ROOT_INO),
            Some(VirtualTarget::mount_path("m1".into(), "/".into()))
        );

        let dir_ino = table.get_or_alloc(VirtualTarget::mount_path("m1".into(), "/docs".into()));
        let file_ino = table.get_or_alloc(VirtualTarget::mount_path(
            "m1".into(),
            "/docs/readme.md".into(),
        ));
        assert_eq!(
            dir_ino,
            table.get_or_alloc(VirtualTarget::mount_path("m1".into(), "/docs".into()))
        );

        table.rename_prefix("m1", "/docs", "/archive");
        assert_eq!(
            table.get(file_ino),
            Some(VirtualTarget::mount_path(
                "m1".into(),
                "/archive/readme.md".into()
            ))
        );

        let junk_ino = table.get_or_alloc(VirtualTarget::mount_path(
            "m1".into(),
            "/archive/._readme.md".into(),
        ));
        table.remove_ino(junk_ino);
        assert_eq!(table.get(junk_ino), None);
        table.remove_ino(ROOT_INO);
        assert!(table.get(ROOT_INO).is_some());

        table.remove_prefix("m1", "/archive");
        assert_eq!(table.get(dir_ino), None);
        assert_eq!(table.get(file_ino), None);
    }
}
