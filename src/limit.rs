//! Per-client token bucket. IPv6 clients are grouped by /64 (one phone usually owns a /64).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Instant;

pub struct Limiter {
    per_sec: f64,
    burst: f64,
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

impl Limiter {
    pub fn new(per_min: u32) -> Self {
        let per_min = per_min.max(1) as f64;
        Limiter { per_sec: per_min / 60.0, burst: per_min, buckets: Mutex::new(HashMap::new()) }
    }

    /// Ok, or the seconds to wait.
    pub fn check(&self, ip: IpAddr) -> Result<(), u64> {
        self.check_at(ip, Instant::now())
    }

    fn check_at(&self, ip: IpAddr, now: Instant) -> Result<(), u64> {
        let key = match ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into()),
            },
            v4 => v4,
        };
        let mut map = self.buckets.lock().unwrap();
        if map.len() > 50_000 {
            // Forget clients whose bucket has refilled.
            let full = self.burst / self.per_sec;
            map.retain(|_, (_, t)| now.duration_since(*t).as_secs_f64() < full);
        }
        let (tokens, last) = map.entry(key).or_insert((self.burst, now));
        *tokens = (*tokens + now.duration_since(*last).as_secs_f64() * self.per_sec).min(self.burst);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - *tokens) / self.per_sec).ceil() as u64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn bucket_refills() {
        let l = Limiter::new(60);
        let t = Instant::now();
        let ip: IpAddr = "1.2.3.4".parse().unwrap();
        for _ in 0..60 {
            assert!(l.check_at(ip, t).is_ok());
        }
        assert_eq!(l.check_at(ip, t), Err(1));
        assert!(l.check_at("5.6.7.8".parse().unwrap(), t).is_ok(), "other clients unaffected");
        assert!(l.check_at(ip, t + Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn ipv6_grouped_by_64() {
        let l = Limiter::new(1);
        let t = Instant::now();
        assert!(l.check_at("2001:db8:1:2::1".parse().unwrap(), t).is_ok());
        assert!(l.check_at("2001:db8:1:2::ffff".parse().unwrap(), t).is_err());
        assert!(l.check_at("2001:db8:1:3::1".parse().unwrap(), t).is_ok());
    }
}
