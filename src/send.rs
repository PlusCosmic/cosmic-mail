//! Plain-text message construction (with optional MIME attachments) and
//! authenticated SMTP submission.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{bail, Context, Result};
use lettre::address::Envelope;
use lettre::message::{header::ContentType, Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::accounts::{self, Account, AccountKind};
use crate::sync::imap::normalize_message_id;
use crate::wire::{Draft, SendMessageInput};

/// Maximum total raw size across all attachments on one outgoing message (25 MiB).
pub const MAX_ATTACHMENTS_BYTES: u64 = 25 * 1024 * 1024;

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
    build_message_with_limit(account, input, reply, MAX_ATTACHMENTS_BYTES)
}

fn build_message_with_limit(
    account: &Account,
    input: &SendMessageInput,
    reply: &ReplyHeaders,
    max_attachments_bytes: u64,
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

    if input.attachments.is_empty() {
        return builder
            .header(ContentType::TEXT_PLAIN)
            .body(input.body_text.clone())
            .context("building outgoing message");
    }

    let attachments = load_attachments(&input.attachments, max_attachments_bytes)?;
    let mut mixed = MultiPart::mixed().singlepart(SinglePart::plain(input.body_text.clone()));
    for (filename, content_type, bytes) in attachments {
        mixed = mixed.singlepart(Attachment::new(filename).body(bytes, content_type));
    }
    builder
        .multipart(mixed)
        .context("building outgoing multipart message")
}

/// Validate and read outgoing attachment files under a total raw-bytes cap.
fn load_attachments(
    paths: &[String],
    max_total_bytes: u64,
) -> Result<Vec<(String, ContentType, Vec<u8>)>> {
    // First pass: check metadata before reading any bytes into memory.
    let mut planned_total: u64 = 0;
    for raw_path in paths {
        let path = Path::new(raw_path);
        let meta = std::fs::metadata(path)
            .with_context(|| format!("could not read attachment {}", display_filename(path)))?;
        if !meta.is_file() {
            bail!(
                "attachment is not a regular file: {}",
                display_filename(path)
            );
        }
        planned_total = planned_total.saturating_add(meta.len());
        if planned_total > max_total_bytes {
            bail!(
                "Attachments exceed the {} MB limit",
                max_total_bytes / (1024 * 1024)
            );
        }
    }

    // Second pass: read bytes and re-check total in case a file grew.
    let mut actual_total: u64 = 0;
    let mut out = Vec::with_capacity(paths.len());
    for raw_path in paths {
        let path = Path::new(raw_path);
        let name = sanitized_attachment_name(path);
        let content_type = content_type_for_path(path)?;
        let bytes =
            std::fs::read(path).with_context(|| format!("could not read attachment {name}"))?;
        actual_total = actual_total.saturating_add(bytes.len() as u64);
        if actual_total > max_total_bytes {
            bail!(
                "Attachments exceed the {} MB limit",
                max_total_bytes / (1024 * 1024)
            );
        }
        out.push((name, content_type, bytes));
    }
    Ok(out)
}

fn display_filename(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}

fn sanitized_attachment_name(path: &Path) -> String {
    let raw = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '"'))
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        "attachment".to_string()
    } else {
        cleaned
    }
}

fn content_type_for_path(path: &Path) -> Result<ContentType> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let mime = match ext.as_deref() {
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("txt" | "log") => "text/plain; charset=utf-8",
        Some("md") => "text/markdown; charset=utf-8",
        Some("csv") => "text/csv; charset=utf-8",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("zip") => "application/zip",
        Some("gz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("7z") => "application/x-7z-compressed",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("ppt") => "application/vnd.ms-powerpoint",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("ics") => "text/calendar; charset=utf-8",
        Some("eml") => "message/rfc822",
        _ => "application/octet-stream",
    };
    ContentType::parse(mime)
        .or_else(|_| ContentType::parse("application/octet-stream"))
        .context("parsing attachment Content-Type")
}

