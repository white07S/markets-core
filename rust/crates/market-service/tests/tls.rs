//! The engine's connections over TLS to a real PostgreSQL server, as `database.ca_file` and
//! `sslmode` configure them. Run against the server of `MARKETS_TEST_TLS_DATABASE_URL` (a URL
//! without a password, `sslmode=require`, a host name the server's certificate names), whose
//! certificate the CA in `MARKETS_TEST_TLS_CA` signed, with the password in
//! `MARKETS_TEST_TLS_PASSWORD`; the server accepts TCP logins over TLS only. CI's `tls` job
//! starts one; without the variable the test is skipped.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test helpers outside #[test] functions; a failure is a failed test"
)]

use std::env;
use std::path::Path;
use std::str::FromStr;

use market_service::{ConnectError, Database, Settings};

struct Server {
    url: String,
    ca: String,
    password: String,
}

fn server() -> Option<Server> {
    let url = match env::var("MARKETS_TEST_TLS_DATABASE_URL") {
        Ok(url) => url,
        Err(env::VarError::NotPresent) => {
            eprintln!("Skipping the TLS test: MARKETS_TEST_TLS_DATABASE_URL is unset");
            return None;
        }
        Err(error) => panic!("MARKETS_TEST_TLS_DATABASE_URL: {error}"),
    };
    let required = |name: &str| env::var(name).unwrap_or_else(|_| panic!("{name} must be set with the URL"));
    Some(Server {
        url,
        ca: required("MARKETS_TEST_TLS_CA"),
        password: required("MARKETS_TEST_TLS_PASSWORD"),
    })
}

/// The engine's settings for `url`, with `ca_file` when given, as `markets.toml` gives them.
fn settings(server: &Server, url: &str, ca: Option<&str>) -> Settings {
    let ca = ca
        .map(|path| format!("ca_file = \"{path}\"\n"))
        .unwrap_or_default();
    let text = format!("[database]\nurl = \"{url}\"\npassword_env = \"TEST_PASSWORD\"\n{ca}");
    Settings::parse(&text, Path::new("/"), None, |name| {
        (name == "TEST_PASSWORD").then(|| server.password.clone())
    })
    .unwrap()
}

fn connect(settings: &Settings) -> Result<postgres::Client, ConnectError> {
    Database::new(settings.database.clone(), settings.database_ca.clone(), None)
        .unwrap()
        .connect()
}

#[test]
fn the_engine_connects_over_tls_to_a_server_its_ca_file_vouches_for() {
    let Some(server) = server() else {
        return;
    };
    // Trusting the CA: a session over TLS, with the engine's statement deadline in force.
    let trusted = settings(&server, &server.url, Some(&server.ca));
    let mut session = Database::new(
        trusted.database.clone(),
        trusted.database_ca.clone(),
        Some(std::time::Duration::from_secs(60)),
    )
    .unwrap()
    .connect()
    .unwrap();
    let row = session
        .query_one(
            "SELECT ssl, version FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
            &[],
        )
        .unwrap();
    assert!(row.get::<_, bool>(0), "the session is not encrypted");
    let version: String = row.get(1);
    assert!(version.starts_with("TLSv1."), "{version}");
    let timeout: String = session.query_one("SHOW statement_timeout", &[]).unwrap().get(0);
    assert_eq!(timeout, "1min");

    // The Mozilla roots do not vouch for the server's certificate: refused, and retried.
    let error = connect(&settings(&server, &server.url, None)).err().unwrap();
    assert!(!error.is_refusal(), "{error}");
    assert!(error.to_string().contains("certificate"), "{error}");

    // The CA vouches for the certificate, but not for another host name.
    let config = postgres::Config::from_str(&server.url).unwrap();
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let elsewhere = format!(
        "postgresql://{}@other.example.com:{port}/{}?hostaddr=127.0.0.1&sslmode=require",
        config.get_user().unwrap(),
        config.get_dbname().unwrap()
    );
    let error = connect(&settings(&server, &elsewhere, Some(&server.ca)))
        .err()
        .unwrap();
    assert!(error.to_string().contains("certificate"), "{error}");

    // Without TLS the server refuses the login (`pg_hba.conf`): no retry can change that.
    let plain = server.url.replace("sslmode=require", "sslmode=disable");
    assert_ne!(plain, server.url, "the URL asks for sslmode=require");
    let error = connect(&settings(&server, &plain, None)).err().unwrap();
    assert!(error.is_refusal(), "{error}");
}
