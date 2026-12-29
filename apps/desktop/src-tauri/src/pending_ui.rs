use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct PendingRejectedNotice {
    pub mount_id: String,
    pub parent_path: String,
    pub file_name: String,
    pub observed_bytes: u64,
    pub limit_bytes: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingSourceFault {
    pub state: String,
    pub reason: String,
}

/// 懒创建窗口首帧消费的待处理状态快照（彻底消除无窗口或冷启竞态丢事件）
#[derive(Debug, Clone, Serialize, Default)]
pub struct PendingUiSnapshot {
    pub initial_route: Option<String>,
    pub external_upload_paths: Vec<String>,
    pub rejected_notice: Option<PendingRejectedNotice>,
    pub cookie_alerts: HashMap<String, String>,
    pub source_faults: HashMap<String, PendingSourceFault>,
}

#[derive(Default)]
struct Inner {
    initial_route: Option<String>,
    external_upload_paths: Vec<String>,
    rejected_notice: Option<PendingRejectedNotice>,
    cookie_alerts: HashMap<String, String>,
    source_faults: HashMap<String, PendingSourceFault>,
    last_notified: HashMap<String, Instant>,
}

/// 内核态 UI 事件缓冲桥：在 0 页面进程期间忠实暂存告警与唤起意图，等桌面窗口创建后原子交付
pub struct PendingUiBridge {
    inner: Mutex<Inner>,
}

impl Default for PendingUiBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingUiBridge {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn set_initial_route(&self, route: Option<String>) {
        if let Ok(mut g) = self.inner.lock() {
            if route.is_some() {
                g.initial_route = route;
            }
        }
    }

    pub fn push_external_upload(&self, mut paths: Vec<String>) {
        if let Ok(mut g) = self.inner.lock() {
            g.external_upload_paths.append(&mut paths);
        }
    }

    pub fn set_rejected_notice(&self, notice: PendingRejectedNotice) {
        if let Ok(mut g) = self.inner.lock() {
            g.rejected_notice = Some(notice);
        }
    }

    pub fn set_cookie_alert(&self, mount_id: String, reason: String) {
        if let Ok(mut g) = self.inner.lock() {
            g.cookie_alerts.insert(mount_id, reason);
        }
    }

    pub fn set_source_state(&self, mount_id: String, state: String, reason: String) {
        if let Ok(mut g) = self.inner.lock() {
            if state == "available" || state == "ok" {
                g.source_faults.remove(&mount_id);
            } else {
                g.source_faults
                    .insert(mount_id, PendingSourceFault { state, reason });
            }
        }
    }

    pub fn clear_mount_alerts(&self, mount_id: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.cookie_alerts.remove(mount_id);
            g.source_faults.remove(mount_id);
        }
    }

    /// 检查是否存在需要菜单栏置顶展示的告警摘要
    pub fn first_alert_summary(&self) -> Option<(String, String)> {
        let g = self.inner.lock().ok()?;
        if let Some((mid, reason)) = g.cookie_alerts.iter().next() {
            return Some((mid.clone(), format!("Cookie 需更新：{reason}")));
        }
        if let Some((mid, fault)) = g.source_faults.iter().next() {
            return Some((mid.clone(), format!("云源异常：{0}", fault.reason)));
        }
        None
    }

    /// 判断某类通知在冷却窗口内是否允许再次发送系统通知（防止高频刷屏）
    pub fn allow_notification(&self, key: &str, cooldown: Duration) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        let now = Instant::now();
        if let Some(prev) = g.last_notified.get(key) {
            if now.duration_since(*prev) < cooldown {
                return false;
            }
        }
        g.last_notified.insert(key.to_string(), now);
        true
    }

    /// 前端挂载首帧原子消费待办队列（`external_upload_paths`、`rejected_notice`、`initial_route` 消费即清；
    /// `cookie_alerts` 与 `source_faults` 保留至修复或显式清除）
    pub fn consume_snapshot(&self) -> PendingUiSnapshot {
        let Ok(mut g) = self.inner.lock() else {
            return PendingUiSnapshot::default();
        };
        PendingUiSnapshot {
            initial_route: g.initial_route.take(),
            external_upload_paths: std::mem::take(&mut g.external_upload_paths),
            rejected_notice: g.rejected_notice.take(),
            cookie_alerts: g.cookie_alerts.clone(),
            source_faults: g.source_faults.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_ui_bridge_consumes_ephemeral_and_retains_alerts() {
        let bridge = PendingUiBridge::new();
        bridge.set_initial_route(Some("transfers".to_string()));
        bridge.push_external_upload(vec!["/tmp/a.mkv".to_string()]);
        bridge.set_cookie_alert("m1".to_string(), "401 expired".to_string());

        let first = bridge.consume_snapshot();
        assert_eq!(first.initial_route.as_deref(), Some("transfers"));
        assert_eq!(first.external_upload_paths, vec!["/tmp/a.mkv"]);
        assert_eq!(first.cookie_alerts.get("m1").map(String::as_str), Some("401 expired"));

        let second = bridge.consume_snapshot();
        assert!(second.initial_route.is_none());
        assert!(second.external_upload_paths.is_empty());
        assert!(second.cookie_alerts.contains_key("m1"));

        bridge.clear_mount_alerts("m1");
        assert!(bridge.first_alert_summary().is_none());
    }
}
