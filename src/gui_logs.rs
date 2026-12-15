//! Port of the Go `gui_logs.go` behaviour: a bounded in-memory log buffer
//! backing the dashboard console (`GET /api/logs`), plus a
//! `tracing-subscriber` writer so formatted application logs land in the
//! same buffer.
//!
//! The Go version hooked the stdlib logger with
//! `log.SetOutput(io.MultiWriter(guiRuntimeLogs, output))`. The Rust
//! equivalent is the [`MakeWriter`] implementation on [`GuiLogBuffer`]:
//! the lead wires it into the tracing subscriber, e.g.
//! `tracing_subscriber::fmt().with_writer(crate::gui_logs::writer_factory)`
//! (terminal output is configured separately by that subscriber), or
//! `.with_writer(crate::gui_logs::runtime_logs().clone())`-style usage with
//! an owned buffer via `fmt::Layer::default().with_writer(buffer)`.
//!
//! Wire semantics mirror the Go `guiLogBuffer.Write`:
//! * ANSI colour sequences are stripped.
//! * `\r\n` is normalised to `\n`.
//! * empty lines are skipped, every other line becomes one entry.
//! * sequence numbers start at 1 and only ever increase.
//! * at most [`GUI_LOG_CAPACITY`] entries are retained (oldest dropped).
//!
//! One deliberate extension over the Go writer: bytes arriving through the
//! tracing writer in several small `write` calls (the `fmt` layer formats
//! an event as many fragments) are accumulated in a pending line and only
//! committed when the line is terminated, flushed, or the per-event writer
//! guard is dropped. Direct [`GuiLogBuffer::write_bytes`] calls keep the
//! Go semantics exactly (a trailing partial line is committed at once).

use std::collections::VecDeque;
use std::io;
use std::sync::LazyLock;

use axum::extract::RawQuery;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use parking_lot::RwLock;
use regex::Regex;
use serde::Serialize;
use tracing_subscriber::fmt::writer::MakeWriter;

/// Maximum number of log entries retained for the dashboard console.
/// Mirrors `guiLogCapacity` in the Go source.
pub const GUI_LOG_CAPACITY: usize = 1000;

static ANSI_SEQUENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("\u{1b}\\[[0-?]*[ -/]*[@-~]").expect("valid ANSI regex"));

/// One retained log line. Serialised exactly like the Go `guiLogEntry`:
/// `{"seq": <uint64>, "text": "..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuiLogEntry {
    #[serde(rename = "seq")]
    pub sequence: u64,
    pub text: String,
}

struct Inner {
    next: u64,
    entries: VecDeque<GuiLogEntry>,
}

/// Bounded, thread-safe ring of recent log lines. Cheap to share by
/// reference; the process-wide instance is [`runtime_logs`].
pub struct GuiLogBuffer {
    inner: RwLock<Inner>,
}

impl Default for GuiLogBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl GuiLogBuffer {
    pub fn new() -> Self {
        GuiLogBuffer {
            inner: RwLock::new(Inner {
                next: 0,
                entries: VecDeque::new(),
            }),
        }
    }

    /// Go-faithful write: every complete line in `content` becomes an
    /// entry, and a trailing partial line is committed immediately.
    /// Returns the number of input bytes consumed (always `content.len()`,
    /// like the Go writer).
    pub fn write_bytes(&self, content: &[u8]) -> usize {
        self.ingest(content);
        content.len()
    }

    /// Tracing-writer path for raw fragments. The per-event
    /// [`GuiLogWriter`] owns its pending line (BUGFIX(review #15): a
    /// single shared pending line let concurrent events interleave
    /// fragments); this direct entry point treats the input as complete.
    pub fn write_partial(&self, content: &[u8]) {
        self.ingest(content);
    }

    fn ingest(&self, content: &[u8]) {
        let raw = String::from_utf8_lossy(content);
        let plain = ANSI_SEQUENCE.replace_all(&raw, "");
        let plain = plain.replace("\r\n", "\n");

        let mut inner = self.inner.write();
        let mut pending = plain;
        loop {
            let Some(pos) = pending.find('\n') else {
                break;
            };
            // `pos` indexes the ASCII '\n', so `..pos` is a char boundary.
            let line: String = pending.drain(..pos).collect();
            // Drop the newline itself; push_line handles a trailing '\r'.
            let _ = pending.drain(..1);
            push_line(&mut inner, &line);
        }
        if !pending.is_empty() {
            push_line(&mut inner, &pending);
        }
    }

    /// Entries with `sequence > since`, plus the current next sequence
    /// (the cursor the next poll should send back). Mirrors Go `after`.
    ///
    /// A cursor beyond `next` can only come from an earlier process: the
    /// sequence counter restarts at 0 on restart, so the first fresh batch
    /// would otherwise be hidden forever behind the stale cursor. In that
    /// case replay every retained entry and hand back the current `next`.
    /// In-range cursors (including `since == next`) and an empty buffer keep
    /// the Go behaviour exactly.
    pub fn after(&self, sequence: u64) -> (Vec<GuiLogEntry>, u64) {
        let inner = self.inner.read();
        let cursor_ahead = sequence > inner.next;
        let entries = inner
            .entries
            .iter()
            .filter(|entry| cursor_ahead || entry.sequence > sequence)
            .cloned()
            .collect();
        (entries, inner.next)
    }

