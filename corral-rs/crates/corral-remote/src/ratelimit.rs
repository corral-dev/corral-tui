//! Per-device sliding-window rate limiter matching legacy `corral.remote.ratelimit`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;

use crate::worker::RpcContext;

pub struct SlidingWindowLimiter {
    allow: usize,
    window: Duration,
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl SlidingWindowLimiter {
    pub fn new(allow: usize, window_secs: u64) -> Self {
        Self {
            allow: allow.max(1),
            window: Duration::from_secs(window_secs),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn allow_request(&self, key: &str) -> bool {
        self.allow_request_at(key, Instant::now())
    }

    pub fn allow_request_at(&self, key: &str, now: Instant) -> bool {
        let Ok(mut guard) = self.buckets.lock() else {
            return true;
        };
        if guard.len() > 256 {
            let win = self.window;
            guard.retain(|_, q| {
                q.back()
                    .is_some_and(|&ts| now.saturating_duration_since(ts) < win)
            });
        }
        let bucket = guard.entry(key.to_string()).or_default();
        while let Some(&front) = bucket.front() {
            if now.saturating_duration_since(front) >= self.window {
                bucket.pop_front();
            } else {
                break;
            }
        }
        if bucket.len() >= self.allow {
            return false;
        }
        bucket.push_back(now);
        true
    }
}

fn rate_limit_key(ctx: &RpcContext) -> String {
    if let Some(pk) = ctx.device_pubkey {
        URL_SAFE_NO_PAD.encode(pk)
    } else {
        format!("{:02x?}", ctx.channel_id)
    }
}

pub fn check_rpc_rate_limit(method: &str, params: &Value, ctx: &RpcContext) -> bool {
    static PAIR_MIN: OnceLock<SlidingWindowLimiter> = OnceLock::new();
    static PAIR_HOUR: OnceLock<SlidingWindowLimiter> = OnceLock::new();
    static SESSION_CREATE: OnceLock<SlidingWindowLimiter> = OnceLock::new();
    static INPUT_ACTIONS: OnceLock<SlidingWindowLimiter> = OnceLock::new();
    static TERMINAL_TYPING: OnceLock<SlidingWindowLimiter> = OnceLock::new();
    static PUSH_REGISTER: OnceLock<SlidingWindowLimiter> = OnceLock::new();

    let key = rate_limit_key(ctx);
    match method {
        "pair" => {
            PAIR_MIN
                .get_or_init(|| SlidingWindowLimiter::new(8, 60))
                .allow_request(&key)
                && PAIR_HOUR
                    .get_or_init(|| SlidingWindowLimiter::new(30, 3600))
                    .allow_request(&key)
        }
        "session.new" | "session.copy" | "session.handoff" => SESSION_CREATE
            .get_or_init(|| SlidingWindowLimiter::new(20, 60))
            .allow_request(&key),
        "push.register" => PUSH_REGISTER
            .get_or_init(|| SlidingWindowLimiter::new(10, 60))
            .allow_request(&key),
        "input.keys" => TERMINAL_TYPING
            .get_or_init(|| SlidingWindowLimiter::new(1200, 60))
            .allow_request(&key),
        "terminal.input" => {
            if params.get("passive").and_then(Value::as_bool) == Some(true) {
                return true;
            }
            TERMINAL_TYPING
                .get_or_init(|| SlidingWindowLimiter::new(1200, 60))
                .allow_request(&key)
        }
        "input.text" => {
            let submit = params
                .get("submit")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if submit {
                INPUT_ACTIONS
                    .get_or_init(|| SlidingWindowLimiter::new(120, 60))
                    .allow_request(&key)
            } else {
                TERMINAL_TYPING
                    .get_or_init(|| SlidingWindowLimiter::new(1200, 60))
                    .allow_request(&key)
            }
        }
        "input.question" | "input.image" | "input.file" => INPUT_ACTIONS
            .get_or_init(|| SlidingWindowLimiter::new(120, 60))
            .allow_request(&key),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_allows_up_to_cap_and_recovers_after_window() {
        let limiter = SlidingWindowLimiter::new(3, 10);
        let t0 = Instant::now();
        assert!(limiter.allow_request_at("dev-1", t0));
        assert!(limiter.allow_request_at("dev-1", t0 + Duration::from_secs(1)));
        assert!(limiter.allow_request_at("dev-1", t0 + Duration::from_secs(2)));
        assert!(!limiter.allow_request_at("dev-1", t0 + Duration::from_secs(3)));
        assert!(limiter.allow_request_at("dev-2", t0 + Duration::from_secs(3)));
        assert!(limiter.allow_request_at("dev-1", t0 + Duration::from_secs(10)));
    }
}
