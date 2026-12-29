use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gateway::finder_action::LOCAL_TOKEN_HEADER;
use tracing::{info, warn};

const APP_IDENTIFIER: &str = "app.skydock.desktop";
const LEGACY_APP_IDENTIFIER: &str = "com.clouddrive.rs";

/// 解析桌面微内核的默认数据目录（与 Tauri `app_data_dir` 保持一致；优先 `SKYDOCK_DATA_DIR` 并兼容旧 `CLOUDDRIVE_DATA_DIR`），
/// 首次以新品牌启动时自动无损迁入旧 `com.clouddrive.rs` 数据目录。
pub fn resolve_default_data_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var("SKYDOCK_DATA_DIR")
        .ok()
        .or_else(|| std::env::var("CLOUDDRIVE_DATA_DIR").ok())
    {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    let (new_dir, legacy_dir) = resolve_platform_data_dirs();
    if let (Some(target), Some(legacy)) = (&new_dir, &legacy_dir) {
        if let Err(err) = migrate_legacy_data_dir_if_needed(legacy, target) {
            warn!(
                legacy = %legacy.display(),
                target = %target.display(),
                "自动迁移旧版 CloudDrive RS 数据目录失败: {err}"
            );
        }
    }

    new_dir.unwrap_or_else(|| PathBuf::from("./.skydock-desktop-data"))
}

fn resolve_platform_data_dirs() -> (Option<PathBuf>, Option<PathBuf>) {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let base = PathBuf::from(home).join("Library").join("Application Support");
            return (
                Some(base.join(APP_IDENTIFIER)),
                Some(base.join(LEGACY_APP_IDENTIFIER)),
            );
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                let base = PathBuf::from(xdg);
                return (
                    Some(base.join(APP_IDENTIFIER)),
                    Some(base.join(LEGACY_APP_IDENTIFIER)),
                );
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let base = PathBuf::from(home).join(".local").join("share");
            return (
                Some(base.join(APP_IDENTIFIER)),
                Some(base.join(LEGACY_APP_IDENTIFIER)),
            );
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.trim().is_empty() {
                let base = PathBuf::from(appdata);
                return (
                    Some(base.join(APP_IDENTIFIER)),
                    Some(base.join(LEGACY_APP_IDENTIFIER)),
                );
            }
        }
    }

    (None, None)
}

/// 若新数据目录尚不存在且旧版 `com.clouddrive.rs` 存在、未处于运行锁定态，则原子迁移至新目录。
pub(crate) fn migrate_legacy_data_dir_if_needed(legacy: &Path, target: &Path) -> std::io::Result<bool> {
    if target.exists() || !legacy.is_dir() {
        return Ok(false);
    }

    // 检查旧版实例锁，防止旧版进程仍在运行时搬迁 SQLite WAL 导致损坏
    let legacy_lock = legacy.join("instance.lock");
    if legacy_lock.exists() {
        if let Ok(lock_file) = OpenOptions::new().read(true).write(true).open(&legacy_lock) {
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if rc != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                        || err.raw_os_error() == Some(libc::EAGAIN)
                    {
                        warn!(
                            legacy = %legacy.display(),
                            "检测到旧版 CloudDrive RS 进程仍在运行，跳过数据目录自动迁移；请先彻底退出旧版后重新启动 SkyDock"
                        );
                        return Ok(false);
                    }
                } else {
                    unsafe {
                        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
                    }
                }
            }
            drop(lock_file);
        }
    }

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::rename(legacy, target)?;
    info!(
        legacy = %legacy.display(),
        target = %target.display(),
        "已自动将旧版 CloudDrive RS 数据目录无损迁移至 SkyDock"
    );
    Ok(true)
}

/// 基于操作系统排他文件锁（Unix `flock`）的进程单实例守卫：
/// 进程正常退出或意外崩溃时内核均会自动回收文件锁，不留死锁文件。
pub struct SingleInstanceGuard {
    file: File,
    #[cfg(test)]
    lock_path: PathBuf,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

impl SingleInstanceGuard {
    /// 尝试获取 `<data_dir>/instance.lock` 非阻塞排他锁；若已被运行中的主实例占用则返回 `Ok(None)`
    pub fn try_acquire(data_dir: &Path) -> std::io::Result<Option<Self>> {
        std::fs::create_dir_all(data_dir)?;
        let lock_path = data_dir.join("instance.lock");
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                    || err.raw_os_error() == Some(libc::EAGAIN)
                {
                    return Ok(None);
                }
                return Err(err);
            }
        }

