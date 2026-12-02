//! Entry point. Reads settings from environment variables, connects to
//! PostgreSQL, applies the database schema, and starts the server.
//!
//! Files, in reading order:
//!   models.rs   - the data (Account, Transaction)
//!   chain.rs    - tamper-evident hash chain of every transaction
//!   currency.rs - world currencies and exchange-rate math
//!   errors.rs   - everything that can go wrong, and the HTTP status for each
//!   bank.rs     - the rules of the bank (deposit, withdraw, transfer), on PostgreSQL
//!   auth.rs     - customer login (Argon2 passwords, session tokens)
//!   security.rs - two-factor codes, recovery codes and the MPIN
//!   reset.rs    - forgot-password: a short-lived emailed code
//!   notify.rs   - sends a message (email or SMS) through the gateway at NOTIFY_URL
//!   cards.rs    - credit/debit card payments via the provider's checkout + signed webhook
//!   upi.rs      - UPI links, QR codes, signature checks
//!   payments.rs - UPI payment sessions and safe confirmation
//!   receivables.rs - money customers owe the bank (lost disputes), collected from balances
//!   review.rs   - the shape of "things a person must look at"
//!   audit.rs    - append-only record of every admin action
//!   ratelimit.rs, metrics.rs, worker.rs - flood protection, monitoring, background jobs
//!   routes/     - the HTTP endpoints, one file per area (see routes/mod.rs)
//!   api_v1.rs   - the /v1 API for client companies; tenant/ and rails/ hold what it uses
//!   ../migrations/*.sql - the database tables
//!
//! Commands:
//!   bank_backend               run the server
//!   bank_backend verify        read-only integrity check of the ledger (used by the restore drill);
//!                              prints the result as JSON, exit code 1 if anything is wrong
//!   bank_backend rotate-secrets re-lock every two-factor secret with the current SECRET_ENCRYPTION_KEY (see secretbox.rs)
//!   bank_backend healthcheck   exit 0 if the local server answers /health (used by Docker)
//!
//! Settings (environment variables). Any secret can instead be put in a file and given as
//! NAME_FILE=/run/secrets/name (Docker and Kubernetes secrets), so it never sits in the environment.
//!   DATABASE_URL          PostgreSQL connection string        (required)
//!   LOG_FORMAT            "json" for log collectors, else readable text
//!   PLATFORM_MASTER_KEY   32+ chars; turns on the client (tenant) API and derives webhook secrets
//!   ALLOW_HTTP_WEBHOOKS   "true" for DEVELOPMENT only: allows http and private addresses
//!   CORS_ALLOWED_ORIGINS  comma-separated browser app addresses allowed to call the API, e.g. https://app.example.com
//!   TRUST_PROXY           "true" only when behind your own TLS proxy (reads X-Forwarded-For)
//!   ANCHOR_INTERVAL_SECS  how often to record and verify the chain   (default 3600)
//!   AUTO_RECOVERY         "true" to collect receivables from balances automatically (default off)
//!   RECOVERY_INTERVAL_SECS                                       (default 300)
//!   ALLOW_INVALID_CHAIN   "true" to start even if the chain fails verification (never in production)
//!   BIND                  address to listen on                (default 127.0.0.1)
//!   PORT                  port                                (default 8080)
//!   UPI_VPA               merchant UPI address                (UPI is off if unset)
//!   UPI_NAME              merchant display name               (default "Merchant")
//!   RAZORPAY_KEY_ID / RAZORPAY_KEY_SECRET / RAZORPAY_WEBHOOK_SECRET
//!                         card payments (all three; cards are off if any is unset)
//!   RAZORPAY_API_BASE     provider API address                (default https://api.razorpay.com)
//!   CONFIRMATION_SECRET   shared HMAC secret, 32+ chars       (confirmations are off if unset)
//!   ADMIN_TOKEN           admin bearer token, 32+ chars       (admin endpoints are off if unset)
//!   SECRET_ENCRYPTION_KEY_PREVIOUS  older key(s), comma-separated, kept only to unlock during a rotation
//!   SECRET_ENCRYPTION_KEY 64 hex characters (32 bytes): locks two-factor secrets in the database; unset = plain text
//!   NOTIFY_URL            where password-reset messages are POSTed (and NOTIFY_TOKEN, an optional bearer token);
//!                         unset = messages only go to the log, for development