    /// Number of entries currently retained.
    pub fn entry_count(&self) -> usize {
        self.inner.read().entries.len()
    }
}

fn push_line(inner: &mut Inner, line: &str) {
    let line = match line.strip_suffix('\r') {
        Some(stripped) => stripped,
        None => line,
    };
    if line.is_empty() {
        return;
    }
    inner.next += 1;
    inner.entries.push_back(GuiLogEntry {
        sequence: inner.next,
        text: line.to_string(),
    });
    while inner.entries.len() > GUI_LOG_CAPACITY {
        inner.entries.pop_front();
    }
}

impl io::Write for GuiLogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(self.write_bytes(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Per-event writer handed out by the [`MakeWriter`] implementation.
/// Each writer owns its pending line (BUGFIX(review #15): a single shared
/// pending line let concurrent tracing events interleave fragments) and
/// commits it when flushed or dropped, so one tracing event becomes one
/// console entry even though the `fmt` layer writes it in pieces.
pub struct GuiLogWriter<'a> {
    buffer: &'a GuiLogBuffer,
    pending: String,
}

impl<'a> GuiLogWriter<'a> {
    pub fn new(buffer: &'a GuiLogBuffer) -> Self {
        GuiLogWriter {
            buffer,
            pending: String::new(),
        }
    }
}

impl io::Write for GuiLogWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.push_str(&String::from_utf8_lossy(buf));
        while let Some(pos) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=pos).collect();
            self.buffer.write_bytes(line.as_bytes());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.buffer.write_bytes(line.as_bytes());
        }
        Ok(())
    }
}

impl Drop for GuiLogWriter<'_> {
    fn drop(&mut self) {
        let _ = io::Write::flush(self);
    }
}

impl<'a> MakeWriter<'a> for GuiLogBuffer {
    type Writer = GuiLogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        GuiLogWriter::new(self)
    }
}

static RUNTIME_LOGS: LazyLock<GuiLogBuffer> = LazyLock::new(GuiLogBuffer::new);

/// Process-wide log buffer serving the dashboard console.
/// Mirrors the Go `guiRuntimeLogs` global.
pub fn runtime_logs() -> &'static GuiLogBuffer {
    &RUNTIME_LOGS
}

/// Retained for parity with the Go `initGUILogCapture`: returns the
/// shared buffer the tracing subscriber should write into (via
/// [`writer_factory`] or the [`MakeWriter`] impl). Terminal/file output
/// is the subscriber's own writer configuration in Rust, so there is no
/// second output to tee into here.
pub fn init_gui_log_capture() -> &'static GuiLogBuffer {
    runtime_logs()
}

/// `Fn() -> Write` factory for `tracing_subscriber`'s `with_writer`:
/// `fmt().with_writer(crate::gui_logs::writer_factory)`.
pub fn writer_factory() -> GuiLogWriter<'static> {
    GuiLogWriter::new(runtime_logs())
}

#[derive(Debug, Serialize)]
struct LogsResponse {
    entries: Vec<GuiLogEntry>,
    next: u64,
}

