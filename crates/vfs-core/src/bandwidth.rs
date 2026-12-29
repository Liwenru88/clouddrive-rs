use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_core::Stream;
use tokio::sync::{broadcast, Mutex as AsyncMutex};

use crate::error::{VfsError, VfsResult};
use crate::model::VfsEvent;
use crate::provider::ByteStream;

/// 实时速率滑动统计窗口（1.5s），兼顾响应速度与稳定性
const RATE_WINDOW: Duration = Duration::from_millis(1500);
/// 采样点最小记录间隔（避免多线程高频并发轮询挤满缓冲）
const RATE_SAMPLE_MIN_INTERVAL: Duration = Duration::from_millis(200);
/// 超过该空闲时长未产生新字节时立即归零
const RATE_IDLE_TIMEOUT_MS: u64 = 2500;
/// 最小分母时长，避免刚启动首包出现虚假峰值
const RATE_MIN_ELAPSED_SECS: f64 = 0.5;

/// 全局可热更新字节令牌桶限速器 + 无锁全链路实时速率统计（`limit_kbps == 0` 表示不限速但仍精确计量）
pub struct BandwidthThrottle {
    limit_bytes_per_sec: AtomicU64,
    total_bytes: AtomicU64,
    created_at: Instant,
    /// 最近一次记录字节距 `created_at` 的毫秒数（0 表示尚未有过流量）
    last_record_ms: AtomicU64,
    rate_window: Mutex<RateWindowState>,
    state: AsyncMutex<ThrottleState>,
}

struct RateWindowState {
    samples: VecDeque<(Instant, u64)>,
}

struct ThrottleState {
    tokens: f64,
    last_refill: Instant,
}

impl BandwidthThrottle {
    pub fn new(limit_kbps: u64) -> Arc<Self> {
        let bps = limit_kbps.saturating_mul(1024);
        let now = Instant::now();
        let mut samples = VecDeque::with_capacity(16);
        samples.push_back((now, 0));
        Arc::new(Self {
            limit_bytes_per_sec: AtomicU64::new(bps),
            total_bytes: AtomicU64::new(0),
            created_at: now,
            last_record_ms: AtomicU64::new(0),
            rate_window: Mutex::new(RateWindowState { samples }),
            state: AsyncMutex::new(ThrottleState {
                tokens: bps as f64,
                last_refill: now,
            }),
        })
    }

    /// 热更新限速阈值（KB/s，`0` 表示取消限速）
    pub fn set_limit_kbps(&self, limit_kbps: u64) {
        self.limit_bytes_per_sec
            .store(limit_kbps.saturating_mul(1024), Ordering::Relaxed);
    }

    pub fn limit_kbps(&self) -> u64 {
        self.limit_bytes_per_sec.load(Ordering::Relaxed) / 1024
    }

