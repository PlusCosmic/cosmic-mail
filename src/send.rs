//! Plain-text message construction and authenticated SMTP submission.

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use lettre::message::{header::ContentType, Mailbox};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::accounts::{self, Account, AccountKind};
use crate::sync::imap::normalize_message_id;
use crate::wire::SendMessageInput;

/// Maximum number of Message-IDs retained in an outgoing `References` header.
/// Overlong threads keep the thread root plus the most recent entries.
const MAX_REFERENCES: usize = 32;

/// Trusted threading headers resolved from the parent message in SQLite.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplyHeaders {
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

/// Build and submit a message, returning its formatted RFC 5322 bytes (with
/// `Bcc` already stripped) so generic IMAP accounts can `APPEND` the exact same
/// copy to their `Sent` folder. Credentials are resolved only after all user
/// input validates.
pub async fn send(
    account: &Account,
    input: &SendMessageInput,
    reply: &ReplyHeaders,
) -> Result<Vec<u8>> {
    let message = build_message(account, input, reply)?;
    let raw = message.formatted();
    let (credentials, mechanisms) = match account.kind {
        AccountKind::Imap => (
            Credentials::new(
                account.username.clone(),
                accounts::get_imap_password(&account.id)?,
            ),
            vec![Mechanism::Plain, Mechanism::Login],
        ),
        AccountKind::Gmail => (
            Credentials::new(
                account.username.clone(),
                crate::auth::oauth::access_token(&account.id)
                    .await
                    .context("obtaining Gmail access token")?,
            ),
            vec![Mechanism::Xoauth2],
        ),
    };

    let builder = if account.smtp_port == 465 {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&account.smtp_host)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&account.smtp_host)
    }
    .with_context(|| format!("configuring SMTP server {}", account.smtp_host))?;
    let mailer = builder
        .port(account.smtp_port)
        .credentials(credentials)
        .authentication(mechanisms)
        .build();

    mailer
        .send(message)
        .await
        .with_context(|| format!("sending message through {}", account.smtp_host))?;
    Ok(raw)
}

fn build_message(
    account: &Account,
    input: &SendMessageInput,
    reply: &ReplyHeaders,
) -> Result<Message> {
    let from_address = account
        .email
        .parse()
        .context("parsing the sending account address")?;
    let from_name = (!account.display_name.trim().is_empty()).then(|| account.display_name.clone());
    let mut builder = Message::builder()
        .from(Mailbox::new(from_name, from_address))
        .message_id(Some(generate_message_id(&account.email)))
        .subject(input.subject.clone());

    let mut recipient_count = 0;
    for raw in &input.to_addrs {
        builder = builder.to(parse_recipient(raw)?);
        recipient_count += 1;
    }
    for raw in &input.cc_addrs {
        builder = builder.cc(parse_recipient(raw)?);
        recipient_count += 1;
    }
    for raw in &input.bcc_addrs {
        builder = builder.bcc(parse_recipient(raw)?);
        recipient_count += 1;
    }
    if recipient_count == 0 {
        bail!("add at least one recipient");
    }

    if let Some(parent_id) = reply.in_reply_to.as_deref().and_then(normalize_message_id) {
        builder = builder.in_reply_to(parent_id);
    }
    if let Some(references) = build_references(&reply.references, reply.in_reply_to.as_deref()) {
        builder = builder.references(references);
    }

    builder
        .header(ContentType::TEXT_PLAIN)
        .body(input.body_text.clone())
        .context("building outgoing message")
}

/// Generate a globally unique RFC 5322 Message-ID using the sender's domain
/// (so we never leak the local machine's hostname and so SMTP + IMAP `Sent`
/// copies carry the exact same `Message-ID`).
fn generate_message_id(sender_email: &str) -> String {
    let domain = sender_email
        .trim()
        .rsplit_once('@')
        .map(|(_, d)| d.trim())
        .filter(|d| {
            !d.is_empty()
                && !d
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || c == '<' || c == '>')
        })
        .unwrap_or("cosmic-mail.local");
    format!("<{}@{domain}>", uuid::Uuid::new_v4())
}

/// Assemble the outgoing `References` header value per RFC 5322 §3.6.4:
/// ancestor IDs in order, followed by the direct parent ID, all normalized to
/// `<id>`, deduplicated, and capped to [`MAX_REFERENCES`] (retaining the thread
/// root plus the most recent ancestors).
fn build_references(ancestors: &[String], parent: Option<&str>) -> Option<String> {
    let parent_norm = parent.and_then(normalize_message_id);
    let mut seen = HashSet::new();
    let mut chain = Vec::new();

    for raw in ancestors {
        let Some(id) = normalize_message_id(raw) else {
            continue;
        };
        if parent_norm.as_deref() == Some(id.as_str()) {
            // Defer parent so it always lands at the end of the chain.
            continue;
        }
        if seen.insert(id.clone()) {
            chain.push(id);
        }
    }
    if let Some(parent_id) = parent_norm {
        if seen.insert(parent_id.clone()) {
            chain.push(parent_id);
        }
    }

    if chain.is_empty() {
        return None;
    }
    if chain.len() > MAX_REFERENCES {
        let root = chain[0].clone();
        let tail_start = chain.len() - (MAX_REFERENCES - 1);
        let mut trimmed = Vec::with_capacity(MAX_REFERENCES);
        trimmed.push(root);
        trimmed.extend_from_slice(&chain[tail_start..]);
        chain = trimmed;
    }
    Some(chain.join(" "))
}

