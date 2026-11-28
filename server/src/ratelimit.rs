//! Login throttling, shared by the sync port and the web UI.
//!
//! - **Per address, with growing lockouts.** The first [`FREE_FAILURES`] wrong passwords are free;
//!   after that every further failure locks the address out for twice as long as the last one
//!   (1 min, 2 min, 4 min … capped at 1 h). An address's record is forgotten
//!   [`FORGET_AFTER`] after its last failure, or at once on a successful login. Over a day that
//!   leaves an attacker a few dozen guesses per address instead of thousands.
//! - **IPv6 by /64.** One IPv6 host usually controls a whole /64 (often far more), so counting
//!   single addresses would hand it 2⁶⁴ fresh identities. Addresses are grouped by their /64;
//!   IPv4-mapped IPv6 addresses count as the IPv4 address.
//! - **Globally.** If more than [`GLOBAL_MAX_FAILURES`] logins fail within [`GLOBAL_WINDOW`] across
//!   all addresses (a distributed attack), only addresses that logged in successfully during the
//!   last [`KNOWN_GOOD_TTL`] may try, until the failure rate drops again. Your own devices keep
//!   working; the botnet waits.
//! - **Bounded memory.** The tables are capped, so spraying from many addresses can't grow them
//!   without limit.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FREE_FAILURES: u32 = 5;
const BASE_LOCKOUT: Duration = Duration::from_secs(60);
const MAX_LOCKOUT: Duration = Duration::from_secs(3600);
const FORGET_AFTER: Duration = Duration::from_secs(24 * 3600);
const GLOBAL_WINDOW: Duration = Duration::from_secs(60);
const GLOBAL_MAX_FAILURES: usize = 30;
const KNOWN_GOOD_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
const MAX_ENTRIES: usize = 10_000;
const MAX_KNOWN_GOOD: usize = 1_000;

