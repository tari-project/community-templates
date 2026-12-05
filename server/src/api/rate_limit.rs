use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::{to_bytes, Body},
    extract::{ConnectInfo, State},
    http::{Method, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use tokio::sync::Semaphore;

use crate::error::AppError;

const MAX_TRACKED_KEYS: usize = 10_000;
const BUCKET_IDLE_TTL: Duration = Duration::from_secs(15 * 60);
const FAILURE_WINDOW: Duration = Duration::from_secs(15 * 60);
const FAILURE_BACKOFF_THRESHOLD: u32 = 5;
const MAX_BACKOFF_SECS: u64 = 300;
const MAX_LOGIN_BODY_BYTES: usize = 4096;
const MAX_LOGIN_PASSWORD_BYTES: usize = 1024;
const MAX_CONCURRENT_LOGINS: usize = 4;

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

pub struct IpRateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    buckets: Mutex<HashMap<IpAddr, TokenBucket>>,
}

impl IpRateLimiter {
    pub fn new(capacity: f64, refill_per_sec: f64) -> Self {
        Self {
            capacity,
            refill_per_sec,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_at(&self, ip: IpAddr, now: Instant) -> Result<(), u64> {
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if !buckets.contains_key(&ip) && buckets.len() >= MAX_TRACKED_KEYS {
            buckets.retain(|_, b| now.saturating_duration_since(b.last_refill) < BUCKET_IDLE_TTL);
            if buckets.len() >= MAX_TRACKED_KEYS {
                if let Some((&oldest_ip, _)) = buckets.iter().min_by_key(|(_, b)| b.last_refill) {
                    buckets.remove(&oldest_ip);
                }
            }
        }

        let entry = buckets.entry(ip).or_insert(TokenBucket {
            tokens: self.capacity,
            last_refill: now,
        });

        let elapsed = now
            .saturating_duration_since(entry.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            entry.tokens = (entry.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            entry.last_refill = now;
        }

        if entry.tokens >= 1.0 {
            entry.tokens -= 1.0;
            Ok(())
        } else {
            let deficit = 1.0 - entry.tokens;
            let wait_secs = (deficit / self.refill_per_sec).ceil().max(1.0) as u64;
            Err(wait_secs)
        }
    }
}

#[derive(Debug, Clone)]
struct FailureRecord {
    failures: u32,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

pub struct UsernameBackoffTracker {
    records: Mutex<HashMap<String, FailureRecord>>,
}

impl UsernameBackoffTracker {
    pub fn new() -> Self {
        Self {
            records: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_allowed_at(&self, username: &str, now: Instant) -> Result<(), u64> {
        let key = normalize_username(username);
        if key.is_empty() {
            return Ok(());
        }

        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(rec) = records.get_mut(&key) {
            if now.saturating_duration_since(rec.last_failure) >= FAILURE_WINDOW {
                records.remove(&key);
                return Ok(());
            }
            if let Some(until) = rec.locked_until {
                if until > now {
                    let rem = until.saturating_duration_since(now);
                    let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
                    return Err(secs.max(1));
                }
            }
        }
        Ok(())
    }

    pub fn record_failure_at(&self, username: &str, now: Instant) {
        let key = normalize_username(username);
        if key.is_empty() {
            return;
        }

        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if !records.contains_key(&key) && records.len() >= MAX_TRACKED_KEYS {
            records.retain(|_, r| now.saturating_duration_since(r.last_failure) < FAILURE_WINDOW);
            if records.len() >= MAX_TRACKED_KEYS {
                if let Some(oldest_key) = records
                    .iter()
                    .min_by_key(|(_, r)| r.last_failure)
                    .map(|(k, _)| k.clone())
                {
                    records.remove(&oldest_key);
                }
            }
        }

        let rec = records.entry(key).or_insert(FailureRecord {
            failures: 0,
            last_failure: now,
            locked_until: None,
        });

        if now.saturating_duration_since(rec.last_failure) >= FAILURE_WINDOW {
            rec.failures = 0;
            rec.locked_until = None;
        }

        rec.failures = rec.failures.saturating_add(1);
        rec.last_failure = now;

        if rec.failures >= FAILURE_BACKOFF_THRESHOLD {
            let exp = (rec.failures - FAILURE_BACKOFF_THRESHOLD).min(16);
            let backoff_secs = (1u64 << exp).min(MAX_BACKOFF_SECS);
            rec.locked_until = Some(now + Duration::from_secs(backoff_secs));
        }
    }

    pub fn clear_failures(&self, username: &str) {
        let key = normalize_username(username);
        if key.is_empty() {
            return;
        }
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        records.remove(&key);
    }
}

fn normalize_username(username: &str) -> String {
    let trimmed = username.trim();
    if trimmed.len() > 256 {
        trimmed[..trimmed.floor_char_boundary(256)].to_string()
    } else {
        trimmed.to_string()
    }
}

pub struct LoginRateLimitState {
    per_ip: IpRateLimiter,
    global: IpRateLimiter,
    username_backoff: UsernameBackoffTracker,
    argon2_concurrency: Semaphore,
}

impl Default for LoginRateLimitState {
    fn default() -> Self {
        Self::new()
    }
}

impl LoginRateLimitState {
    pub fn new() -> Self {
        Self {
            // 10 login attempts burst per IP, refilling at 10 attempts / minute
            per_ip: IpRateLimiter::new(10.0, 10.0 / 60.0),
            // Global ceiling defending Argon2 CPU even if X-Forwarded-For is spoofed on an unproxied socket
            global: IpRateLimiter::new(60.0, 2.0),
            username_backoff: UsernameBackoffTracker::new(),
            argon2_concurrency: Semaphore::new(MAX_CONCURRENT_LOGINS),
        }
    }
}

#[derive(Deserialize)]
struct LoginBodyProbe {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

pub fn extract_client_ip<B>(req: &Request<B>) -> IpAddr {
    // If direct socket peer info is present and non-loopback, never trust proxy headers from remote clients.
    if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        let ip = peer.ip();
        if !ip.is_loopback() {
            return ip;
        }
    }

    if let Some(real_ip) = req
        .headers()
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
    {
        return real_ip;
    }

    if let Some(xff) = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
    {
        for part in xff.split(',') {
            if let Ok(ip) = part.trim().parse::<IpAddr>() {
                return ip;
            }
        }
    }

    if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        return peer.ip();
    }

    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

pub async fn login_rate_limit_middleware(
    State(limiter): State<Arc<LoginRateLimitState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if req.method() != Method::POST || !req.uri().path().ends_with("/login") {
        return next.run(req).await;
    }

    let now = Instant::now();
    let client_ip = extract_client_ip(&req);

    if let Err(retry_after) = limiter.per_ip.check_at(client_ip, now) {
        return AppError::too_many_requests_response(
            "Too many login attempts from this IP; please retry later",
            retry_after,
        );
    }

    let sentinel_ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    if let Err(retry_after) = limiter.global.check_at(sentinel_ip, now) {
        return AppError::too_many_requests_response(
            "Authentication service is temporarily busy; please retry later",
            retry_after,
        );
    }

    let (parts, body) = req.into_parts();
    let body_bytes = match to_bytes(body, MAX_LOGIN_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return AppError::payload_too_large("Login request body exceeds maximum size")
                .into_response();
        }
    };

    let parsed_probe = serde_json::from_slice::<LoginBodyProbe>(&body_bytes).ok();
    if let Some(ref probe) = parsed_probe {
        if let Some(ref pw) = probe.password {
            if pw.len() > MAX_LOGIN_PASSWORD_BYTES {
                return AppError::payload_too_large("Password exceeds maximum length")
                    .into_response();
            }
        }
        if let Some(ref username) = probe.username {
            if let Err(retry_after) = limiter.username_backoff.check_allowed_at(username, now) {
                return AppError::too_many_requests_response(
                    "Too many failed login attempts for this account; please retry later",
                    retry_after,
                );
            }
        }
    }

    let _permit = match limiter.argon2_concurrency.acquire().await {
        Ok(permit) => permit,
        Err(_) => return AppError::internal("Authentication limiter closed").into_response(),
    };

    let rebuilt_req = Request::from_parts(parts, Body::from(body_bytes));
    let resp = next.run(rebuilt_req).await;

    if let Some(username) = parsed_probe.and_then(|p| p.username) {
        match resp.status() {
            StatusCode::OK => limiter.username_backoff.clear_failures(&username),
            StatusCode::UNAUTHORIZED => limiter
                .username_backoff
                .record_failure_at(&username, Instant::now()),
            _ => {}
        }
    }

    resp
}

pub async fn ip_rate_limit_middleware(
    State(limiter): State<Arc<IpRateLimiter>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let client_ip = extract_client_ip(&req);
    if let Err(retry_after) = limiter.check_at(client_ip, Instant::now()) {
        return AppError::too_many_requests_response(
            "Rate limit exceeded; please retry later",
            retry_after,
        );
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_bucket_refills_and_caps_tracked_ips() {
        let limiter = IpRateLimiter::new(2.0, 1.0);
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5));

        assert_eq!(limiter.check_at(ip, t0), Ok(()));
        assert_eq!(limiter.check_at(ip, t0), Ok(()));
        assert_eq!(limiter.check_at(ip, t0), Err(1));

        // After 1 second, 1 token refills
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(limiter.check_at(ip, t1), Ok(()));
        assert_eq!(limiter.check_at(ip, t1), Err(1));

        // Exceeding MAX_TRACKED_KEYS evicts boundedly without growing past cap
        for i in 0..(MAX_TRACKED_KEYS + 64) {
            let oct2 = ((i >> 16) & 0xff) as u8;
            let oct3 = ((i >> 8) & 0xff) as u8;
            let oct4 = (i & 0xff) as u8;
            let addr = IpAddr::V4(Ipv4Addr::new(10, oct2, oct3, oct4));
            let _ = limiter.check_at(addr, t1);
        }
        assert!(limiter.buckets.lock().expect("lock").len() <= MAX_TRACKED_KEYS);
    }

    #[test]
    fn username_backoff_scales_exponentially_and_clears_on_success() {
        let tracker = UsernameBackoffTracker::new();
        let t0 = Instant::now();

        // First 4 failures do not lock out the username
        for _ in 0..4 {
            tracker.record_failure_at("alice", t0);
            assert_eq!(tracker.check_allowed_at("alice", t0), Ok(()));
        }

        // 5th failure imposes 1s backoff; 6th imposes 2s; 7th imposes 4s
        tracker.record_failure_at("alice", t0);
        assert_eq!(tracker.check_allowed_at("alice", t0), Err(1));

        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(tracker.check_allowed_at("alice", t1), Ok(()));
        tracker.record_failure_at("alice", t1);
        assert_eq!(tracker.check_allowed_at("alice", t1), Err(2));

        let t2 = t1 + Duration::from_secs(2);
        tracker.record_failure_at("alice", t2);
        assert_eq!(tracker.check_allowed_at("alice", t2), Err(4));

        // Successful login clears accumulated backoff state immediately
        tracker.clear_failures("alice");
        assert_eq!(tracker.check_allowed_at("alice", t2), Ok(()));
    }

    #[test]
    fn non_loopback_connect_info_ignores_spoofed_forwarded_headers() {
        let remote_peer: SocketAddr = "198.51.100.99:54321".parse().expect("socket addr");
        let mut req = Request::builder()
            .header("X-Forwarded-For", "203.0.113.1")
            .header("X-Real-IP", "203.0.113.2")
            .body(())
            .expect("build request");
        req.extensions_mut().insert(ConnectInfo(remote_peer));

        assert_eq!(extract_client_ip(&req), remote_peer.ip());
    }
}
