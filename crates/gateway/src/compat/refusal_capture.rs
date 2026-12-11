//! Saves the upstream request body of an Anthropic turn that ended in
//! `stop_reason: "refusal"`.
//!
//! A refusal is decided upstream from the request content, and the request log
//! keeps only sizes and token counts, so without the body there is no way to
//! tell which part of a long conversation was flagged or whether the verdict is
//! a false positive. The body is the exact bytes sent upstream (after every
//! gateway translation), so it also shows whether the gateway's own rewriting
//! contributed.
//!
//! Captures live in `<auth-dir>/logs/refusals/`, are written `0600`, and are
//! capped at [`MAX_CAPTURES`] files, oldest removed first. Capture is skipped
//! when file logging is off.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use serde_json::{json, Value};

use super::UpstreamStream;

/// Most capture files kept; the oldest are removed past this.
pub const MAX_CAPTURES: usize = 50;

/// Anthropic emits compact JSON, so the stop reason appears verbatim.
const MARKER: &[u8] = br#""stop_reason":"refusal""#;

#[derive(Clone)]
pub struct RefusalCapture {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    account: String,
    model: String,
    body: Bytes,
    written: AtomicBool,
}

impl RefusalCapture {
    pub fn new(dir: PathBuf, account: String, model: String, body: Bytes) -> Self {
        Self {
            inner: Arc::new(Inner {
                dir,
                account,
                model,
                body,
                written: AtomicBool::new(false),
            }),
        }
    }

    /// Wraps an upstream SSE stream (whose already-read head is `first`) so a
    /// refusal anywhere in it triggers one capture. Bytes pass through
    /// unchanged.
    pub fn tap(&self, first: &Bytes, stream: UpstreamStream) -> UpstreamStream {
        let mut carry: Vec<u8> = Vec::new();
        if self.scan(&mut carry, first) {
            // The held head carries the whole refusal frame, so its reason can
            // be kept; a refusal later in the stream is captured without it.
            self.record(stop_details_in(first));
            return stream;
        }
        let capture = self.clone();
        Box::pin(stream.map(move |item| {
            if let Ok(chunk) = &item {
                if !capture.inner.written.load(Ordering::Relaxed) {
                    capture.scan(&mut carry, chunk);
                }
            }
            item
        }))
    }

    /// Captures when a buffered (non-streaming) Messages reply is a refusal.
    pub fn check_json(&self, value: &Value) {
        if value["stop_reason"] == "refusal" {
            self.record(super::refusal_stop_details(value));
        }
    }

    /// Scans `chunk` together with the tail of the previous one, so a marker
    /// split across chunk boundaries is still found. Returns whether it hit.
    fn scan(&self, carry: &mut Vec<u8>, chunk: &[u8]) -> bool {
        carry.extend_from_slice(chunk);
        let hit = carry.windows(MARKER.len()).any(|w| w == MARKER);
        if hit {
            self.record(None);
        }
        let keep = MARKER.len().saturating_sub(1).min(carry.len());
        carry.drain(..carry.len() - keep);
        hit
    }

    /// Saves the request once, with the upstream `stop_details` (category and
    /// explanation) when known. Later calls are no-ops.
    pub fn record(&self, stop_details: Option<Value>) {
        if self.inner.written.swap(true, Ordering::Relaxed) {
            return;
        }
        let inner = self.inner.clone();
        let job = move || {
            if let Err(err) = write_capture(&inner, stop_details.as_ref()) {
                tracing::warn!(error = %err, "failed to save refusal capture");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(job);
            }
            Err(_) => job(),
        }
    }
}

fn write_capture(inner: &Inner, stop_details: Option<&Value>) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(&inner.dir)?;
    let now = chrono_like_stamp();
    let safe_account: String = inner
        .account
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = inner.dir.join(format!(
        "{now}-{safe_account}-{}.json",
        uuid::Uuid::new_v4().simple()
    ));
    let body: Value = serde_json::from_slice(&inner.body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&inner.body).into_owned()));
    let record = json!({
        "captured_at": now,
        "account": inner.account,
        "model": inner.model,
        "stop_details": stop_details,
        "body_bytes": inner.body.len(),
        "request": body,
    });
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(serde_json::to_string(&record)?.as_bytes())?;
    let stop_details = stop_details.map(Value::to_string).unwrap_or_default();
    tracing::warn!(path = %path.display(), account = %inner.account, model = %inner.model, stop_details = %stop_details, "saved refusal capture");
    prune(&inner.dir)
}