        let _ = file.set_len(0);
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();

        Ok(Some(Self {
            file,
            #[cfg(test)]
            lock_path,
        }))
    }

    #[cfg(test)]
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

/// 当副进程检测到已有后台微内核在线且非 `--background` 启动时，
/// 携带 `0600` 权限 `<data_dir>/local_token` 通知主实例直接拉起桌面程序窗口。
pub fn notify_primary_open_console(data_dir: &Path, route: Option<&str>) -> bool {
    let token = match std::fs::read_to_string(data_dir.join("local_token")) {
        Ok(s) => s.trim().to_string(),
        Err(err) => {
            warn!("读取单实例通信令牌失败: {err}");
            return false;
        }
    };
    if token.is_empty() {
        return false;
    }

    let endpoint = std::fs::read_to_string(data_dir.join("runtime_endpoint"))
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:19798".to_string());

    let url = format!("{endpoint}/api/v1/runtime/open-console");
    let body = serde_json::json!({ "route": route });

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return false,
    };

    rt.block_on(async move {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
        {
            Ok(c) => c,
            Err(_) => return false,
        };
        match client
            .post(&url)
            .header(LOCAL_TOKEN_HEADER, token)
            .json(&body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                info!("已唤醒后台运行中的 SkyDock 微内核并打开程序窗口");
                true
            }
            Ok(resp) => {
                warn!(status = %resp.status(), "向主微内核发送唤起窗口请求被拒绝");
                false
            }
            Err(err) => {
                warn!("连接后台主微内核失败: {err}");
                false
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{migrate_legacy_data_dir_if_needed, SingleInstanceGuard};

    #[test]
    fn migrate_legacy_data_dir_moves_unlocked_and_skips_locked_or_existing() {
        let tmp = std::env::temp_dir().join(format!(
            "skydock_mig_test_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let legacy = tmp.join("com.clouddrive.rs");
        let target = tmp.join("app.skydock.desktop");
        std::fs::create_dir_all(&legacy).expect("create legacy");
        std::fs::write(legacy.join("clouddrive.db"), b"sqlite-data").expect("write db");

        // 1. 旧目录持锁时必须跳过迁移
        let guard = SingleInstanceGuard::try_acquire(&legacy)
            .expect("acquire legacy lock")
            .expect("lock acquired");
        assert!(
            !migrate_legacy_data_dir_if_needed(&legacy, &target).expect("skip while locked"),
            "旧进程持锁期间必须跳过自动迁移"
        );
        assert!(legacy.exists());
        assert!(!target.exists());
        drop(guard);

        // 2. 锁释放后原子无损迁移成功
        assert!(
            migrate_legacy_data_dir_if_needed(&legacy, &target).expect("migrate after unlock"),
            "锁释放后应完成迁移"
        );
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read(target.join("clouddrive.db")).expect("read migrated db"),
            b"sqlite-data"
        );

        // 3. 目标已存在时不覆盖
        std::fs::create_dir_all(&legacy).expect("recreate legacy");
        std::fs::write(legacy.join("clouddrive.db"), b"other").expect("write other");
        assert!(!migrate_legacy_data_dir_if_needed(&legacy, &target).expect("skip existing"));
        assert_eq!(
            std::fs::read(target.join("clouddrive.db")).expect("keep migrated db"),
            b"sqlite-data"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn flock_single_instance_prevents_duplicate_and_releases_on_drop() {
        let tmp = std::env::temp_dir().join(format!(
            "cdrs_lock_test_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let first = SingleInstanceGuard::try_acquire(&tmp)
            .expect("first lock")
            .expect("should acquire first");
        assert!(first.lock_path().exists());

        #[cfg(unix)]
        {
            let second = SingleInstanceGuard::try_acquire(&tmp).expect("second probe");
            assert!(second.is_none(), "主实例持锁期间副实例必须获取锁失败");
        }

        drop(first);

        let third = SingleInstanceGuard::try_acquire(&tmp)
            .expect("third lock")
            .expect("主实例释放锁后应可重新获取");
        drop(third);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
