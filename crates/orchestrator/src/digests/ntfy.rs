// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Publishes push digests to the operator's ntfy server (ureq, rustls with the platform verifier).
//!
//! Messages go to ntfy's JSON publishing endpoint, the server's root URL, so that titles and
//! bodies need no header encoding. Credentials are sent only to the configured server: redirects
//! are not followed and proxy environment variables are ignored. A message counts as accepted only
//! when the server answers with ntfy's JSON reply naming the new message's ID, or when a success
//! reply breaks off: ntfy answers only once the message is published.

use std::time::Duration;

use artidezi_config::model::NtfyNotifications;
use base64::Engine as _;

use super::push::NtfyMessage;
use super::render::plain;
use super::{DigestMessage, SendError, Transport};
use crate::{OrchestratorError, Result};

/// The longest reply read from the server. ntfy's reply repeats the message, a few kilobytes at
/// most; a longer one comes from another site.
const REPLY_LIMIT: u64 = 65_536;

pub struct NtfyClient {
    agent: ureq::Agent,
    url: String,
    authorization: String,
}

impl std::fmt::Debug for NtfyClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NtfyClient")
            .field("url", &self.url)
            .field("authorization", &"[redacted]")
            .finish()
    }
}

/// How the client authenticates, from the secrets that configuration names.
pub enum NtfyCredentials {
    /// An access token, sent as a bearer token.
    Token(String),
    Basic {
        username: String,
        password: String,
    },
}

impl NtfyClient {
    /// Builds the client from validated configuration and the secret its `token_ref` or
    /// `password_ref` names.
    pub fn new(settings: &NtfyNotifications, credentials: NtfyCredentials) -> Result<Self> {
        let authorization = match credentials {
            NtfyCredentials::Token(token) => {
                let token = token.trim();
                if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err(OrchestratorError::Invalid(
                        "ntfy token: must be one line of printable characters".into(),
                    ));
                }
                format!("Bearer {token}")
            }
            NtfyCredentials::Basic { username, password } => {
                let password = password.trim_end_matches(['\r', '\n']);
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(format!("{username}:{password}"))
                )
            }
        };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(u64::from(
                settings.timeout_seconds,
            ))))
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .user_agent(format!("ArtiDezi/{}", artidezi_contract::app_version()))
            // The system's trust store, so a server behind a private certificate authority works.
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            // Credentials go to the configured server directly, never through `HTTPS_PROXY`.
            .proxy(None)
            .build()
            .into();
        Ok(Self {
            agent,
            url: format!("{}/", settings.base_url.trim_end_matches('/')),
            authorization,
        })
    }

    /// Publishes one message. `Ok` means the server accepted it.
    pub fn publish(&self, message: &NtfyMessage) -> std::result::Result<(), SendError> {
        let body = serde_json::to_string(message).map_err(|error| SendError {
            message: format!("cannot encode the message: {error}"),
            permanent: true,
        })?;
        let mut response = self
            .agent
            .post(&self.url)
            .header("Authorization", &self.authorization)
            .header("Content-Type", "application/json")
            .send(body.as_str())
            .map_err(|error| SendError {
                message: format!("the ntfy server could not be reached: {error}"),
                permanent: false,
            })?;
        let status = response.status().as_u16();
        let reply = response
            .body_mut()
            .with_config()
            .limit(REPLY_LIMIT)
            // Text in another encoding is a reply too, not a reply that broke off.
            .lossy_utf8(true)
            .read_to_string();
        if (200..300).contains(&status) {
            let not_ntfy = || SendError {
                message: format!(
                    "the server answered HTTP {status} without an ntfy message ID; check that base_url points to the ntfy server"
                ),
                permanent: true,
            };
            let reply = match reply {
                Ok(reply) => reply,
                // Longer than any ntfy reply: a page of another site.
                Err(ureq::Error::BodyExceedsLimit(_)) => return Err(not_ntfy()),
                // ntfy sends its success status only after publishing, so the message is out: a
                // retry would push it twice. A wrong host name that breaks off is caught on the
                // next message.
                Err(error) => {
                    tracing::warn!(
                        status,
                        "the ntfy server's reply broke off after it accepted the digest: {error}"
                    );
                    return Ok(());
                }
            };
            // ntfy answers `{"id":"…","time":…,"event":"message",…}`. Anything else, such as a
            // sign-in page or another site on a wrong host name, did not publish the message.
            let published = serde_json::from_str::<serde_json::Value>(&reply)
                .ok()
                .as_ref()
                .and_then(|value| value.get("id")?.as_str())
                .is_some_and(|id| !id.is_empty());
            return if published { Ok(()) } else { Err(not_ntfy()) };
        }
        let json = reply
            .ok()
            .and_then(|reply| serde_json::from_str::<serde_json::Value>(&reply).ok());
        // ntfy explains refusals as `{"code":40301,"http":403,"error":"forbidden",...}`.
        let detail = json
            .as_ref()
            .and_then(|value| value.get("error")?.as_str().map(plain))
            .map(|detail| format!(": {}", detail.chars().take(200).collect::<String>()))
            .unwrap_or_default();
        Err(SendError {
            message: format!("the ntfy server did not accept the digest (HTTP {status}{detail})"),
            // Rate limits, timeouts and server errors pass; other refusals, such as rejected
            // credentials or a topic the account may not write to, need the operator.
            permanent: !(status == 408 || status == 429 || status >= 500),
        })
    }
}

impl Transport for NtfyClient {
    fn send(&self, message: &DigestMessage) -> std::result::Result<(), SendError> {
        match message {
            DigestMessage::Ntfy(message) => self.publish(message),
            DigestMessage::Email(_) => Err(SendError {
                message: "email is not sent through ntfy".into(),
                permanent: true,
            }),
        }
    }
}
