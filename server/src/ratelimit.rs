use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_FAILURES: u32 = 5;
const WINDOW: Duration = Duration::from_secs(60);

struct Entry {
    failures: u32,
    window_start: Instant,
}

pub struct RateLimiter {
    state: Mutex<HashMap<IpAddr, Entry>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
        }
    }

    /// Returns false if this IP has exceeded the failure threshold within the window.
    pub fn check(&self, ip: IpAddr) -> bool {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(&ip) {
            None => true,
            Some(e) if e.window_start.elapsed() >= WINDOW => {
                map.remove(&ip);
                true
            }
            Some(e) => e.failures < MAX_FAILURES,
        }
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Opportunistically drop entries whose window has expired. Without this, an IP seen once
        // keeps its slot forever (it's only evicted when that same IP is re-checked), so a scan
        // from many source IPs would grow the map unboundedly. This caps it at the number of
        // distinct IPs that failed within the last WINDOW.
        map.retain(|_, e| e.window_start.elapsed() < WINDOW);
        let entry = map.entry(ip).or_insert(Entry {
            failures: 0,
            window_start: Instant::now(),
        });
        if entry.window_start.elapsed() >= WINDOW {
            entry.failures = 0;
            entry.window_start = Instant::now();
        }
        entry.failures += 1;
    }

    pub fn record_success(&self, ip: IpAddr) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(n: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, n))
    }

    #[test]
    fn allows_until_threshold_then_blocks() {
        let rl = RateLimiter::new();
        let a = ip(1);
        for _ in 0..MAX_FAILURES {
            assert!(rl.check(a));
            rl.record_failure(a);
        }
        assert!(
            !rl.check(a),
            "should be blocked after {MAX_FAILURES} failures"
        );
    }

    #[test]
    fn success_clears_failures() {
        let rl = RateLimiter::new();
        let a = ip(2);
        for _ in 0..MAX_FAILURES {
            rl.record_failure(a);
        }
        assert!(!rl.check(a));
        rl.record_success(a);
        assert!(rl.check(a));
    }

    #[test]
    fn ips_are_independent() {
        let rl = RateLimiter::new();
        let (a, b) = (ip(3), ip(4));
        for _ in 0..MAX_FAILURES {
            rl.record_failure(a);
        }
        assert!(!rl.check(a));
        assert!(rl.check(b));
    }

    #[test]
    fn sweep_evicts_expired_entries() {
        let rl = RateLimiter::new();
        // Insert an already-expired entry directly, then trigger the opportunistic sweep.
        rl.state.lock().unwrap().insert(
            ip(9),
            Entry {
                failures: 3,
                window_start: Instant::now() - WINDOW - Duration::from_secs(1),
            },
        );
        rl.record_failure(ip(10));
        let map = rl.state.lock().unwrap();
        assert!(!map.contains_key(&ip(9)), "expired entry should be swept");
        assert!(map.contains_key(&ip(10)));
    }
}