mod api_v1;
mod audit;
mod auth;
mod bank;
mod cards;
mod chain;
mod controls;
mod currency;
mod errors;
mod metrics;
mod models;
mod notify;
mod operators;
mod payments;
mod pdf;
mod rails;
mod ratelimit;
mod receivables;
mod reset;
mod review;
mod routes;
mod secretbox;
mod security;
mod tenant;
#[cfg(test)]
mod testutil;
mod ui;
mod upi;
mod webhooks;
mod worker;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::EnvFilter;

use metrics::Metrics;
use ratelimit::RateLimiter;
use routes::AppState;
use worker::WorkerConfig;

const MIN_SECRET_LEN: usize = 32;

/// Print a clear message and stop. Used for bad configuration at startup,
/// before the logger exists or when logging cannot help.
fn fail(message: String) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}

/// Read a setting from NAME, or from the file named by NAME_FILE. Empty counts as unset.
fn env(name: &str) -> Option<String> {
    let value = match std::env::var(format!("{name}_FILE")) {
        Ok(path) => match std::fs::read_to_string(&path) {
            Ok(text) => Some(text.trim().to_string()),
            Err(e) => fail(format!("{name}_FILE points to {path}, which cannot be read: {e}")),
        },
        Err(_) => std::env::var(name).ok(),
    };
    value.filter(|v| !v.is_empty())
}

fn flag(name: &str) -> bool {
    env(name).is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

fn seconds(name: &str, default: u64) -> Duration {
    Duration::from_secs(env(name).and_then(|v| v.parse().ok()).filter(|n| *n > 0).unwrap_or(default))
}

/// Read a secret and refuse weak ones.
fn secret(name: &str) -> Option<String> {
    let value = env(name)?;
    if value.len() < MIN_SECRET_LEN {
        fail(format!("{name} must be at least {MIN_SECRET_LEN} characters; refusing to start"));
    }
    Some(value)
}

/// Resolves when the process is asked to stop (Ctrl-C, or SIGTERM from Docker/Kubernetes).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    tracing::info!("shutting down");
}

/// `bank_backend verify`: check a database without changing it.
async fn verify_command() -> ! {
    let database_url = env("DATABASE_URL").unwrap_or_else(|| fail("DATABASE_URL is required".into()));
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .unwrap_or_else(|e| fail(format!("could not connect to the database: {e}")));
    let status = bank::Bank::open(pool)
        .verify_chain()
        .await
        .unwrap_or_else(|e| fail(format!("could not verify the ledger: {e}")));
    println!("{}", serde_json::to_string(&status).unwrap_or_default());
    std::process::exit(if status.valid { 0 } else { 1 });
}

/// `bank_backend healthcheck`: ask the local server for /health, no extra tools needed in the image.
async fn healthcheck_command() -> ! {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let port = env("PORT").unwrap_or_else(|| "8080".to_string());
    let attempt = async {
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await.ok()?;
        stream.write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n").await.ok()?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.ok()?;
        reply.starts_with("HTTP/1.0 200").then_some(()).or_else(|| reply.starts_with("HTTP/1.1 200").then_some(()))
    };
    let healthy = tokio::time::timeout(Duration::from_secs(3), attempt).await.ok().flatten().is_some();
    std::process::exit(if healthy { 0 } else { 1 });
}

