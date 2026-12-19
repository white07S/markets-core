//! The engine's HTTP endpoints. Health is answered on the thread that calls [`serve`], from
//! memory, at once; a scrape, which reads the store, runs on a thread of its own, one at a time,
//! and a scrape that comes while one runs is turned away (`503`) rather than queued. So a store
//! that stops answering, even in the middle of a connection attempt, holds up neither a health
//! probe nor, beyond a short grace, the engine's stop.
//!
//! | Path | Answer |
//! |---|---|
//! | `GET /livez` | `200 live`, or `503 failed` once a worker failed |
//! | `GET /readyz` | `200 ready`, or `503` with why not: `starting`, `recovering`, `projecting the backlog`, `stopping`, `failed`, `database unavailable` |
//! | `GET /metrics` | the Prometheus text of `market_engine::metrics`, or `503` while starting or recovering, when it cannot be read, or when another scrape is running |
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

/// How long the end of [`serve`] waits for a scrape still running: a store that accepted the
/// connection and then stopped answering would otherwise hold up the engine's stop.
const SCRAPE_GRACE: Duration = Duration::from_secs(2);
/// How often that wait looks whether the scrape has ended.
const GRACE_STEP: Duration = Duration::from_millis(50);

/// One scrape asked for: the request, and what was sampled for it on the endpoints' thread.
type Scrape<S> = (Request, S);

/// Answers requests on `server` until `stop` is set.
///
/// For each `/metrics`, `sample` runs on this thread (it must be quick: the scheduler's queue,
/// say, or why not now) and `scrape` renders it on a thread of its own, which owns everything it
/// uses. One scrape runs at a time. At the end, a scrape still running gets [`SCRAPE_GRACE`] to
/// finish; one still blocked after that (on a store that stopped answering) is left to end with
/// the process rather than hold up the stop.
pub(crate) fn serve<S: Send + 'static>(
    server: &Server,
    stop: &AtomicBool,
    health: &Health,
    sample: impl Fn() -> Result<S, String>,
    scrape: impl Fn(S) -> Result<String, String> + Send + 'static,
) {
    // One scrape at a time, none waiting: the slot is the scrape thread itself.
    let (scrapes, scrape_queue) = mpsc::sync_channel::<Scrape<S>>(0);
    let worker = thread::Builder::new().name("metrics".to_owned()).spawn(move || {
        for (request, sampled) in scrape_queue {
            let (status, body, kind) = match scrape(sampled) {
                Ok(text) => (200, text, PROMETHEUS),
                Err(reason) => {
                    tracing::warn!(reason = %reason, "http: metrics not available");
                    (503, format!("{reason}\n"), TEXT)
                }
            };
            respond(request, status, body, kind);
        }
    });
    let worker = match worker {
        Ok(worker) => Some(worker),
        Err(error) => {
            tracing::error!(error = %error, "http: no thread for scrapes; /metrics answers 503");
            None
        }
    };
    while !stop.load(Ordering::SeqCst) {
        match server.recv_timeout(TICK) {
            Ok(Some(request)) => answer(request, health, &sample, &scrapes),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(error = %error, "http: receiving a request");
            }
        }
    }
    // Ends the scrape thread once its scrape, if any, is answered.
    drop(scrapes);
    if let Some(worker) = worker {
        let mut waited = Duration::ZERO;
        while !worker.is_finished() && waited < SCRAPE_GRACE {
            thread::sleep(GRACE_STEP);
            waited = waited.saturating_add(GRACE_STEP);
        }
        if !worker.is_finished() {
            tracing::warn!("http: a scrape is still waiting for the store; stopping without it");
        } else if worker.join().is_err() {
            tracing::error!("http: the scrape thread panicked");
        }
    }
}

const TEXT: &str = "text/plain; charset=utf-8";

