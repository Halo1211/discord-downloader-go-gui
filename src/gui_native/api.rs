//! Background HTTP client for the native dashboard.
//!
//! The native window talks to the exact same loopback API the embedded web
//! page uses (`/api/status`, `/api/logs`, `/api/config`,
//! `/api/runtime/start`, `/api/history/cancel`) with the same
//! `X-DDG-GUI-Token` header. Requests run on a dedicated worker thread with
//! its own small Tokio runtime so the egui paint thread is never blocked by
//! network I/O. The worker requests a repaint after publishing a result.

use std::sync::mpsc::{self, Receiver, Sender};

use serde_json::Value;

/// One API call queued by the UI.
#[derive(Debug)]
pub enum Request {
    Status,
    Logs { since: u64 },
    Config,
    SaveConfig(Value),
    StartRuntime,
    CancelHistory(String),
}

/// One log page as returned by `/api/logs`.
#[derive(Debug, Default)]
pub struct LogsPage {
    pub entries: Vec<String>,
    pub next: u64,
}

/// Result of a queued call, tagged with the call it answers.
#[derive(Debug)]
pub enum Event {
    Status(Result<Value, String>),
    Logs(Result<LogsPage, String>),
    Config(Result<Value, String>),
    ConfigSaved(Result<Value, String>),
    RuntimeStarted(Result<Value, String>),
    HistoryCancelled(Result<Value, String>),
}

/// Handle to the worker thread: send requests, poll events.
pub struct ApiClient {
    requests: Sender<Request>,
    events: Receiver<Event>,
}

impl ApiClient {
    /// Spawn the worker for the dashboard at `base_url` (for example
    /// `http://127.0.0.1:7744`) authenticating with `token`.
    pub fn new(base_url: String, token: String, repaint: impl Fn() + Send + 'static) -> Self {
        let (request_tx, request_rx) = mpsc::channel::<Request>();
        let (event_tx, event_rx) = mpsc::channel::<Event>();
        let spawned = std::thread::Builder::new()
            .name("ddg-native-api".to_string())
            .spawn(move || worker(base_url, token, request_rx, event_tx, repaint));
        if let Err(err) = spawned {
            tracing::error!("Unable to start the native dashboard API thread: {err}");
        }
        Self {
            requests: request_tx,
            events: event_rx,
        }
    }

    /// Queue a request. Dropping it silently when the worker is gone is
    /// fine: the UI then simply stops receiving answers.
    pub fn send(&self, request: Request) {
        let _ = self.requests.send(request);
    }