/// Build raw RFC 5322 bytes for an IMAP `\Drafts` `APPEND`.
///
/// Unlike [`send`], a draft may have zero or partially typed recipients (invalid
/// addresses are skipped rather than failing the save) and keeps its `Bcc`
/// header so Bcc recipients survive resuming on another device. Uses the
/// draft's stable `message_id` so IMAP sync can locate the appended UID.
pub fn build_draft_rfc822(
    account: &Account,
    draft: &Draft,
    reply: &ReplyHeaders,
) -> Result<Vec<u8>> {
    let from_address: lettre::Address = account
        .email
        .parse()
        .context("parsing the sending account address")?;
    let from_name = (!account.display_name.trim().is_empty()).then(|| account.display_name.clone());
    let msg_id = normalize_message_id(&draft.message_id)
        .unwrap_or_else(|| generate_message_id(&account.email));
    // Supply a placeholder SMTP envelope so lettre accepts drafts with zero
    // recipients; `Message::formatted()` writes only headers + body.
    let placeholder_envelope =
        Envelope::new(Some(from_address.clone()), vec![from_address.clone()])
            .context("building draft envelope")?;

    let mut builder = Message::builder()
        .from(Mailbox::new(from_name, from_address))
        .message_id(Some(msg_id))
        .subject(draft.subject.clone())
        .keep_bcc()
        .envelope(placeholder_envelope);

    for raw in &draft.to_addrs {
        if let Ok(mb) = parse_recipient(raw) {
            builder = builder.to(mb);
        }
    }
    for raw in &draft.cc_addrs {
        if let Ok(mb) = parse_recipient(raw) {
            builder = builder.cc(mb);
        }
    }
    for raw in &draft.bcc_addrs {
        if let Ok(mb) = parse_recipient(raw) {
            builder = builder.bcc(mb);
        }
    }

    if let Some(parent_id) = reply.in_reply_to.as_deref().and_then(normalize_message_id) {
        builder = builder.in_reply_to(parent_id);
    }
    if let Some(references) = build_references(&reply.references, reply.in_reply_to.as_deref()) {
        builder = builder.references(references);
    }

    // Best-effort include existing regular attachment files under the size cap.
    let existing_paths: Vec<String> = draft
        .attachments
        .iter()
        .filter(|p| Path::new(p).is_file())
        .cloned()
        .collect();
    let message = if !existing_paths.is_empty() {
        match load_attachments(&existing_paths, MAX_ATTACHMENTS_BYTES) {
            Ok(attachments) => {
                let mut mixed =
                    MultiPart::mixed().singlepart(SinglePart::plain(draft.body_text.clone()));
                for (filename, content_type, bytes) in attachments {
                    mixed = mixed.singlepart(Attachment::new(filename).body(bytes, content_type));
                }
                builder
                    .multipart(mixed)
                    .context("building multipart draft message")?
            }
            Err(_) => builder
                .header(ContentType::TEXT_PLAIN)
                .body(draft.body_text.clone())
                .context("building plain draft message")?,
        }
    } else {
        builder
            .header(ContentType::TEXT_PLAIN)
            .body(draft.body_text.clone())
            .context("building plain draft message")?
    };

    Ok(message.formatted())
}

