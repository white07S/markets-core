//! The engine's HTTP endpoints. Health is answered on the thread that calls [`serve`], from
//! memory, at once; a scrape, which reads the store, runs on a thread of its own, one at a time,
//! and a scrape that comes while one runs is turned away (`503`) rather than queued. So a store
//! that stops answering, even in the middle of a connection attempt, never holds up a health
//! probe.
//!
//! | Path | Answer |
//! |---|---|
//! | `GET /livez` | `200 live`, or `503 failed` once a worker failed |
//! | `GET /readyz` | `200 ready`, or `503` with why not: `starting`, `recovering`, `projecting the backlog`, `stopping`, `failed`, `database unavailable` |
//! | `GET /metrics` | the Prometheus text of `market_engine::metrics`, or `503` when it cannot be read or another scrape is running |
//!
//! Anything else is `404`, and a method other than `GET` or `HEAD` is `405`. The endpoints carry
//! no secret and change nothing; publish them only where the monitoring needs them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TrySendError};
use std::thread;
use std::time::Duration;

use tiny_http::{Header, Method, Request, Response, Server};

use crate::health::{Answer, Health};

/// How often the loop looks at its stop flag while no request comes.
const TICK: Duration = Duration::from_millis(200);

/// The content type of the Prometheus text format 0.0.4.
const PROMETHEUS: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Answers requests on `server` until `stop` is set. `metrics` renders one scrape, or says why
/// it could not; it runs on a scoped thread of its own, joined before this returns.
pub(crate) fn serve(
    server: &Server,
    stop: &AtomicBool,
    health: &Health,
    metrics: impl Fn() -> Result<String, String> + Sync,
) {
    // One scrape at a time, none waiting: the slot is the scrape thread itself.
    let (scrapes, scrape_queue) = mpsc::sync_channel::<Request>(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            for request in scrape_queue {
                let (status, body, kind) = match metrics() {
                    Ok(text) => (200, text, PROMETHEUS),
                    Err(reason) => {
                        tracing::warn!(reason = %reason, "http: metrics not available");
                        (503, format!("{reason}\n"), TEXT)
                    }
                };
                respond(request, status, body, kind);
            }
        });
        while !stop.load(Ordering::SeqCst) {
            match server.recv_timeout(TICK) {
                Ok(Some(request)) => answer(request, health, &scrapes),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(error = %error, "http: receiving a request");
                }
            }
        }
        // Ends the scrape thread once its scrape, if any, is answered.
        drop(scrapes);
    });
}

const TEXT: &str = "text/plain; charset=utf-8";

fn answer(request: Request, health: &Health, scrapes: &mpsc::SyncSender<Request>) {
    let path = request.url().split('?').next().unwrap_or_default().to_owned();
    let (status, body, kind) = if !matches!(request.method(), Method::Get | Method::Head) {
        (405, "method not allowed\n".to_owned(), TEXT)
    } else {
        match path.as_str() {
            "/livez" => plain(health.live()),
            "/readyz" => plain(health.ready()),
            "/metrics" => match scrapes.try_send(request) {
                Ok(()) => return,
                Err(TrySendError::Full(request) | TrySendError::Disconnected(request)) => {
                    return respond(request, 503, "another scrape is running\n".to_owned(), TEXT);
                }
            },
            _ => (404, "not found\n".to_owned(), TEXT),
        }
    };
    respond(request, status, body, kind);
}

fn respond(request: Request, status: u16, body: String, kind: &str) {
    let path = request.url().split('?').next().unwrap_or_default().to_owned();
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Condvar, Mutex};
    use std::thread;
    use std::time::Duration;

    use super::serve;
    use crate::health::Health;

    fn get(port: u16, path: &str, within: Duration) -> Result<(u16, String), String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(within))
            .build()
            .into();
        let mut response = agent
            .get(format!("http://127.0.0.1:{port}{path}"))
            .call()
            .map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|error| error.to_string())?;
        Ok((status, body))
    }

    /// A scrape that hangs (a store that stopped answering while a connection is attempted) holds
    /// up neither health endpoint, and a second scrape is turned away rather than queued.
    #[test]
    fn a_hanging_scrape_holds_up_neither_health_endpoint() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let stop = AtomicBool::new(false);
        let health = Health::default();
        let release = (Mutex::new(false), Condvar::new());
        let metrics = || {
            let (released, changed) = &release;
            let guard = changed
                .wait_while(released.lock().unwrap(), |released| !*released)
                .unwrap();
            drop(guard);
            Ok("scraped\n".to_owned())
        };
        // Releases the scrape and stops the server however the test ends, so a failure fails
        // the test rather than hang it.
        struct Release<'a>(&'a (Mutex<bool>, Condvar), &'a AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                *self.0.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                self.0.1.notify_all();
                self.1.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        thread::scope(|scope| {
            let _release = Release(&release, &stop);
            scope.spawn(|| serve(&server, &stop, &health, metrics));
            let first = scope.spawn(|| get(port, "/metrics", Duration::from_secs(30)));
            thread::sleep(Duration::from_millis(300));
            let second = get(port, "/metrics", Duration::from_secs(2)).unwrap();
            assert_eq!(second.0, 503, "{second:?}");
            for _ in 0..3 {
                let live = get(port, "/livez", Duration::from_secs(1));
                assert_eq!(live, Ok((200, "live\n".to_owned())));
                let ready = get(port, "/readyz", Duration::from_secs(1));
                assert_eq!(ready, Ok((503, "starting\n".to_owned())));
            }
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
            assert_eq!(first.join().unwrap(), Ok((200, "scraped\n".to_owned())));
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    }
}
