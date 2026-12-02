//! Sending a message to a person (an email or an SMS) without this program knowing which company delivers it.
//!
//! Set `NOTIFY_URL` to an HTTPS endpoint that you run (or a mail/SMS gateway adapter). For every message we POST
//! `{"channel":"email","to":"...","subject":"...","text":"..."}` and treat any 2xx answer as sent. Set
//! `NOTIFY_TOKEN` to add an `Authorization: Bearer ...` header.
//!
//! With no `NOTIFY_URL` we only write the message into the server log. That is for development: the log would
//! then contain one-time codes, so never leave it that way in production (the server says so at start-up).

use std::time::Duration;

#[derive(Clone)]
pub struct Notifier {
    url: Option<String>,
    token: Option<String>,
    http: reqwest::Client,
}

impl Notifier {
    pub fn new(url: Option<String>, token: Option<String>) -> Notifier {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Notifier { url, token, http }
    }

    /// True when messages really leave the server.
    pub fn is_configured(&self) -> bool {
        self.url.is_some()
    }

    /// Send one message. Errors are logged, never shown to the caller, because the reset page must answer the same
    /// way whether or not an email was sent.
    pub async fn send(&self, channel: &str, to: &str, subject: &str, text: &str) {
        let Some(url) = &self.url else {
            tracing::warn!(channel, to, subject, text, "NOTIFY_URL is not set: message only written to the log");
            return;
        };
        let mut request = self.http.post(url).json(&serde_json::json!({
            "channel": channel, "to": to, "subject": subject, "text": text,
        }));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        match request.send().await {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => tracing::error!(status = r.status().as_u16(), "the message gateway refused a message"),
            Err(e) => tracing::error!(error = %e, "could not reach the message gateway"),
        }
    }
}
