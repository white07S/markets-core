//! Connections to the store: the configured connection with TLS where `sslmode` asks for it, and
//! a deadline on every wait, so a database that stops answering cannot hold a worker, or a
//! graceful stop, for ever.
//!
//! The deadlines, each the engine's default only where `database.url` sets none:
//!
//! - a connection attempt as a whole (the TCP connect, TLS and the login) ends after
//!   `connect_timeout` (10 s) per host; the PostgreSQL client bounds only the TCP connect itself;
//! - an established connection whose peer stops acknowledging is closed by the kernel after
//!   `tcp_user_timeout` (30 s), and an idle one is probed after `keepalives_idle` (30 s);
//! - with [`Database::new`]'s `statement_timeout`, the server cancels a statement that runs
//!   longer (the engine's sessions: 60 s; `options=-c statement_timeout=...` in the URL wins).

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use postgres::Client;
use postgres::error::SqlState;
use tokio_postgres_rustls::MakeRustlsConnect;

/// How long a connection attempt may take, per host, unless the URL sets `connect_timeout`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long sent data may stay unacknowledged before the kernel closes the connection.
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connection may be idle before the kernel probes the peer, and how often then.
const KEEPALIVES_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVES_INTERVAL: Duration = Duration::from_secs(10);
/// The PostgreSQL client's own `keepalives_idle` when none is given: two hours.
const CLIENT_KEEPALIVES_IDLE: Duration = Duration::from_secs(2 * 60 * 60);
/// The statement deadline of the engine's sessions.
pub(crate) const STATEMENT_TIMEOUT: Duration = Duration::from_secs(60);
/// Connection attempts that may be waiting at once, those given up at their deadline included.
/// Beyond it an attempt fails at once, so a store that accepts connections and never answers
/// cannot collect threads without bound.
const MAX_ATTEMPTS: usize = 16;

/// The store, as the engine connects to it.
#[derive(Clone)]
pub struct Database {
    /// One configuration per host the URL names, in its order.
    hosts: Vec<postgres::Config>,
    tls: MakeRustlsConnect,
    /// The bound on one host's attempt as a whole.
    deadline: Duration,
    /// Attempts under way, shared by every clone.
    attempts: Arc<AtomicUsize>,
}

impl fmt::Debug for Database {
    /// Never the configuration: it holds the password.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Database")
    }
}

/// Why no session was opened.
#[derive(Debug)]
pub enum ConnectError {
    /// The client or the server refused, or the server could not be reached.
    Postgres(postgres::Error),
    /// The attempt did not finish within its deadline; it is left to end on its own (the
    /// kernel's TCP timeouts or the server's `authentication_timeout` end it).
    Deadline(Duration),
    /// Too many earlier attempts are still waiting for the server; none was made.
    Busy,
    /// No thread could be started for the attempt.
    Thread(std::io::Error),
}

impl ConnectError {
    /// Whether no retry can succeed: the client refused the configuration, or the server refused
    /// the login itself (a wrong password, an unknown role or database, no right to connect).
    #[must_use]
    pub fn is_refusal(&self) -> bool {
        match self {
            Self::Postgres(error) => is_configuration(error) || is_refused_login(error),
            Self::Deadline(_) | Self::Busy | Self::Thread(_) => false,
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Postgres(error) => f.write_str(&crate::describe(error)),
            Self::Deadline(deadline) => write!(
                f,
                "no connection within {} s (connect_timeout in database.url)",
                deadline.as_secs()
            ),
            Self::Busy => write!(
                f,
                "{MAX_ATTEMPTS} connection attempts are already waiting for the database"
            ),
            Self::Thread(error) => write!(f, "starting a connection attempt: {error}"),
        }
    }
}

/// No source: the text already holds every cause ([`crate::describe`]).
impl std::error::Error for ConnectError {}