/// The `stop_details` of the refusal frame among the complete SSE frames in
/// `buf`, if one is there and carries them.
fn stop_details_in(buf: &[u8]) -> Option<Value> {
    String::from_utf8_lossy(buf)
        .replace("\r\n", "\n")
        .split("\n\n")
        .filter_map(|frame| {
            let data: String = frame
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect();
            serde_json::from_str::<Value>(&data).ok()
        })
        .find(|value| value["delta"]["stop_reason"] == "refusal")
        .and_then(|value| super::refusal_stop_details(&value))
}

/// UTC `YYYYMMDDTHHMMSSZ`, sortable so pruning can go by name.
fn chrono_like_stamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

fn prune(dir: &std::path::Path) -> std::io::Result<()> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    if names.len() <= MAX_CAPTURES {
        return Ok(());
    }
    names.sort();
    for old in &names[..names.len() - MAX_CAPTURES] {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("refusal-capture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn files(dir: &std::path::Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|r| r.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    }

    async fn settle() {
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_refusal_split_across_chunks_is_captured_once() {
        let dir = temp_dir();
        let capture = RefusalCapture::new(
            dir.clone(),
            "claude-a@b.c".into(),
            "claude-x".into(),
            Bytes::from_static(br#"{"messages":[{"role":"user","content":"hi"}]}"#),
        );
        let chunks: Vec<reqwest::Result<Bytes>> = vec![
            Ok(Bytes::from_static(
                br#"data: {"type":"message_delta","delta":{"stop_re"#,
            )),
            Ok(Bytes::from_static(br#"ason":"refusal"},"usage":{}}"#)),
            Ok(Bytes::from_static(br#"data: {"stop_reason":"refusal"}"#)),
        ];
        let first = Bytes::from_static(b"data: {\"type\":\"message_start\"}\n\n");
        let out: Vec<_> = capture
            .tap(&first, Box::pin(futures::stream::iter(chunks)))
            .collect()
            .await;
        assert_eq!(out.len(), 3, "bytes must pass through unchanged");
        settle().await;
        let written = files(&dir);
        assert_eq!(written.len(), 1, "{written:?}");
        let record: Value = serde_json::from_slice(&std::fs::read(&written[0]).unwrap()).unwrap();
        assert_eq!(record["model"], "claude-x");
        assert_eq!(record["request"]["messages"][0]["content"], "hi");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&written[0]).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(written[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("claude-a_b_c"));
    }

    #[tokio::test]
    async fn a_normal_turn_is_not_captured() {
        let dir = temp_dir();
        let capture = RefusalCapture::new(dir.clone(), "a".into(), "m".into(), Bytes::new());
        let first = Bytes::from_static(br#"data: {"delta":{"stop_reason":"end_turn"}}"#);
        let _: Vec<_> = capture
            .tap(&first, Box::pin(futures::stream::empty()))
            .collect()
            .await;
        capture.check_json(&json!({"stop_reason":"end_turn"}));
        settle().await;
        assert!(files(&dir).is_empty());
    }

    #[tokio::test]
    async fn buffered_refusal_is_captured_and_pruned_to_cap() {
        let dir = temp_dir();
        for i in 0..MAX_CAPTURES + 3 {
            std::fs::write(dir.join(format!("00000000T0000{i:02}Z-old.json")), "{}").unwrap();
        }
        let capture = RefusalCapture::new(dir.clone(), "a".into(), "m".into(), Bytes::from("x"));
        capture.check_json(&json!({"stop_reason":"refusal"}));
        settle().await;
        let written = files(&dir);
        assert_eq!(written.len(), MAX_CAPTURES);
        assert!(!dir.join("00000000T000000Z-old.json").exists());
    }

    #[test]
    fn stamp_is_sortable_utc() {
        let stamp = chrono_like_stamp();
        assert_eq!(stamp.len(), 16, "{stamp}");
        assert!(stamp.ends_with('Z') && stamp.as_bytes()[8] == b'T');
    }
}
