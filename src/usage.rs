//! Process-wide snapshot of the ChatGPT subscription usage data that Codex
//! returns out of band: the `x-codex-*` response headers on every upstream
//! HTTP response and WebSocket handshake (5-hour and 7-day used percent,
//! reset times, plan type, credits) and the `codex.rate_limits` WebSocket
//! event. `GET /usage` serves the latest snapshot so an external monitor can
//! read the plan's meter without spending any of it.
//!
//! GuruCloudAI patch (carried on the slalter/claude-code-proxy fork since
//! v0.0.13-gurucloud.1; ported to the Rust rewrite as v0.1.43-gurucloud.1).

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

const HEADER_PREFIX: &str = "x-codex-";

#[derive(Debug, Clone, Default)]
struct UsageSnapshot {
    headers: BTreeMap<String, String>,
    headers_captured_at: Option<String>,
    headers_source: Option<String>,
    rate_limits: Option<serde_json::Value>,
    rate_limits_captured_at: Option<String>,
}

fn store() -> &'static Mutex<UsageSnapshot> {
    static STORE: OnceLock<Mutex<UsageSnapshot>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(UsageSnapshot::default()))
}

fn now_iso() -> String {
    jiff::Timestamp::now().to_string()
}

fn record_pairs<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>, source: &str) {
    let captured: BTreeMap<String, String> = pairs
        .filter_map(|(key, value)| {
            let key = key.to_ascii_lowercase();
            key.starts_with(HEADER_PREFIX)
                .then(|| (key, value.to_string()))
        })
        .collect();
    if captured.is_empty() {
        return;
    }
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    guard.headers = captured;
    guard.headers_captured_at = Some(now_iso());
    guard.headers_source = Some(source.to_string());
}

/// Record the `x-codex-*` headers of an upstream response (HTTP or WebSocket
/// handshake). Responses without any such header leave the snapshot as is.
pub fn record_header_map(headers: &http::HeaderMap, source: &str) {
    record_pairs(
        headers
            .iter()
            .map(|(key, value)| (key.as_str(), value.to_str().unwrap_or(""))),
        source,
    );
}

/// Same as [`record_header_map`] for already-collected `(name, value)` pairs.
pub fn record_header_pairs(headers: &[(String, String)], source: &str) {
    record_pairs(
        headers
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
        source,
    );
}

/// Record a `codex.rate_limits` WebSocket event; any other event is ignored.
pub fn record_event(payload: &serde_json::Value) {
    if payload.get("type").and_then(|v| v.as_str()) != Some("codex.rate_limits") {
        return;
    }
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    guard.rate_limits = Some(payload.clone());
    guard.rate_limits_captured_at = Some(now_iso());
}

/// The payload served by `GET /usage`.
///
/// Shape (compatible with the v0.0.13-gurucloud.3 consumer): `codex.headers`
/// is the flat lower-cased `x-codex-*` map, `codex.captured_at` its capture
/// time, `codex.rate_limits` the last `codex.rate_limits` event (or null).
pub fn snapshot_json() -> serde_json::Value {
    let guard = store().lock().unwrap_or_else(|e| e.into_inner());
    serde_json::json!({
        "codex": {
            "headers": guard.headers,
            "captured_at": guard.headers_captured_at,
            "source": guard.headers_source,
            "rate_limits": guard.rate_limits,
            "rate_limits_captured_at": guard.rate_limits_captured_at,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as TestMutex;

    // The store is process-global; serialise the tests that mutate it.
    static SERIAL: TestMutex<()> = TestMutex::new(());

    fn reset() {
        *store().lock().unwrap() = UsageSnapshot::default();
    }

    #[test]
    fn records_only_x_codex_headers_lowercased() {
        let _g = SERIAL.lock().unwrap();
        reset();
        let mut headers = http::HeaderMap::new();
        headers.insert("X-Codex-Primary-Used-Percent", "42".parse().unwrap());
        headers.insert("x-codex-plan-type", "pro".parse().unwrap());
        headers.insert("content-type", "text/event-stream".parse().unwrap());
        record_header_map(&headers, "http");
        let snap = snapshot_json();
        assert_eq!(snap["codex"]["headers"]["x-codex-primary-used-percent"], "42");
        assert_eq!(snap["codex"]["headers"]["x-codex-plan-type"], "pro");
        assert!(snap["codex"]["headers"].get("content-type").is_none());
        assert_eq!(snap["codex"]["source"], "http");
        assert!(snap["codex"]["captured_at"].is_string());
    }

    #[test]
    fn responses_without_codex_headers_keep_the_last_snapshot() {
        let _g = SERIAL.lock().unwrap();
        reset();
        record_header_pairs(
            &[("x-codex-secondary-used-percent".into(), "7".into())],
            "websocket_handshake",
        );
        let mut plain = http::HeaderMap::new();
        plain.insert("content-type", "application/json".parse().unwrap());
        record_header_map(&plain, "http");
        let snap = snapshot_json();
        assert_eq!(snap["codex"]["headers"]["x-codex-secondary-used-percent"], "7");
        assert_eq!(snap["codex"]["source"], "websocket_handshake");
    }

    #[test]
    fn rate_limits_event_is_stored_and_others_ignored() {
        let _g = SERIAL.lock().unwrap();
        reset();
        record_event(&serde_json::json!({"type": "response.output_text.delta"}));
        assert!(snapshot_json()["codex"]["rate_limits"].is_null());
        let event = serde_json::json!({"type": "codex.rate_limits", "rate_limits": {"allowed": true}});
        record_event(&event);
        let snap = snapshot_json();
        assert_eq!(snap["codex"]["rate_limits"], event);
        assert!(snap["codex"]["rate_limits_captured_at"].is_string());
    }

    #[test]
    fn empty_snapshot_shape() {
        let _g = SERIAL.lock().unwrap();
        reset();
        let snap = snapshot_json();
        assert_eq!(snap["codex"]["headers"], serde_json::json!({}));
        assert!(snap["codex"]["captured_at"].is_null());
        assert!(snap["codex"]["rate_limits"].is_null());
    }
}