    /// 累计已通过的字节总数（无锁）
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes.load(Ordering::Relaxed)
    }

    /// 无锁记录字节流量（供限速与不限速路径统一统计真实上下行速率）
    pub fn record_bytes(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.total_bytes.fetch_add(bytes, Ordering::Relaxed);
        let elapsed_ms = self.created_at.elapsed().as_millis() as u64;
        self.last_record_ms
            .store(elapsed_ms.max(1), Ordering::Relaxed);
    }

    /// 计算最近 1.5s 滑动窗口的实时速率（B/s），多调用方并发读取互不干扰，空闲超过 2.5s 自动归零
    pub fn current_speed_bps(&self) -> u64 {
        let last_ms = self.last_record_ms.load(Ordering::Relaxed);
        if last_ms == 0 {
            return 0;
        }
        let now = Instant::now();
        let now_ms = now.duration_since(self.created_at).as_millis() as u64;
        if now_ms.saturating_sub(last_ms) >= RATE_IDLE_TIMEOUT_MS {
            if let Ok(mut win) = self.rate_window.lock() {
                win.samples.clear();
                win.samples
                    .push_back((now, self.total_bytes.load(Ordering::Relaxed)));
            }
            return 0;
        }

        let total = self.total_bytes.load(Ordering::Relaxed);
        let Ok(mut win) = self.rate_window.lock() else {
            return 0;
        };
        let should_push = win
            .samples
            .back()
            .map(|(ts, _)| now.duration_since(*ts) >= RATE_SAMPLE_MIN_INTERVAL)
            .unwrap_or(true);
        if should_push {
            win.samples.push_back((now, total));
        }
        while win.samples.len() >= 2 && now.duration_since(win.samples[1].0) >= RATE_WINDOW {
            win.samples.pop_front();
        }
        while win.samples.len() > 24 {
            win.samples.pop_front();
        }

        let Some(&(base_ts, base_bytes)) = win.samples.front() else {
            return 0;
        };
        let delta = total.saturating_sub(base_bytes);
        if delta == 0 {
            return 0;
        }
        let elapsed_secs = now.duration_since(base_ts).as_secs_f64().max(RATE_MIN_ELAPSED_SECS);
        (delta as f64 / elapsed_secs) as u64
    }

    /// 记录字节并按需限速；`limit_kbps == 0` 时仅做无锁原子计数，零等待零锁竞争
    pub async fn consume(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.record_bytes(bytes);
        let rate = self.limit_bytes_per_sec.load(Ordering::Relaxed);
        if rate == 0 {
            return;
        }
        let wait = {
            let mut st = self.state.lock().await;
            let now = Instant::now();
            let elapsed = now.duration_since(st.last_refill).as_secs_f64();
            let cap = (rate as f64).max(65_536.0);
            st.tokens = (st.tokens + elapsed * rate as f64).min(cap);
            st.last_refill = now;

            let need = bytes as f64;
            if st.tokens >= need {
                st.tokens -= need;
                Duration::ZERO
            } else {
                let deficit = need - st.tokens;
                st.tokens = 0.0;
                Duration::from_secs_f64((deficit / rate as f64).min(5.0))
            }
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    /// 将字节流包装为带实时速率统计与全局限速控制的流（不限速时同样精确计量）
    pub fn wrap_stream(self: &Arc<Self>, inner: ByteStream) -> ByteStream {
        let throttle = Arc::clone(self);
        let stream = futures_util::stream::unfold((inner, throttle), |(mut s, t)| async move {
            use futures_util::StreamExt;
            let item = s.next().await?;
            if let Ok(ref chunk) = item {
                t.consume(chunk.len() as u64).await;
            }
            Some((item, (s, t)))
        });
        Box::pin(stream)
    }
}

/// 空包装流（保留以便零开销扩展）
#[allow(dead_code)]
struct PassthroughStream(ByteStream);

impl Stream for PassthroughStream {
    type Item = VfsResult<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

/// 单个云源的可用性熔断状态
#[derive(Debug, Clone)]
struct MountAvailability {
    consecutive_failures: u32,
    unavailable_until: Option<Instant>,
    half_open_in_flight: bool,
    last_reason: String,
}

impl Default for MountAvailability {
    fn default() -> Self {
        Self {
            consecutive_failures: 0,
            unavailable_until: None,
            half_open_in_flight: false,
            last_reason: String::new(),
        }
    }
}

/// 云源不可用宽限期熔断器：防止 Cookie 失效或上游宕机时访达高频重试触发更严厉风控
pub struct SourceAvailabilityTracker {
    grace_secs: AtomicU64,
    failure_threshold: u32,
    states: Mutex<HashMap<String, MountAvailability>>,
    events: broadcast::Sender<VfsEvent>,
}

impl SourceAvailabilityTracker {
    pub fn new(grace_secs: u64, events: broadcast::Sender<VfsEvent>) -> Arc<Self> {
        Arc::new(Self {
            grace_secs: AtomicU64::new(grace_secs),
            failure_threshold: 5,
            states: Mutex::new(HashMap::new()),
            events,
        })
    }

    pub fn set_grace_secs(&self, secs: u64) {
        self.grace_secs.store(secs, Ordering::Relaxed);
    }

    /// 请求执行前检查是否处于熔断冷却期；冷却期满后放行一次半开探活
    pub fn check_available(&self, mount_id: &str) -> VfsResult<()> {
        let grace = self.grace_secs.load(Ordering::Relaxed);
        if grace == 0 {
            return Ok(());
        }
        let Ok(mut guard) = self.states.lock() else {
            return Ok(());
        };
        let Some(state) = guard.get_mut(mount_id) else {
            return Ok(());
        };
        let Some(until) = state.unavailable_until else {
            return Ok(());
        };
        let now = Instant::now();
        if now < until {
            let remain = until.saturating_duration_since(now).as_secs().max(1);
            return Err(VfsError::RateLimited(format!(
                "存储源 {mount_id} 处于不可用熔断保护期（剩余约 {remain} 秒，上次原因：{}）",
                state.last_reason
            )));
        }
        if !state.half_open_in_flight {
            // 放行单个半开探活请求，其余并发请求短暂快速失败防止惊群
            state.half_open_in_flight = true;
            return Ok(());
        }
        Err(VfsError::RateLimited(format!(
            "存储源 {mount_id} 正在进行恢复探活，请稍候重试"
        )))
    }

    /// 请求成功后恢复健康状态
    pub fn record_success(&self, mount_id: &str) {
        let mut recovered = false;
        if let Ok(mut guard) = self.states.lock() {
            if let Some(state) = guard.get_mut(mount_id) {
                if state.unavailable_until.is_some() || state.consecutive_failures > 0 {
                    recovered = state.unavailable_until.is_some();
                    state.consecutive_failures = 0;
                    state.unavailable_until = None;
                    state.half_open_in_flight = false;
                    state.last_reason.clear();
                }
            }
        }
        if recovered {
            let _ = self.events.send(VfsEvent::SourceStateChanged {
                mount_id: mount_id.to_string(),
                state: "healthy".to_string(),
                reason: "存储源探活成功，已恢复正常访问".to_string(),
            });
        }
    }

    /// 记录上游失败：`AuthExpired` 立即触发熔断，其余上游/限流/网络失败累计达阈值后触发熔断
    pub fn record_failure(&self, mount_id: &str, err: &VfsError) {
        let grace = self.grace_secs.load(Ordering::Relaxed);
        if grace == 0 {
            return;
        }
        let immediate_trip = matches!(err, VfsError::AuthExpired(_));
        let countable = matches!(
            err,
            VfsError::AuthExpired(_) | VfsError::RateLimited(_) | VfsError::Provider(_)
        );
        if !countable {
            return;
        }

        let mut tripped_reason: Option<String> = None;
        if let Ok(mut guard) = self.states.lock() {
            let state = guard.entry(mount_id.to_string()).or_default();
            state.half_open_in_flight = false;
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            state.last_reason = err.to_string();

            if immediate_trip || state.consecutive_failures >= self.failure_threshold {
                let already_open = state.unavailable_until.is_some();
                state.unavailable_until = Some(Instant::now() + Duration::from_secs(grace));
                if !already_open {
                    tripped_reason = Some(state.last_reason.clone());
                }
            }
        }

        if let Some(reason) = tripped_reason {
            let _ = self.events.send(VfsEvent::SourceStateChanged {
                mount_id: mount_id.to_string(),
                state: "unavailable".to_string(),
                reason,
            });
        }
    }

    /// 主动重置某挂载点的熔断状态（例如用户更新了 Cookie 或修改配置）
    pub fn reset_mount(&self, mount_id: &str) {
        if let Ok(mut guard) = self.states.lock() {
            guard.remove(mount_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bandwidth_throttle_limits_rate_accurately() {
        // 设定 200 KB/s，连续消费 400 KB（初始桶满 200 KB，剩余 200 KB 需等待约 1s；改为 1000 KB/s 测短耗）
        let throttle = BandwidthThrottle::new(1000); // 1000 KiB/s
        throttle.consume(1000 * 1024).await; // 耗尽初始桶
        let start = Instant::now();
        throttle.consume(150 * 1024).await; // 需等待约 150ms
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100) && elapsed <= Duration::from_millis(450),
            "限速等待时长不符合预期: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn bandwidth_meter_tracks_unlimited_speed_and_decays_to_zero() {
        let throttle = BandwidthThrottle::new(0);
        assert_eq!(throttle.current_speed_bps(), 0);
        assert_eq!(throttle.total_bytes(), 0);

        // 不限速路径也应准确计量总字节与实时速率
        throttle.consume(1024 * 1024).await;
        assert_eq!(throttle.total_bytes(), 1024 * 1024);
        let spd1 = throttle.current_speed_bps();
        let spd2 = throttle.current_speed_bps();
        assert!(spd1 > 0, "产生流量后实时速率必须大于 0");
        assert_eq!(spd1, spd2, "同采样窗口内多次并发读取应返回一致速率");

        // 通过 wrap_stream 同样计量
        let stream: ByteStream = Box::pin(futures_util::stream::iter(vec![Ok(Bytes::from(vec![
            0u8;
            512 * 1024
        ]))]));
        let mut wrapped = throttle.wrap_stream(stream);
        use futures_util::StreamExt;
        while let Some(item) = wrapped.next().await {
            assert!(item.is_ok());
        }
        assert_eq!(throttle.total_bytes(), 1536 * 1024);

        // 模拟空闲超过 RATE_IDLE_TIMEOUT_MS -> 立即归零
        throttle.last_record_ms.store(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let fake_old = Instant::now() - Duration::from_secs(3);
        let mut t2 = BandwidthThrottle::new(0);
        let _ = &mut t2;
        if let Some(t_mut) = Arc::get_mut(&mut t2) {
            t_mut.created_at = fake_old;
        }
        t2.total_bytes.store(2048, Ordering::Relaxed);
        t2.last_record_ms.store(100, Ordering::Relaxed);
        assert_eq!(t2.current_speed_bps(), 0, "空闲超过 2.5s 后实时速率必须归零");
    }

    #[test]
    fn source_availability_trips_on_auth_or_threshold_and_recovers() {
        let (tx, _rx) = broadcast::channel(8);
        let tracker = SourceAvailabilityTracker::new(10, tx);

        assert!(tracker.check_available("m1").is_ok());
        for _ in 0..4 {
            tracker.record_failure("m1", &VfsError::Provider("timeout".into()));
            assert!(tracker.check_available("m1").is_ok());
        }
        tracker.record_failure("m1", &VfsError::Provider("timeout".into()));
        assert!(matches!(
            tracker.check_available("m1"),
            Err(VfsError::RateLimited(_))
        ));

        tracker.reset_mount("m1");
        assert!(tracker.check_available("m1").is_ok());

        // AuthExpired 立即触发熔断
        tracker.record_failure("m2", &VfsError::AuthExpired("401".into()));
        assert!(matches!(
            tracker.check_available("m2"),
            Err(VfsError::RateLimited(_))
        ));
    }
}