/// `SECRET_ENCRYPTION_KEY` locks new secrets. `SECRET_ENCRYPTION_KEY_PREVIOUS` (comma-separated, may be empty) holds
/// older keys that may still be needed to unlock secrets during a rotation.
fn secret_box_from_env() -> Option<secretbox::SecretBox> {
    let current = secret("SECRET_ENCRYPTION_KEY")?;
    let previous_text = secret("SECRET_ENCRYPTION_KEY_PREVIOUS").unwrap_or_default();
    let previous: Vec<&str> = previous_text.split(',').map(str::trim).filter(|k| !k.is_empty()).collect();
    Some(
        secretbox::SecretBox::with_previous(&current, &previous)
            .unwrap_or_else(|e| fail(format!("an encryption key {e} (make one with: openssl rand -hex 32)"))),
    )
}

/// `bank_backend rotate-secrets`: re-lock every two-factor secret with the current key, then print the counts.
/// Run it after changing `SECRET_ENCRYPTION_KEY` (and keeping the old key in `..._PREVIOUS`). When it reports
/// `failed: 0` you may drop the old key.
async fn rotate_secrets_command() -> ! {
    let secrets = secret_box_from_env().unwrap_or_else(|| fail("SECRET_ENCRYPTION_KEY is required".into()));
    let url = env("DATABASE_URL").unwrap_or_else(|| fail("DATABASE_URL is required".into()));
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap_or_else(|e| fail(format!("could not connect: {e}")));
    let auth = auth::Auth::new(pool).unwrap_or_else(|e| fail(format!("could not start: {e}"))).with_secret_box(secrets);
    match auth.rotate_two_factor_secrets().await {
        Ok((rotated, already_current, failed)) => {
            println!("re-locked: {rotated}, already current: {already_current}, failed: {failed}");
            std::process::exit(if failed == 0 { 0 } else { 1 });
        }
        Err(e) => fail(format!("rotation failed: {e}")),
    }
}

