//! Connections to the store: the configured connection with TLS where `sslmode` asks for it,
//! and a bounded wait for each attempt, so a database that does not answer cannot hold a worker
//! for ever.

use std::sync::Arc;
use std::time::Duration;

use postgres::Client;
use tokio_postgres_rustls::MakeRustlsConnect;

/// How long one connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The store, as the engine connects to it.
#[derive(Clone)]
pub struct Database {
    config: postgres::Config,
    tls: MakeRustlsConnect,
}

impl std::fmt::Debug for Database {
    /// Never the configuration: it holds the password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Database")
    }
}

impl Database {
    /// The store `config` names. With `sslmode=prefer` or `require`, the server's certificate is
    /// verified against the Mozilla roots (`webpki-roots`) and its host name, which is stricter
    /// than libpq's `require`.
    ///
    /// # Errors
    /// The TLS provider supports none of the safe protocol versions (never for this build).
    pub fn new(mut config: postgres::Config) -> Result<Self, rustls::Error> {
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(CONNECT_TIMEOUT);
        }
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Self {
            config,
            tls: MakeRustlsConnect::new(tls),
        })
    }

    /// A new session.
    ///
    /// # Errors
    /// The server cannot be reached in time, refuses the login, or the TLS handshake fails.
    pub fn connect(&self) -> Result<Client, postgres::Error> {
        self.config.connect(self.tls.clone())
    }
}

/// Whether the client refused to connect because of its configuration (no host, a password the
/// server asks for and none given, a TLS mode it cannot use), which no retry changes, rather than
/// because the server could not be reached. The client tells it only by its kind's text, which
/// it prints without the cause; the tests below pin that for the client this build uses.
pub(crate) fn is_configuration(error: &postgres::Error) -> bool {
    error.as_db_error().is_none() && error.to_string() == "invalid configuration"
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::time::Duration;

    use postgres::NoTls;

    use super::is_configuration;

    #[test]
    fn a_refusal_of_the_configuration_is_told_from_an_unreachable_server() {
        // No host: refused by the client before any connection.
        let error = postgres::Config::new().dbname("m").connect(NoTls).err().unwrap();
        assert!(is_configuration(&error), "{error}");

        // Nothing listens: the server is unreachable, which a retry may change.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let error = postgres::Config::new()
            .host("127.0.0.1")
            .port(port)
            .dbname("m")
            .connect_timeout(Duration::from_secs(2))
            .connect(NoTls)
            .err()
            .unwrap();
        assert!(!is_configuration(&error), "{error}");
    }
}