struct Entry {
    failures: u32,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

#[derive(Default)]
struct State {
    per_key: HashMap<IpAddr, Entry>,
    /// Times of recent failures from any address (at most a window's worth is kept).
    recent: VecDeque<Instant>,
    /// Addresses (keys) with a successful login, and when.
    known_good: HashMap<IpAddr, Instant>,
}

pub struct RateLimiter {
    state: Mutex<State>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

/// The identity an address is counted under (see the module docs).
fn key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let s = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

fn lockout_for(failures: u32) -> Option<Duration> {
    let over = failures.checked_sub(FREE_FAILURES)?;
    Some((BASE_LOCKOUT * 2u32.pow(over.min(6))).min(MAX_LOCKOUT))
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `ip` may attempt a login now. Call before doing any password work.
    pub fn check(&self, ip: IpAddr) -> bool {
        self.check_at(ip, Instant::now())
    }

    fn check_at(&self, ip: IpAddr, now: Instant) -> bool {
        let k = key(ip);
        let mut st = self.lock();
        if let Some(e) = st.per_key.get(&k) {
            if e.locked_until.is_some_and(|t| now < t) {
                return false;
            }
        }
        while st
            .recent
            .front()
            .is_some_and(|t| now.duration_since(*t) >= GLOBAL_WINDOW)
        {
            st.recent.pop_front();
        }
        if st.recent.len() >= GLOBAL_MAX_FAILURES {
            return st
                .known_good
                .get(&k)
                .is_some_and(|t| now.duration_since(*t) < KNOWN_GOOD_TTL);
        }
        true
    }

    /// Whether failed logins are currently arriving faster than [`GLOBAL_MAX_FAILURES`] a minute.
    pub fn under_attack(&self) -> bool {
        let now = Instant::now();
        let st = self.lock();
        st.recent
            .iter()
            .filter(|t| now.duration_since(**t) < GLOBAL_WINDOW)
            .count()
            >= GLOBAL_MAX_FAILURES
    }

    pub fn record_failure(&self, ip: IpAddr) {
        self.record_failure_at(ip, Instant::now())
    }

    fn record_failure_at(&self, ip: IpAddr, now: Instant) {
        let k = key(ip);
        let mut st = self.lock();
        if st.per_key.len() >= MAX_ENTRIES {
            // Drop what no longer matters first; under a spray from very many addresses keep only
            // the ones currently locked out.
            st.per_key
                .retain(|_, e| now.duration_since(e.last_failure) < FORGET_AFTER);
            if st.per_key.len() >= MAX_ENTRIES {
                st.per_key
                    .retain(|_, e| e.locked_until.is_some_and(|t| now < t));
            }
            if st.per_key.len() >= MAX_ENTRIES {
                st.per_key.clear();
            }
        }
        let e = st.per_key.entry(k).or_insert(Entry {
            failures: 0,
            last_failure: now,
            locked_until: None,
        });
        if now.duration_since(e.last_failure) >= FORGET_AFTER {
            e.failures = 0;
            e.locked_until = None;
        }
        e.failures = e.failures.saturating_add(1);
        e.last_failure = now;
        if let Some(d) = lockout_for(e.failures) {
            e.locked_until = Some(now + d);
        }
        st.recent.push_back(now);
        while st.recent.len() > GLOBAL_MAX_FAILURES * 2 {
            st.recent.pop_front();
        }
    }

    pub fn record_success(&self, ip: IpAddr) {
        self.record_success_at(ip, Instant::now())
    }

    fn record_success_at(&self, ip: IpAddr, now: Instant) {
        let k = key(ip);
        let mut st = self.lock();
        st.per_key.remove(&k);
        if st.known_good.len() >= MAX_KNOWN_GOOD && !st.known_good.contains_key(&k) {
            st.known_good
                .retain(|_, t| now.duration_since(*t) < KNOWN_GOOD_TTL);
            if st.known_good.len() >= MAX_KNOWN_GOOD {
                // Keep the most recent half.
                let mut v: Vec<_> = st.known_good.drain().collect();
                v.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
                v.truncate(MAX_KNOWN_GOOD / 2);
                st.known_good.extend(v);
            }
        }
        st.known_good.insert(k, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn ip(n: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, n))
    }

    #[test]
    fn allows_until_threshold_then_blocks() {
        let rl = RateLimiter::new();
        let a = ip(1);
        for _ in 0..FREE_FAILURES {
            assert!(rl.check(a));
            rl.record_failure(a);
        }
        assert!(!rl.check(a), "blocked after {FREE_FAILURES} failures");
    }

    #[test]
    fn lockouts_grow_and_are_capped() {
        let rl = RateLimiter::new();
        let a = ip(5);
        let mut now = Instant::now();
        for _ in 0..FREE_FAILURES {
            rl.record_failure_at(a, now);
        }
        // Locked for 1 min, then free for one more try.
        assert!(!rl.check_at(a, now + Duration::from_secs(59)));
        now += Duration::from_secs(61);
        assert!(rl.check_at(a, now));
        rl.record_failure_at(a, now);
        // That one earned 2 min.
        assert!(!rl.check_at(a, now + Duration::from_secs(119)));
        assert!(rl.check_at(a, now + Duration::from_secs(121)));
        assert_eq!(
            lockout_for(FREE_FAILURES + 2),
            Some(Duration::from_secs(240))
        );
        assert_eq!(lockout_for(FREE_FAILURES + 30), Some(MAX_LOCKOUT));
        assert_eq!(lockout_for(FREE_FAILURES - 1), None);
    }

    #[test]
    fn record_is_forgotten_after_a_day() {
        let rl = RateLimiter::new();
        let a = ip(6);
        let now = Instant::now();
        for _ in 0..FREE_FAILURES + 3 {
            rl.record_failure_at(a, now);
        }
        let later = now + FORGET_AFTER + Duration::from_secs(1);
        assert!(rl.check_at(a, later));
        rl.record_failure_at(a, later);
        assert!(rl.check_at(a, later), "counting starts over");
    }

    #[test]
    fn success_clears_failures() {
        let rl = RateLimiter::new();
        let a = ip(2);
        for _ in 0..FREE_FAILURES {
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
        for _ in 0..FREE_FAILURES {
            rl.record_failure(a);
        }
        assert!(!rl.check(a));
        assert!(rl.check(b));
    }

    #[test]
    fn ipv6_counts_per_64_and_mapped_v4_as_v4() {
        let rl = RateLimiter::new();
        let base = |last: u16| IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, last));
        for i in 0..FREE_FAILURES as u16 {
            rl.record_failure(base(i)); // a different address each time …
        }
        assert!(!rl.check(base(999)), "… but the same /64");
        assert!(rl.check(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 3, 0, 0, 0, 1))));

        let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));
        for _ in 0..FREE_FAILURES {
            rl.record_failure(IpAddr::V6(Ipv4Addr::new(192, 0, 2, 7).to_ipv6_mapped()));
        }
        assert!(!rl.check(v4));
    }

    #[test]
    fn distributed_attack_locks_out_strangers_but_not_known_devices() {
        let rl = RateLimiter::new();
        let phone = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9));
        rl.record_success(phone);
        let now = Instant::now();
        for i in 0..GLOBAL_MAX_FAILURES {
            rl.record_failure_at(IpAddr::V4(Ipv4Addr::new(203, 0, 113, i as u8)), now);
        }
        let stranger = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        assert!(!rl.check_at(stranger, now));
        assert!(
            rl.check_at(phone, now),
            "a device that logged in before still may"
        );
        // Once the burst is a minute old, everyone may try again.
        assert!(rl.check_at(stranger, now + GLOBAL_WINDOW));
    }

    #[test]
    fn table_size_is_bounded() {
        let rl = RateLimiter::new();
        for i in 0..(MAX_ENTRIES as u32 + 500) {
            rl.record_failure(IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i)));
        }
        assert!(rl.lock().per_key.len() <= MAX_ENTRIES);
        assert!(rl.lock().recent.len() <= GLOBAL_MAX_FAILURES * 2);
    }
}
