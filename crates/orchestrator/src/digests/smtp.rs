// SPDX-FileCopyrightText: 2026 Slavi Pantaleev
//
// SPDX-License-Identifier: Apache-2.0

//! Sends digests through the operator's SMTP server (lettre, rustls).

use std::time::Duration;

use artidezi_config::model::{EmailNotifications, SmtpTls};
use lettre::message::header::{ContentType, Header, HeaderName, HeaderValue};
use lettre::message::{Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::Tls;
use lettre::{Address, Message, SmtpTransport, Transport as _};

use super::{DigestEmail, DigestMessage, SendError};
use crate::{OrchestratorError, Result};

/// `Auto-Submitted: auto-generated` (RFC 3834), so that auto-responders stay quiet.
#[derive(Clone)]
struct AutoSubmitted;

impl Header for AutoSubmitted {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("Auto-Submitted")
    }

    fn parse(_: &str) -> std::result::Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self)
    }

    fn display(&self) -> HeaderValue {
        HeaderValue::new(Self::name(), "auto-generated".to_owned())
    }
}

/// `List-Id` (RFC 2919); the value is built from operator configuration only.
#[derive(Clone)]
struct ListId(String);

impl Header for ListId {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("List-Id")
    }

    fn parse(value: &str) -> std::result::Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self(value.to_owned()))
    }

    fn display(&self) -> HeaderValue {
        HeaderValue::new(Self::name(), self.0.clone())
    }
}

pub struct SmtpMailer {
    transport: SmtpTransport,
    from: Mailbox,
}

impl SmtpMailer {
    /// Builds the transport from validated configuration. `password` comes from the secret
    /// named by `password_ref`.
    pub fn new(settings: &EmailNotifications, password: Option<String>) -> Result<Self> {
        let smtp = &settings.smtp;
        let invalid = |error: lettre::transport::smtp::Error| {
            OrchestratorError::Invalid(format!("SMTP settings: {error}"))
        };
        let builder = match smtp.tls {
            SmtpTls::Tls => SmtpTransport::relay(&smtp.host).map_err(invalid)?,
            SmtpTls::Starttls => SmtpTransport::starttls_relay(&smtp.host).map_err(invalid)?,
            SmtpTls::None => SmtpTransport::builder_dangerous(&smtp.host).tls(Tls::None),
        };
        let mut builder = builder
            .port(smtp.port)
            .timeout(Some(Duration::from_secs(u64::from(smtp.timeout_seconds))));
        if let (Some(username), Some(password)) = (&smtp.username, password) {
            builder = builder.credentials(Credentials::new(username.clone(), password));
        }
        let address: Address = settings
            .from_address
            .parse()
            .map_err(|error| OrchestratorError::Invalid(format!("from_address: {error}")))?;
        let name = settings
            .from_name
            .clone()
            .unwrap_or_else(|| "ArtiDezi".to_owned());
        Ok(Self {
            transport: builder.build(),
            from: Mailbox::new(Some(name), address),
        })
    }
}