fn answer<S>(
    request: Request,
    health: &Health,
    sample: &impl Fn() -> Result<S, String>,
    scrapes: &mpsc::SyncSender<Scrape<S>>,
) {
    let path = request.url().split('?').next().unwrap_or_default().to_owned();
    let (status, body, kind) = if !matches!(request.method(), Method::Get | Method::Head) {
        (405, "method not allowed\n".to_owned(), TEXT)
    } else {
        match path.as_str() {
            "/livez" => plain(health.live()),
            "/readyz" => plain(health.ready()),
            "/metrics" => match sample() {
                Err(reason) => (503, format!("{reason}\n"), TEXT),
                Ok(sampled) => match scrapes.try_send((request, sampled)) {
                    Ok(()) => return,
                    Err(TrySendError::Full((request, _)) | TrySendError::Disconnected((request, _))) => {
                        return respond(request, 503, "another scrape is running\n".to_owned(), TEXT);
                    }
                },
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{SCRAPE_GRACE, serve};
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

    /// A scrape that blocks until released (a store that stopped answering).
    #[derive(Clone, Default)]
    struct Gate(Arc<(Mutex<bool>, Condvar)>);

    impl Gate {
        fn wait(&self) {
            let (released, changed) = &*self.0;
            let guard = changed
                .wait_while(released.lock().unwrap_or_else(PoisonError::into_inner), |r| !*r)
                .unwrap_or_else(PoisonError::into_inner);
            drop(guard);
        }

        fn release(&self) {
            *self.0.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
            self.0.1.notify_all();
        }
    }

    /// Releases the gate and stops the server however the test ends, so a failure fails the
    /// test rather than hang it.
    struct Cleanup<'a>(Gate, &'a AtomicBool);

    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            self.0.release();
            self.1.store(true, Ordering::SeqCst);
        }
    }

    /// A scrape that hangs holds up neither health endpoint, and a second scrape is turned away
    /// rather than queued.
    #[test]
    fn a_hanging_scrape_holds_up_neither_health_endpoint() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let stop = AtomicBool::new(false);
        let health = Health::default();
        let gate = Gate::default();
        let blocked = gate.clone();
        let (entered, scraping) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let _cleanup = Cleanup(gate.clone(), &stop);
            scope.spawn(|| {
                serve(
                    &server,
                    &stop,
                    &health,
                    || Ok(()),
                    move |()| {
                        let _ = entered.send(());
                        blocked.wait();
                        Ok("scraped\n".to_owned())
                    },
                );
            });
            let first = scope.spawn(|| get(port, "/metrics", Duration::from_secs(30)));
            // The first scrape is running (not merely sent: on a slow machine the second could
            // otherwise come first).
            scraping.recv_timeout(Duration::from_secs(30)).unwrap();
            let second = get(port, "/metrics", Duration::from_secs(2)).unwrap();
            assert_eq!(second.0, 503, "{second:?}");
            for _ in 0..3 {
                let live = get(port, "/livez", Duration::from_secs(1));
                assert_eq!(live, Ok((200, "live\n".to_owned())));
                let ready = get(port, "/readyz", Duration::from_secs(1));
                assert_eq!(ready, Ok((503, "starting\n".to_owned())));
            }
            gate.release();
            assert_eq!(first.join().unwrap(), Ok((200, "scraped\n".to_owned())));
        });
    }

    /// A scrape still blocked when the engine stops (a store that accepted the connection and
    /// then went silent) holds the stop up for the grace at most.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test measures how long a real stop takes"
    )]
    fn a_scrape_blocked_at_the_stop_holds_it_up_for_the_grace_at_most() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let stop = AtomicBool::new(false);
        let health = Health::default();
        let gate = Gate::default();
        let blocked = gate.clone();
        let _cleanup = Cleanup(gate.clone(), &stop);
        thread::scope(|scope| {
            let served = scope.spawn(|| {
                serve(
                    &server,
                    &stop,
                    &health,
                    || Ok(()),
                    move |()| {
                        blocked.wait();
                        Ok("scraped\n".to_owned())
                    },
                );
                Instant::now()
            });
            let _scrape = thread::spawn(move || get(port, "/metrics", Duration::from_secs(30)));
            thread::sleep(Duration::from_millis(300));
            let asked = Instant::now();
            stop.store(true, Ordering::SeqCst);
            let returned = served.join().unwrap();
            let took = returned.duration_since(asked);
            assert!(
                took < SCRAPE_GRACE + Duration::from_secs(1),
                "the stop took {took:?}"
            );
        });
    }
}