#[tokio::main]
async fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("verify") => verify_command().await,
        Some("healthcheck") => healthcheck_command().await,
        Some("rotate-secrets") => rotate_secrets_command().await,
        Some(other) => {
            fail(format!("unknown command {other:?}; use no argument, `verify`, `healthcheck` or `rotate-secrets`"))
        }
        None => {}
    }

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if env("LOG_FORMAT").is_some_and(|f| f.eq_ignore_ascii_case("json")) {
        tracing_subscriber::fmt().json().with_env_filter(filter).init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let database_url = env("DATABASE_URL").unwrap_or_else(|| fail("DATABASE_URL is required".into()));
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(5))
        // A runaway query must not hold locks on customers' money forever.
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = '15s'").execute(&mut *conn).await?;
                sqlx::query("SET idle_in_transaction_session_timeout = '30s'").execute(&mut *conn).await?;
                Ok(())
            })
        })
        .connect(&database_url)
        .await
        .unwrap_or_else(|e| fail(format!("could not connect to the database: {e}")));
    sqlx::migrate!().run(&pool).await.unwrap_or_else(|e| fail(format!("database migration failed: {e}")));

    let bank = bank::Bank::new(pool.clone()).await.unwrap_or_else(|e| fail(format!("could not start the bank: {e}")));
    let mut auth = auth::Auth::new(pool.clone()).unwrap_or_else(|e| fail(format!("could not start login: {e}")));
    match secret_box_from_env() {
        Some(secrets) => {
            tracing::info!(key_id = secrets.current_id(), "two-factor secrets are locked with this key");
            auth = auth.with_secret_box(secrets);
        }
        None => tracing::warn!(
            "SECRET_ENCRYPTION_KEY is not set: two-factor secrets are stored as plain text in the database"
        ),
    }
    let metrics = Arc::new(Metrics::new());

    // Never start on top of a ledger that fails its own integrity check.
    let status = bank.verify_chain().await.unwrap_or_else(|e| fail(format!("could not verify the ledger: {e}")));
    metrics.set_chain_ok(status.valid);
    if !status.valid {
        tracing::error!(first_bad_block = ?status.first_bad_block, first_bad_anchor = ?status.first_bad_anchor, "ledger integrity check FAILED");
        if !flag("ALLOW_INVALID_CHAIN") {
            fail("the ledger failed verification; refusing to start (see the log, restore from a backup, or set ALLOW_INVALID_CHAIN=true for forensic work)".into());
        }
    }
    tracing::info!(blocks = status.blocks, anchors_checked = status.anchors_checked, "ledger verified");

    let payments = env("UPI_VPA").map(|vpa| {
        let name = env("UPI_NAME").unwrap_or_else(|| "Merchant".to_string());
        payments::Payments::new(pool.clone(), bank.clone(), &vpa, &name)
            .unwrap_or_else(|e| fail(format!("UPI_VPA is not valid: {e}")))
    });

    let cards = match (env("RAZORPAY_KEY_ID"), env("RAZORPAY_KEY_SECRET"), secret("RAZORPAY_WEBHOOK_SECRET")) {
        (Some(key_id), Some(key_secret), Some(webhook_secret)) => {
            let config = cards::CardConfig {
                key_id,
                key_secret,
                webhook_secret: webhook_secret.into_bytes(),
                api_base: env("RAZORPAY_API_BASE").unwrap_or_else(|| "https://api.razorpay.com".to_string()),
            };
            Some(
                cards::Cards::new(pool.clone(), bank.clone(), config)
                    .unwrap_or_else(|e| fail(format!("could not start card payments: {e}"))),
            )
        }
        _ => None,
    };

    let platform = secret("PLATFORM_MASTER_KEY").map(|key| {
        let key = key.into_bytes();
        let allow_http = flag("ALLOW_HTTP_WEBHOOKS");
        if allow_http {
            tracing::warn!(
                "ALLOW_HTTP_WEBHOOKS is on: webhooks may go to http and private addresses (development only)"
            );
        }
        let platform =
            tenant::Platform::new(pool.clone(), bank.clone(), key, Arc::new(rails::Rails::new()), allow_http);
        let sender = webhooks::Webhooks::new(pool.clone(), platform.master_key(), allow_http)
            .unwrap_or_else(|e| fail(format!("could not start webhook delivery: {e}")));
        (platform, sender)
    });

    worker::spawn(
        bank.clone(),
        metrics.clone(),
        WorkerConfig {
            anchor_every: seconds("ANCHOR_INTERVAL_SECS", 3600),
            recovery_every: flag("AUTO_RECOVERY").then(|| seconds("RECOVERY_INTERVAL_SECS", 300)),
            platform: platform.clone(),
        },
    );

    let notifier = notify::Notifier::new(env("NOTIFY_URL"), secret("NOTIFY_TOKEN"));
    if !notifier.is_configured() {
        tracing::warn!("NOTIFY_URL is not set: password-reset codes are written to the server log (development only)");
    }

    let state = AppState {
        bank,
        auth: Arc::new(auth),
        payments,
        cards,
        platform: platform.map(|(p, _)| p),
        confirmation_secret: secret("CONFIRMATION_SECRET").map(|s| Arc::new(s.into_bytes())),
        admin_token: secret("ADMIN_TOKEN").map(Arc::new),
        metrics,
        notifier: Arc::new(notifier),
        limiter: Arc::new(RateLimiter::new()),
        trust_proxy: flag("TRUST_PROXY"),
        cors_origins: Arc::new(
            env("CORS_ALLOWED_ORIGINS")
                .map(|list| {
                    list.split(',')
                        .map(|o| o.trim().trim_end_matches('/').to_string())
                        .filter(|o| !o.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        ),
    };

    let bind = env("BIND").unwrap_or_else(|| "127.0.0.1".to_string());
    let port = env("PORT").unwrap_or_else(|| "8080".to_string());
    let addr = format!("{bind}:{port}");
    let listener =
        tokio::net::TcpListener::bind(&addr).await.unwrap_or_else(|e| fail(format!("could not listen on {addr}: {e}")));

    tracing::info!("bank_backend listening on http://{addr}");
    axum::serve(listener, routes::router(state).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .unwrap_or_else(|e| fail(format!("server crashed: {e}")));
}