/// `GET /api/logs?since=<seq>` — mirrors `guiLogsHandler` in the Go
/// source (method check, then token auth, then cursor parsing).
pub async fn logs_handler(
    method: Method,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    if method != Method::GET {
        return crate::gui::method_not_allowed("GET");
    }
    if !crate::gui::gui_authorized(&headers) {
        return crate::gui::error_response(
            axum::http::StatusCode::FORBIDDEN,
            "invalid GUI request token",
        );
    }
    // Go parses the cursor after the token check, from the first `since`
    // value (`r.URL.Query().Get`), with strconv.ParseUint semantics.
    let since_text = query
        .as_deref()
        .and_then(|raw| {
            url::form_urlencoded::parse(raw.as_bytes())
                .find(|(key, _)| key == "since")
                .map(|(_, value)| value.into_owned())
        })
        .unwrap_or_default();
    let since = if since_text.is_empty() {
        0
    } else if since_text.bytes().all(|byte| byte.is_ascii_digit()) {
        match since_text.parse::<u64>() {
            Ok(value) => value,
            Err(_) => {
                return crate::gui::error_response(
                    axum::http::StatusCode::BAD_REQUEST,
                    "invalid log cursor",
                );
            }
        }
    } else {
        return crate::gui::error_response(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid log cursor",
        );
    };
    let (entries, next) = runtime_logs().after(since);
    crate::gui::json_response(axum::http::StatusCode::OK, &LogsResponse { entries, next })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn strips_ansi_and_keeps_cursor() {
        let buffer = GuiLogBuffer::new();
        buffer.write_bytes(b"\x1b[32mfirst line\x1b[0m\nsecond line\n");

        let (entries, next) = buffer.after(0);
        assert_eq!(next, 2);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].text, "first line");
        assert_eq!(entries[1].text, "second line");
        assert_eq!(entries[0].sequence, 1);

        let (entries, next) = buffer.after(1);
        assert_eq!(next, 2);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].sequence, 2);
    }

    #[test]
    fn skips_blank_lines_and_normalises_crlf() {
        let buffer = GuiLogBuffer::new();
        buffer.write_bytes(b"one\r\n\r\ntwo\r\n");
        let (entries, next) = buffer.after(0);
        assert_eq!(next, 2);
        assert_eq!(entries[0].text, "one");
        assert_eq!(entries[1].text, "two");
    }

    #[test]
    fn partial_writes_commit_on_newline_or_flush() {
        let buffer = GuiLogBuffer::new();
        {
            let mut writer = GuiLogWriter::new(&buffer);
            writer.write_all(b"frag").expect("write ok");
            writer.write_all(b"mented line").expect("write ok");
            // Nothing committed yet: no newline seen.
            assert_eq!(buffer.after(0).0.len(), 0);
            writer.write_all(b"\n").expect("write ok");
        }
        let (entries, next) = buffer.after(0);
        assert_eq!(next, 1);
        assert_eq!(entries[0].text, "fragmented line");

        // Drop without a newline commits the remainder.
        {
            let mut writer = GuiLogWriter::new(&buffer);
            writer.write_all(b"unterminated").expect("write ok");
        }
        let (entries, _) = buffer.after(1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "unterminated");
    }

    #[test]
    fn concurrent_writers_do_not_interleave_fragments() {
        let buffer = GuiLogBuffer::new();
        let mut first = GuiLogWriter::new(&buffer);
        let mut second = GuiLogWriter::new(&buffer);
        first.write_all(b"first ").expect("write ok");
        second.write_all(b"second ").expect("write ok");
        first.write_all(b"line\n").expect("write ok");
        second.write_all(b"line\n").expect("write ok");
        drop(first);
        drop(second);

        let (entries, _) = buffer.after(0);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].text, "first line");
        assert_eq!(entries[1].text, "second line");
    }

    #[test]
    fn capacity_drops_oldest() {
        let buffer = GuiLogBuffer::new();
        let mut payload = String::new();
        for i in 1..=(GUI_LOG_CAPACITY as u64 + 5) {
            payload.push_str(&format!("line {i}\n"));
        }
        buffer.write_bytes(payload.as_bytes());
        let (entries, next) = buffer.after(0);
        assert_eq!(next, GUI_LOG_CAPACITY as u64 + 5);
        assert_eq!(entries.len(), GUI_LOG_CAPACITY);
        assert_eq!(entries[0].sequence, 6);
        assert_eq!(entries[0].text, "line 6");
    }

    #[test]
    fn after_beyond_next_replays_retained_entries() {
        let buffer = GuiLogBuffer::new();
        buffer.write_bytes(b"x\ny\n");
        let (entries, next) = buffer.after(99);
        assert_eq!(next, 2);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].sequence, 1);
        assert_eq!(entries[0].text, "x");
        assert_eq!(entries[1].sequence, 2);
        assert_eq!(entries[1].text, "y");

        // In-range behaviour is unchanged: a cursor at `next` yields nothing.
        let (entries, next) = buffer.after(2);
        assert!(entries.is_empty());
        assert_eq!(next, 2);
    }

    #[test]
    fn after_beyond_next_on_empty_buffer_is_empty() {
        let buffer = GuiLogBuffer::new();
        let (entries, next) = buffer.after(99);
        assert!(entries.is_empty());
        assert_eq!(next, 0);
    }

    #[tokio::test]
    async fn logs_endpoint_requires_token_and_returns_entries() {
        let _guard = crate::gui::gui_test_lock();
        crate::gui::set_gui_token_for_test("console-token");
        runtime_logs().write_bytes(b"runtime is ready\n");

        let denied = logs_handler(
            Method::GET,
            HeaderMap::new(),
            axum::extract::RawQuery(Some("since=0".to_string())),
        )
        .await;
        assert_eq!(denied.status(), axum::http::StatusCode::FORBIDDEN);

        let mut headers = HeaderMap::new();
        headers.insert(
            "X-DDG-GUI-Token",
            axum::http::HeaderValue::from_static("console-token"),
        );
        let allowed = logs_handler(
            Method::GET,
            headers,
            axum::extract::RawQuery(Some("since=0".to_string())),
        )
        .await;
        assert_eq!(allowed.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(allowed.into_body(), usize::MAX)
            .await
            .expect("log body reads");
        let body = String::from_utf8_lossy(&bytes);
        assert!(body.contains("runtime is ready"), "log response: {body}");

        crate::gui::set_gui_token_for_test("");
    }
}
