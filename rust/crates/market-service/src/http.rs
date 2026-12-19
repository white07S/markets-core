//! The engine's HTTP endpoints, served one request at a time on the thread that calls
//! [`serve`]:
//!
//! | Path | Answer |
//! |---|---|
//! | `GET /livez` | `200 live`, or `503 failed` once a worker failed |
//! | `GET /readyz` | `200 ready`, or `503` with why not: `starting`, `stopping`, `failed`, `database unavailable` |
//! | `GET /metrics` | the Prometheus text of `market_engine::metrics`, or `503` when it cannot be read |
//!
//! Anything else is `404`, and a method other than `GET` or `HEAD` is `405`. The endpoints carry
//! no secret and change nothing; publish them only where the monitoring needs them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tiny_http::{Header, Method, Request, Response, Server};

use crate::health::{Answer, Health};

/// How often the loop looks at its stop flag while no request comes.
const TICK: Duration = Duration::from_millis(200);

/// The content type of the Prometheus text format 0.0.4.
const PROMETHEUS: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Answers requests on `server` until `stop` is set. `metrics` renders one scrape, or says why
/// it could not.
pub(crate) fn serve(
    server: &Server,
    stop: &AtomicBool,
    health: &Health,
    metrics: impl Fn() -> Result<String, String>,
) {
    while !stop.load(Ordering::SeqCst) {
        match server.recv_timeout(TICK) {
            Ok(Some(request)) => answer(request, health, &metrics),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(error = %error, "http: receiving a request");
            }
        }
    }
}

fn answer(request: Request, health: &Health, metrics: &impl Fn() -> Result<String, String>) {
    let method = request.method().clone();
    let path = request.url().split('?').next().unwrap_or_default().to_owned();
    let (status, body, kind) = if !matches!(method, Method::Get | Method::Head) {
        (
            405,
            "method not allowed\n".to_owned(),
            "text/plain; charset=utf-8",
        )
    } else {
        match path.as_str() {
            "/livez" => plain(health.live()),
            "/readyz" => plain(health.ready()),
            "/metrics" => match metrics() {
                Ok(text) => (200, text, PROMETHEUS),
                Err(reason) => {
                    tracing::warn!(reason = %reason, "http: metrics not available");
                    (503, format!("{reason}\n"), "text/plain; charset=utf-8")
                }
            },
            _ => (404, "not found\n".to_owned(), "text/plain; charset=utf-8"),
        }
    };
    let mut response = Response::from_string(body).with_status_code(status);
    if let Ok(header) = Header::from_bytes("Content-Type", kind) {
        response.add_header(header);
    }
    if let Ok(header) = Header::from_bytes("Cache-Control", "no-store") {
        response.add_header(header);
    }
    if let Err(error) = request.respond(response) {
        tracing::debug!(error = %error, path = %path, "http: the client left before the answer");
    }
}

fn plain(answer: Answer) -> (u16, String, &'static str) {
    let status = if answer.ok { 200 } else { 503 };
    (
        status,
        format!("{}\n", answer.reason),
        "text/plain; charset=utf-8",
    )
}