/// The `From` header with a printable-ASCII display name as plain words or, when it has other
/// characters such as parentheses, a quoted string (RFC 5322, section 3.4); lettre would send any
/// such name as a base64 encoded-word, which spam filters count against plain-ASCII text. `None`
/// leaves the header to lettre: no name, a name that needs an encoded-word (non-ASCII text) and
/// one with `=?`, which some clients decode as an encoded-word even when quoted. Only printable
/// ASCII is written as it is, so a name cannot inject a header line.
fn from_header(from: &Mailbox) -> Option<HeaderValue> {
    let name = from.name.as_deref()?.trim();
    if name.is_empty() || name.contains("=?") || !name.bytes().all(|b| matches!(b, b' '..=b'~')) {
        return None;
    }
    let atext = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b);
    let phrase = if name
        .split(' ')
        .all(|word| !word.is_empty() && word.bytes().all(atext))
    {
        name.to_owned()
    } else {
        let mut quoted = String::with_capacity(name.len() + 2);
        quoted.push('"');
        for c in name.chars() {
            if matches!(c, '"' | '\\') {
                quoted.push('\\');
            }
            quoted.push(c);
        }
        quoted.push('"');
        quoted
    };
    let address: &str = from.email.as_ref();
    // Folds before a word, inside a quoted string too, wherever its line would pass 78 characters
    // ("From:" included): the line break goes before the spaces that precede the word, so unfolding
    // gives the same text back, and every line has a word on it. The first word can move to the
    // second line, after the space lettre writes behind "From:".
    let text = format!("{phrase} <{address}>");
    let mut value = String::new();
    let mut line = "From:".len();
    let mut rest = text.as_str();
    let mut first = true;
    while !rest.is_empty() {
        let word_start = rest.len() - rest.trim_start_matches(' ').len();
        let word_end = rest[word_start..]
            .find(' ')
            .map_or(rest.len(), |end| word_start + end);
        // The first word's space is the one lettre writes.
        let spaces = if first { " " } else { &rest[..word_start] };
        let word = &rest[word_start..word_end];
        if line + spaces.len() + word.len() > 78 {
            value.push_str("\r\n");
            value.push_str(spaces);
            line = 0;
        } else if !first {
            value.push_str(spaces);
        }
        value.push_str(word);
        line += spaces.len() + word.len();
        rest = &rest[word_end..];
        first = false;
    }
    Some(HeaderValue::dangerous_new_pre_encoded(
        HeaderName::new_from_ascii_str("From"),
        // What lettre parses back, for the envelope; it names the same mailbox.
        from.to_string(),
        value,
    ))
}

/// A new `Message-ID` (RFC 5322, section 3.6.4): 128 random bits under the sender's domain, which
/// the operator controls, so that ids stay unique and the receiving filters see a matching domain.
fn message_id(from: &Mailbox) -> std::result::Result<String, SendError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| SendError {
        message: format!("cannot generate a Message-ID: {error}"),
        permanent: false,
    })?;
    Ok(format!(
        "<artidezi.{}@{}>",
        hex::encode(bytes),
        from.email.domain()
    ))
}

/// Builds the MIME message. Header values come from trusted text only, and lettre encodes them.
/// Every message gets its own `Message-ID` and the current `Date`.
pub fn message(from: &Mailbox, email: &DigestEmail) -> std::result::Result<Message, SendError> {
    let permanent = |message: String| SendError {
        message,
        permanent: true,
    };
    let to: Address = email
        .to
        .parse()
        .map_err(|error| permanent(format!("invalid recipient address: {error}")))?;
    let mut builder = Message::builder().from(from.clone());
    if let Some(header) = from_header(from) {
        builder = builder.raw_header(header);
    }
    let mut builder = builder
        .to(Mailbox::new(None, to))
        .subject(email.subject.clone())
        .message_id(Some(message_id(from)?))
        .date_now()
        .header(AutoSubmitted);
    if let Some(list_id) = &email.list_id {
        builder = builder.header(ListId(list_id.clone()));
    }
    builder
        .multipart(
            MultiPart::alternative()
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_PLAIN)
                        .body(email.text.clone()),
                )
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_HTML)
                        .body(email.html.clone()),
                ),
        )
        .map_err(|error| permanent(format!("cannot build the message: {error}")))
}

impl SmtpMailer {
    /// Hands one message to the mail server. `Ok` means the server accepted it.
    pub fn send_email(&self, email: &DigestEmail) -> std::result::Result<(), SendError> {
        let message = message(&self.from, email)?;
        self.transport
            .send(&message)
            .map(|_| ())
            .map_err(|error| SendError {
                message: format!("the mail server did not accept the digest: {error}"),
                permanent: error.is_permanent(),
            })
    }
}

impl super::Transport for SmtpMailer {
    fn send(&self, message: &DigestMessage) -> std::result::Result<(), SendError> {
        match message {
            DigestMessage::Email(email) => self.send_email(email),
            DigestMessage::Ntfy(_) => Err(SendError {
                message: "push messages are not sent by email".into(),
                permanent: true,
            }),
        }
    }
}