    /// Non-blocking poll for the next answer.
    pub fn try_recv(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

fn worker(
    base_url: String,
    token: String,
    requests: Receiver<Request>,
    events: Sender<Event>,
    repaint: impl Fn(),
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("Unable to start the native dashboard API runtime: {err}");
            return;
        }
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_default();
    while let Ok(request) = requests.recv() {
        let event = runtime.block_on(handle(&client, &base_url, &token, request));
        if let Some(error) = event_error(&event) {
            tracing::warn!("Native dashboard request failed: {error}");
        }
        if events.send(event).is_err() {
            break;
        }
        // BUGFIX: with Live paused, no timer may be asking egui for a frame.
        repaint();
    }
}

fn event_error(event: &Event) -> Option<&str> {
    match event {
        Event::Status(result)
        | Event::Config(result)
        | Event::ConfigSaved(result)
        | Event::RuntimeStarted(result)
        | Event::HistoryCancelled(result) => result.as_ref().err().map(String::as_str),
        Event::Logs(result) => result.as_ref().err().map(String::as_str),
    }
}

async fn handle(client: &reqwest::Client, base_url: &str, token: &str, request: Request) -> Event {
    match request {
        Request::Status => {
            Event::Status(call(client, &format!("{base_url}/api/status"), None, None).await)
        }
        Request::Logs { since } => {
            let result = call(
                client,
                &format!("{base_url}/api/logs?since={since}"),
                Some(token),
                None,
            )
            .await
            .map(|value| {
                let next = value.get("next").and_then(Value::as_u64).unwrap_or(since);
                let entries = value
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(|entry| {
                                entry
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                LogsPage { entries, next }
            });
            Event::Logs(result)
        }
        Request::Config => {
            Event::Config(call(client, &format!("{base_url}/api/config"), Some(token), None).await)
        }
        Request::SaveConfig(config) => {
            let body = serde_json::json!({ "config": config });
            Event::ConfigSaved(
                call(
                    client,
                    &format!("{base_url}/api/config"),
                    Some(token),
                    Some(&body),
                )
                .await,
            )
        }
        Request::StartRuntime => Event::RuntimeStarted(
            call(
                client,
                &format!("{base_url}/api/runtime/start"),
                Some(token),
                Some(&Value::Object(Default::default())),
            )
            .await,
        ),
        Request::CancelHistory(channel_id) => {
            let body = serde_json::json!({ "channelId": channel_id });
            Event::HistoryCancelled(
                call(
                    client,
                    &format!("{base_url}/api/history/cancel"),
                    Some(token),
                    Some(&body),
                )
                .await,
            )
        }
    }
}

/// Perform one request and decode the JSON answer, turning API errors
/// (`{"ok":false,"error":"..."}`) into readable messages.
async fn call(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> Result<Value, String> {
    let mut request = match body {
        Some(_) => client.post(url),
        None => client.get(url),
    };
    if let Some(token) = token {
        request = request.header("X-DDG-GUI-Token", token);
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .map_err(|err| format!("cannot reach the dashboard server: {err}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| format!("invalid dashboard response: {err}"))?;
    let value = serde_json::from_str::<Value>(&text).ok();
    if !status.is_success() {
        let message = value
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("dashboard request failed");
        return Err(format!("{message} (HTTP {})", status.as_u16()));
    }
    // A 200 that is not JSON (wrong address, proxy page, truncated body)
    // must be an error: treating it as `null` used to wipe the settings
    // model and make every status field read as zero.
    value.ok_or_else(|| {
        let preview: String = text.chars().take(120).collect();
        format!("invalid dashboard response (expected JSON): {preview}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn client_fetches_status_and_logs_from_loopback() -> anyhow::Result<()> {
        let app = Router::new()
            .route(
                "/api/status",
                get(|| async { Json(serde_json::json!({"runtime": {"state": "waiting"}})) }),
            )
            .route(
                "/api/logs",
                get(|| async {
                    Json(serde_json::json!({
                        "entries": [{"text": "hello"}],
                        "next": 3
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (repaint_tx, mut repaint_rx) = tokio::sync::mpsc::unbounded_channel();
        let client = ApiClient::new(format!("http://{addr}"), "token".to_string(), move || {
            let _ = repaint_tx.send(());
        });
        client.send(Request::Status);
        client.send(Request::Logs { since: 0 });

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got_status = false;
        let mut got_logs = false;
        while Instant::now() < deadline && !(got_status && got_logs) {
            while let Some(event) = client.try_recv() {
                match event {
                    Event::Status(Ok(value)) => {
                        assert_eq!(
                            value.pointer("/runtime/state").and_then(Value::as_str),
                            Some("waiting")
                        );
                        got_status = true;
                    }
                    Event::Logs(Ok(page)) => {
                        assert_eq!(page.next, 3);
                        assert_eq!(page.entries, vec!["hello".to_string()]);
                        got_logs = true;
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(got_status, "status answer missing");
        assert!(got_logs, "logs answer missing");
        for _ in 0..2 {
            assert_eq!(
                tokio::time::timeout_at(deadline.into(), repaint_rx.recv()).await?,
                Some(())
            );
        }
        Ok(())
    }

    /// A 200 response that is not JSON must surface as an error instead of
    /// silently becoming `Value::Null` (which used to wipe the settings
    /// model and zero every dashboard field).
    #[tokio::test]
    async fn non_json_success_response_is_an_error() {
        let app = Router::new().route("/api/status", get(|| async { "not json at all" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = ApiClient::new(format!("http://{addr}"), "token".to_string(), || {});
        client.send(Request::Status);

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(event) = client.try_recv() {
                match event {
                    Event::Status(result) => {
                        let error = result.expect_err("non-JSON body must be an error");
                        assert!(
                            error.contains("expected JSON"),
                            "unexpected message: {error}"
                        );
                        return;
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("status answer missing");
    }
}