impl Database {
    /// The store `config` names, with the deadlines above where `config` sets none, and the
    /// server's `statement_timeout` set to `statement_timeout` when given (`None` for a
    /// migration, which takes as long as it takes). With `sslmode=prefer` or `require`, the
    /// server's certificate is verified against `ca` (`database.ca_file`), or else the Mozilla
    /// roots (`webpki-roots`), and its host name: libpq's `verify-full`.
    ///
    /// # Errors
    /// The TLS provider supports none of the safe protocol versions (never for this build).
    pub fn new(
        mut config: postgres::Config,
        ca: Option<rustls::RootCertStore>,
        statement_timeout: Option<Duration>,
    ) -> Result<Self, rustls::Error> {
        let per_host = *config.get_connect_timeout().unwrap_or(&CONNECT_TIMEOUT);
        config.connect_timeout(per_host);
        if config.get_tcp_user_timeout().is_none() {
            config.tcp_user_timeout(TCP_USER_TIMEOUT);
        }
        if config.get_keepalives_idle() == CLIENT_KEEPALIVES_IDLE {
            config.keepalives_idle(KEEPALIVES_IDLE);
        }
        if config.get_keepalives_interval().is_none() {
            config.keepalives_interval(KEEPALIVES_INTERVAL);
        }
        if let Some(timeout) = statement_timeout {
            // Set first, so an `options` of the URL that sets it too wins (the last `-c` does).
            let ours = format!("-c statement_timeout={}", timeout.as_millis());
            let options = match config.get_options() {
                Some(theirs) if !theirs.trim().is_empty() => format!("{ours} {theirs}"),
                Some(_) | None => ours,
            };
            config.options(&options);
        }
        let roots = ca.unwrap_or_else(|| rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        });
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Self {
            hosts: one_per_host(&config),
            tls: MakeRustlsConnect::new(tls),
            deadline: per_host,
            attempts: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// A new session: each host the URL names is tried in turn, each within the connection
    /// deadline, until one answers; the last host's error otherwise.
    ///
    /// # Errors
    /// [`ConnectError`]: refused, unreachable, or no answer within the deadline.
    pub fn connect(&self) -> Result<Client, ConnectError> {
        let mut failure = ConnectError::Busy;
        for host in &self.hosts {
            match self.connect_to(host) {
                Ok(client) => return Ok(client),
                Err(ConnectError::Busy) => return Err(ConnectError::Busy),
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }

    /// A session with one host, within the deadline.
    ///
    /// The attempt runs on a thread of its own, because the client bounds only its TCP connect:
    /// a server that accepts and then says nothing would hold the caller for ever. At the
    /// deadline the caller gets [`ConnectError::Deadline`] and the attempt is abandoned; should
    /// it still succeed, its session is closed.
    fn connect_to(&self, host: &postgres::Config) -> Result<Client, ConnectError> {
        let attempt = Attempt::start(&self.attempts).ok_or(ConnectError::Busy)?;
        let (done, outcome) = mpsc::sync_channel(1);
        let (config, tls) = (host.clone(), self.tls.clone());
        thread::Builder::new()
            .name("database-connect".to_owned())
            .spawn(move || {
                let _attempt = attempt;
                // Refused when the caller gave up: the session is dropped, so closed.
                let _ = done.send(config.connect(tls));
            })
            .map_err(ConnectError::Thread)?;
        match outcome.recv_timeout(self.deadline) {
            Ok(result) => result.map_err(ConnectError::Postgres),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(ConnectError::Deadline(self.deadline)),
            // The thread ended without an answer: the client panicked.
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ConnectError::Thread(std::io::Error::other(
                "the connection attempt panicked",
            ))),
        }
    }
}

/// `config` once per host it names (with that host's `hostaddr` and port), so each host is
/// tried with the whole deadline: the client itself would move on to the next host only once a
/// host fails, and one that accepts and then stalls never does. With one host, `config` itself.
///
/// The copy names every option of the client this build uses; the test
/// `a_configuration_is_copied_whole` compares a copy with its original.
fn one_per_host(config: &postgres::Config) -> Vec<postgres::Config> {
    let (hosts, addresses, ports) = (config.get_hosts(), config.get_hostaddrs(), config.get_ports());
    let count = hosts.len().max(addresses.len());
    if count <= 1 {
        return vec![config.clone()];
    }
    (0..count)
        .map(|index| {
            let mut one = postgres::Config::new();
            copy_options(config, &mut one);
            match hosts.get(index) {
                Some(postgres::config::Host::Tcp(name)) => {
                    one.host(name);
                }
                #[cfg(unix)]
                Some(postgres::config::Host::Unix(path)) => {
                    one.host_path(path);
                }
                None => {}
            }
            if let Some(address) = addresses.get(index) {
                one.hostaddr(*address);
            }
            // One port for all hosts, or one each (checked at start).
            if let Some(port) = ports.get(index).or_else(|| ports.first()) {
                one.port(*port);
            }
            one
        })
        .collect()
}

/// Every option of `from` but its hosts, addresses and ports, onto `to`.
fn copy_options(from: &postgres::Config, to: &mut postgres::Config) {
    if let Some(user) = from.get_user() {
        to.user(user);
    }
    if let Some(password) = from.get_password() {
        to.password(password);
    }
    if let Some(dbname) = from.get_dbname() {
        to.dbname(dbname);
    }
    if let Some(options) = from.get_options() {
        to.options(options);
    }
    if let Some(name) = from.get_application_name() {
        to.application_name(name);
    }
    if let Some(timeout) = from.get_connect_timeout() {
        to.connect_timeout(*timeout);
    }
    if let Some(timeout) = from.get_tcp_user_timeout() {
        to.tcp_user_timeout(*timeout);
    }
    if let Some(interval) = from.get_keepalives_interval() {
        to.keepalives_interval(interval);
    }
    if let Some(retries) = from.get_keepalives_retries() {
        to.keepalives_retries(retries);
    }
    to.ssl_mode(from.get_ssl_mode())
        .ssl_negotiation(from.get_ssl_negotiation())
        .keepalives(from.get_keepalives())
        .keepalives_idle(from.get_keepalives_idle())
        .target_session_attrs(from.get_target_session_attrs())
        .channel_binding(from.get_channel_binding())
        .load_balance_hosts(from.get_load_balance_hosts());
}

/// One connection attempt counted against [`MAX_ATTEMPTS`] until it ends.
struct Attempt(Arc<AtomicUsize>);

impl Attempt {
    fn start(attempts: &Arc<AtomicUsize>) -> Option<Self> {
        attempts
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |under_way| {
                (under_way < MAX_ATTEMPTS).then(|| under_way.saturating_add(1))
            })
            .ok()
            .map(|_| Self(Arc::clone(attempts)))
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether the client refused to connect because of its configuration (no host, a password the
/// server asks for and none given, a TLS mode it cannot use), which no retry changes, rather than
/// because the server could not be reached. The client tells it only by its kind's text, which
/// it prints without the cause; the tests below pin that for the client this build uses.
fn is_configuration(error: &postgres::Error) -> bool {
    error.as_db_error().is_none() && error.to_string() == "invalid configuration"
}

/// Whether the server refused the login or the session for a reason no retry changes: a wrong
/// password or an unknown role (`28P01`, `28000`, which is also no `pg_hba.conf` entry), no such
/// database (`3D000`), or no right to connect or to read the store (`42501`). A server that is
/// starting, shutting down or full (`57P03`, `57P01`, `53300`) is not one: it is retried.
pub(crate) fn is_refused_login(error: &postgres::Error) -> bool {
    error.code().is_some_and(|code| {
        [
            SqlState::INVALID_PASSWORD,
            SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
            SqlState::INVALID_CATALOG_NAME,
            SqlState::INSUFFICIENT_PRIVILEGE,
        ]
        .contains(code)
    })
}

#[cfg(test)]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "a stand-in server's message lengths"
)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::str::FromStr;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::Duration;

    use postgres::NoTls;

    use super::{ConnectError, Database, MAX_ATTEMPTS, is_configuration};

    fn listener() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    fn config(port: u16, extra: &str) -> postgres::Config {
        postgres::Config::from_str(&format!(
            "postgresql://markets@127.0.0.1:{port}/markets?sslmode=disable{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn a_refusal_of_the_configuration_is_told_from_an_unreachable_server() {
        // No host: refused by the client before any connection.
        let error = postgres::Config::new().dbname("m").connect(NoTls).err().unwrap();
        assert!(is_configuration(&error), "{error}");

        // Nothing listens: the server is unreachable, which a retry may change.
        let (listener, port) = listener();
        drop(listener);
        let error = postgres::Config::new()
            .host("127.0.0.1")
            .port(port)
            .dbname("m")
            .connect_timeout(Duration::from_secs(2))
            .connect(NoTls)
            .err()
            .unwrap();
        assert!(!is_configuration(&error), "{error}");
        let error = ConnectError::Postgres(error);
        assert!(!error.is_refusal(), "{error}");
    }

    #[test]
    fn the_deadlines_are_set_where_the_url_sets_none() {
        let database = Database::new(config(5432, ""), None, Some(Duration::from_secs(60))).unwrap();
        assert_eq!(
            database.hosts[0].get_connect_timeout(),
            Some(&Duration::from_secs(10))
        );
        assert_eq!(
            database.hosts[0].get_tcp_user_timeout(),
            Some(&Duration::from_secs(30))
        );
        assert_eq!(database.hosts[0].get_keepalives_idle(), Duration::from_secs(30));
        assert_eq!(
            database.hosts[0].get_options(),
            Some("-c statement_timeout=60000")
        );
        assert_eq!(database.deadline, Duration::from_secs(10));

        let theirs = "&connect_timeout=3&tcp_user_timeout=5000&keepalives_idle=7&options=-c%20statement_timeout%3D5min";
        let database = Database::new(config(5432, theirs), None, Some(Duration::from_secs(60))).unwrap();
        assert_eq!(
            database.hosts[0].get_connect_timeout(),
            Some(&Duration::from_secs(3))
        );
        assert_eq!(
            database.hosts[0].get_tcp_user_timeout(),
            Some(&Duration::from_secs(5))
        );
        assert_eq!(database.hosts[0].get_keepalives_idle(), Duration::from_secs(7));
        // The URL's own setting comes last, so the server takes it.
        assert_eq!(
            database.hosts[0].get_options(),
            Some("-c statement_timeout=60000 -c statement_timeout=5min")
        );

        // A migration has no statement deadline; each of two hosts has the whole deadline.
        let mut two = config(5432, "&connect_timeout=2");
        two.host("127.0.0.2");
        let database = Database::new(two, None, None).unwrap();
        assert_eq!(database.hosts.len(), 2);
        assert_eq!(database.hosts[1].get_options(), None);
        assert_eq!(database.deadline, Duration::from_secs(2));
    }

    /// A server that accepts the connection and never answers: the client's own timeout covers
    /// the TCP connect only, the engine's covers the attempt.
    #[test]
    fn a_server_that_never_answers_fails_the_attempt_at_its_deadline() {
        let (listener, port) = listener();
        let database = Database::new(config(port, "&connect_timeout=1"), None, None).unwrap();
        let held = thread::scope(|scope| {
            let accepted = scope.spawn(|| listener.accept().unwrap().0);
            let error = database.connect().err().unwrap();
            assert!(matches!(error, ConnectError::Deadline(_)), "{error}");
            assert!(!error.is_refusal());
            assert_eq!(
                error.to_string(),
                "no connection within 1 s (connect_timeout in database.url)"
            );
            accepted.join().unwrap()
        });
        // The abandoned attempt ends once the server closes; then it no longer counts.
        assert_eq!(database.attempts.load(Ordering::SeqCst), 1);
        drop(held);
        for _ in 0..100 {
            if database.attempts.load(Ordering::SeqCst) == 0 {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("the abandoned attempt did not end");
    }

    /// Two hosts: the first accepts and never answers, the second answers. Each host gets the
    /// whole deadline, so the attempt reaches the second rather than giving up on both.
    #[test]
    fn a_host_that_never_answers_does_not_keep_the_next_one_from_being_tried() {
        let (stalled, stalled_port) = listener();
        let (server, answering_port) = refusing_server("28P01");
        let config = postgres::Config::from_str(&format!(
            "host=127.0.0.1,127.0.0.1 port={stalled_port},{answering_port} user=markets dbname=markets \
             sslmode=disable connect_timeout=1"
        ))
        .unwrap();
        let database = Database::new(config, None, None).unwrap();
        let held = thread::scope(|scope| {
            let accepted = scope.spawn(|| stalled.accept().unwrap().0);
            let error = database.connect().err().unwrap();
            // The second host's answer, not the first one's silence.
            assert!(error.is_refusal(), "{error}");
            accepted.join().unwrap()
        });
        server.join().unwrap();
        drop(held);
    }

    /// A copy for one host keeps every option: with the hosts set the same, it is the original.
    #[test]
    fn a_configuration_is_copied_whole() {
        let original = postgres::Config::from_str(
            "host=db.example.com hostaddr=10.0.0.5 port=6432 user=markets password=secret \
             dbname=markets options='-c search_path=x' application_name=example \
             sslmode=require sslnegotiation=direct connect_timeout=3 tcp_user_timeout=4000 \
             keepalives=0 keepalives_idle=5 keepalives_interval=6 keepalives_retries=7 \
             target_session_attrs=read-write channel_binding=require load_balance_hosts=random",
        )
        .unwrap();
        let mut copy = postgres::Config::new();
        super::copy_options(&original, &mut copy);
        copy.host("db.example.com")
            .hostaddr("10.0.0.5".parse().unwrap())
            .port(6432);
        assert_eq!(format!("{copy:?}"), format!("{original:?}"));
        assert_eq!(copy.get_password(), original.get_password());

        // Two hosts, a port each: one configuration per host.
        let two = postgres::Config::from_str("host=a.example.com,b.example.com port=1,2 dbname=m").unwrap();
        let hosts = super::one_per_host(&two);
        let names: Vec<String> = hosts
            .iter()
            .map(|h| format!("{:?}{:?}", h.get_hosts(), h.get_ports()))
            .collect();
        assert_eq!(
            names,
            [r#"[Tcp("a.example.com")][1]"#, r#"[Tcp("b.example.com")][2]"#]
        );
    }

    /// With `database.ca_file` and no `sslmode`, a server that declines TLS gets no login in
    /// plain text: the password would otherwise cross the network unencrypted.
    #[test]
    fn with_a_ca_file_a_server_declining_tls_gets_no_plaintext_login() {
        let dir = tempfile::tempdir().unwrap();
        let ca = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../examples/database-ca.pem");
        std::fs::copy(ca, dir.path().join("ca.pem")).unwrap();
        let (listener, port) = listener();
        let text = format!(
            "[database]\nurl = \"postgresql://markets@localhost:{port}/markets?connect_timeout=3\"\n\
             password_env = \"P\"\nca_file = \"ca.pem\"\n"
        );
        let settings =
            crate::Settings::parse(&text, dir.path(), None, |_| Some("secret".to_owned())).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 8];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47], "an SSLRequest first");
            stream.write_all(b"N").unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut next = [0; 1];
            matches!(stream.read(&mut next), Ok(1))
        });
        let database = Database::new(settings.database, settings.database_ca, None).unwrap();
        let error = database.connect().err().unwrap();
        let sent_in_plain_text = server.join().unwrap();
        assert!(!sent_in_plain_text, "a login was sent without TLS");
        assert!(error.to_string().contains("TLS"), "{error}");
    }

    #[test]
    fn attempts_beyond_the_bound_fail_at_once() {
        let database = Database::new(config(5432, ""), None, None).unwrap();
        database.attempts.store(MAX_ATTEMPTS, Ordering::SeqCst);
        let error = database.connect().err().unwrap();
        assert!(matches!(error, ConnectError::Busy), "{error}");
    }

    /// A stand-in server that answers the startup message with a `FATAL` error of `code`.
    fn refusing_server(code: &'static str) -> (thread::JoinHandle<()>, u16) {
        let (listener, port) = listener();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_startup(&mut stream);
            let mut fields = Vec::new();
            for (kind, value) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', code), (b'M', "refused")] {
                fields.push(kind);
                fields.extend_from_slice(value.as_bytes());
                fields.push(0);
            }
            fields.push(0);
            let mut message = vec![b'E'];
            message.extend_from_slice(&u32::try_from(fields.len() + 4).unwrap().to_be_bytes());
            message.extend_from_slice(&fields);
            stream.write_all(&message).unwrap();
        });
        (server, port)
    }

    fn read_startup(stream: &mut TcpStream) {
        let mut length = [0; 4];
        stream.read_exact(&mut length).unwrap();
        let mut rest = vec![0; usize::try_from(u32::from_be_bytes(length)).unwrap() - 4];
        stream.read_exact(&mut rest).unwrap();
    }

    #[test]
    fn a_login_the_server_refuses_is_a_refusal_and_a_busy_server_is_not() {
        for (code, refusal) in [
            ("28P01", true),  // wrong password
            ("28000", true),  // unknown role, or no pg_hba.conf entry
            ("3D000", true),  // no such database
            ("42501", true),  // no right to connect
            ("57P03", false), // starting up
            ("53300", false), // too many connections
        ] {
            let (server, port) = refusing_server(code);
            let database = Database::new(config(port, "&connect_timeout=5"), None, None).unwrap();
            let error = database.connect().err().unwrap();
            server.join().unwrap();
            assert_eq!(error.is_refusal(), refusal, "{code}: {error}");
            assert!(error.to_string().contains("refused"), "{code}: {error}");
        }
    }
}