fn parse_recipient(raw: &str) -> Result<Mailbox> {
    let value = raw.trim();
    if value.is_empty() {
        bail!("recipient address cannot be empty");
    }
    value
        .parse()
        .with_context(|| format!("invalid recipient address: {value}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            id: "account".into(),
            email: "me@example.com".into(),
            display_name: "Cosmic User".into(),
            kind: AccountKind::Imap,
            imap_host: "imap.example.com".into(),
            imap_port: 993,
            imap_tls: crate::accounts::ImapTls::Implicit,
            smtp_host: "smtp.example.com".into(),
            smtp_port: 587,
            username: "me@example.com".into(),
        }
    }

    fn input() -> SendMessageInput {
        SendMessageInput {
            account_id: "account".into(),
            to_addrs: vec!["Recipient <to@example.com>".into()],
            cc_addrs: vec!["cc@example.com".into()],
            bcc_addrs: vec!["hidden@example.com".into()],
            subject: "Hello".into(),
            body_text: "Plain body".into(),
            reply_to_message_id: None,
        }
    }

    #[test]
    fn builds_plain_message_with_message_id_and_hides_bcc_header() {
        let message =
            build_message(&account(), &input(), &ReplyHeaders::default()).expect("build message");
        let formatted = String::from_utf8(message.formatted()).expect("message is utf-8");

        assert!(formatted.contains("From:"));
        assert!(formatted.contains("Cosmic User"));
        assert!(formatted.contains("me@example.com"));
        assert!(formatted.contains("Message-ID: <"));
        assert!(formatted.contains("@example.com>"));
        assert!(formatted.contains("To:"));
        assert!(formatted.contains("Recipient"));
        assert!(formatted.contains("to@example.com"));
        assert!(formatted.contains("Cc: cc@example.com"));
        assert!(formatted.contains("Subject: Hello"));
        assert!(formatted.contains("Content-Type: text/plain"));
        assert!(formatted.ends_with("Plain body"));
        assert!(!formatted.contains("Bcc:"));
        assert_eq!(message.envelope().to().len(), 3);
    }

    #[test]
    fn adds_direct_parent_reply_headers() {
        let reply = ReplyHeaders {
            in_reply_to: Some("<parent@example.com>".into()),
            references: Vec::new(),
        };
        let message = build_message(&account(), &input(), &reply).expect("build reply");
        let formatted = String::from_utf8(message.formatted()).expect("message is utf-8");

        assert!(formatted.contains("In-Reply-To: <parent@example.com>"));
        assert!(formatted.contains("References: <parent@example.com>"));
    }

    #[test]
    fn builds_full_references_chain_preserving_order_and_placing_parent_last() {
        let reply = ReplyHeaders {
            in_reply_to: Some("<parent@example.com>".into()),
            references: vec![
                "<root@example.com>".into(),
                "mid@example.com".into(),
                "<parent@example.com>".into(),
                "<root@example.com>".into(),
            ],
        };
        let message = build_message(&account(), &input(), &reply).expect("build reply");
        let formatted = String::from_utf8(message.formatted()).expect("message is utf-8");

        assert!(formatted.contains("In-Reply-To: <parent@example.com>"));
        assert!(formatted
            .contains("References: <root@example.com> <mid@example.com> <parent@example.com>"));
    }

    #[test]
    fn trims_overlong_references_chain_keeping_root_and_most_recent() {
        let ancestors: Vec<String> = (0..40).map(|i| format!("<m{i}@example.com>")).collect();
        let built = build_references(&ancestors, Some("<parent@example.com>")).expect("references");
        let parts: Vec<&str> = built.split(' ').collect();
        assert_eq!(parts.len(), MAX_REFERENCES);
        assert_eq!(parts.first().copied(), Some("<m0@example.com>"));
        assert_eq!(parts.last().copied(), Some("<parent@example.com>"));
        assert_eq!(parts[1], "<m10@example.com>");
    }

    #[test]
    fn rejects_missing_or_invalid_recipients() {
        let mut no_recipients = input();
        no_recipients.to_addrs.clear();
        no_recipients.cc_addrs.clear();
        no_recipients.bcc_addrs.clear();
        assert!(build_message(&account(), &no_recipients, &ReplyHeaders::default()).is_err());

        let mut invalid = input();
        invalid.to_addrs = vec!["not an address".into()];
        assert!(build_message(&account(), &invalid, &ReplyHeaders::default()).is_err());
    }

    #[test]
    fn omits_unsafe_reply_header() {
        let reply = ReplyHeaders {
            in_reply_to: Some("<parent@example.com>\r\nBcc: attacker@example.com".into()),
            references: vec![
                "<root@example.com>".into(),
                "<bad\r\nX-Inject: 1@example.com>".into(),
            ],
        };
        let message = build_message(&account(), &input(), &reply).expect("build message");
        let formatted = String::from_utf8(message.formatted()).expect("message is utf-8");
        assert!(!formatted.contains("In-Reply-To:"));
        assert!(!formatted.contains("attacker@example.com"));
        assert!(!formatted.contains("X-Inject"));
        assert!(formatted.contains("References: <root@example.com>"));
    }
}