/// Generate a globally unique RFC 5322 Message-ID using the sender's domain
/// (so we never leak the local machine's hostname and so SMTP + IMAP `Sent`
/// copies carry the exact same `Message-ID`).
pub fn generate_message_id(sender_email: &str) -> String {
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
            attachments: Vec::new(),
            draft_id: None,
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

    #[test]
    fn builds_multipart_message_with_attachments_and_round_trips_via_mail_parser() {
        use mail_parser::{MessageParser, MimeHeaders};

        let dir = tempfile::tempdir().expect("tempdir");
        let pdf_path = dir.path().join("invoice-114.pdf");
        let png_path = dir.path().join("shot.png");
        let pdf_bytes = b"%PDF-1.4\nhello invoice\n";
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-data";
        std::fs::write(&pdf_path, pdf_bytes).expect("write pdf");
        std::fs::write(&png_path, png_bytes).expect("write png");

        let mut msg_in = input();
        msg_in.attachments = vec![
            pdf_path.display().to_string(),
            png_path.display().to_string(),
        ];

        let message =
            build_message(&account(), &msg_in, &ReplyHeaders::default()).expect("build multipart");
        let raw = message.formatted();
        let parsed = MessageParser::default().parse(&raw).expect("parse mime");

        assert_eq!(parsed.body_text(0).as_deref(), Some("Plain body"));
        let atts: Vec<_> = parsed.attachments().collect();
        assert_eq!(atts.len(), 2);
        assert_eq!(atts[0].attachment_name(), Some("invoice-114.pdf"));
        assert_eq!(atts[0].contents(), pdf_bytes);
        assert_eq!(
            atts[0]
                .content_type()
                .map(|c| (c.c_type.as_ref(), c.c_subtype.as_deref())),
            Some(("application", Some("pdf")))
        );
        assert_eq!(atts[1].attachment_name(), Some("shot.png"));
        assert_eq!(atts[1].contents(), png_bytes);
        assert_eq!(
            atts[1]
                .content_type()
                .map(|c| (c.c_type.as_ref(), c.c_subtype.as_deref())),
            Some(("image", Some("png")))
        );
    }

    #[test]
    fn rejects_missing_directory_and_over_limit_attachments() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Directory is rejected.
        let mut with_dir = input();
        with_dir.attachments = vec![dir.path().display().to_string()];
        assert!(build_message(&account(), &with_dir, &ReplyHeaders::default()).is_err());

        // Missing file is rejected.
        let mut missing = input();
        missing.attachments = vec![dir.path().join("nope.txt").display().to_string()];
        assert!(build_message(&account(), &missing, &ReplyHeaders::default()).is_err());

        // Total over size limit is rejected.
        let f1 = dir.path().join("a.bin");
        let f2 = dir.path().join("b.bin");
        std::fs::write(&f1, vec![1u8; 600]).expect("write f1");
        std::fs::write(&f2, vec![2u8; 600]).expect("write f2");
        let mut over = input();
        over.attachments = vec![f1.display().to_string(), f2.display().to_string()];
        let err = build_message_with_limit(&account(), &over, &ReplyHeaders::default(), 1024)
            .expect_err("over limit should fail");
        assert!(err.to_string().contains("exceed"));
    }

    #[test]
    fn builds_draft_rfc822_with_zero_recipients_and_preserves_bcc_and_message_id() {
        let empty_rcpts = Draft {
            id: 1,
            account_id: "account".into(),
            to_addrs: Vec::new(),
            cc_addrs: Vec::new(),
            bcc_addrs: Vec::new(),
            subject: "Work in progress".into(),
            body_text: "Half-written thought".into(),
            reply_to_message_id: None,
            attachments: Vec::new(),
            message_id: "<draft-1@example.com>".into(),
            remote_folder_id: None,
            remote_uid: None,
            updated_at: "2026-11-29T12:00:00Z".into(),
        };
        let raw = build_draft_rfc822(&account(), &empty_rcpts, &ReplyHeaders::default())
            .expect("build zero-recipient draft");
        let text = String::from_utf8(raw).expect("utf-8");
        assert!(text.contains("Message-ID: <draft-1@example.com>"));
        assert!(text.contains("Subject: Work in progress"));
        assert!(text.ends_with("Half-written thought"));

        let mut with_bcc = empty_rcpts;
        with_bcc.to_addrs = vec!["partial-not-an-email".into(), "alice@example.com".into()];
        with_bcc.bcc_addrs = vec!["secret@example.com".into()];
        let raw_bcc = build_draft_rfc822(&account(), &with_bcc, &ReplyHeaders::default())
            .expect("build draft with bcc");
        let text_bcc = String::from_utf8(raw_bcc).expect("utf-8");
        assert!(text_bcc.contains("To: alice@example.com"));
        assert!(text_bcc.contains("Bcc: secret@example.com"));
    }
}
