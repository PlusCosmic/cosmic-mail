//! Wire types shared between the backend and frontend.
//!
//! All types serialize with `camelCase` field names to match the TS contract in
//! `docs/ARCHITECTURE.md`.

use serde::{Deserialize, Serialize};

use crate::accounts::ImapTls;
use crate::shipments::Carrier;
use crate::store::{AttachmentRow, DraftRow, FolderRow, MessageRow, ShipmentRow};

/// A mail folder projection.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    pub id: i64,
    pub account_id: String,
    pub name: String,
    pub role: String,
    pub unread_count: i64,
    pub total_count: i64,
    pub cached_count: i64,
    pub history_complete: bool,
}

impl From<FolderRow> for Folder {
    fn from(r: FolderRow) -> Self {
        Folder {
            id: r.id,
            account_id: r.account_id,
            name: r.name,
            role: r.role,
            unread_count: r.unread_count,
            total_count: r.total_count,
            cached_count: r.cached_count,
            history_complete: r.history_complete,
        }
    }
}

/// A message summary as shown in the message list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSummary {
    pub id: i64,
    pub account_id: String,
    pub folder_id: i64,
    pub uid: u32,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub date: String,
    pub snippet: String,
    pub seen: bool,
    pub flagged: bool,
    pub has_attachments: bool,
}

impl MessageSummary {
    /// Build from a DB row plus the owning account id.
    pub fn from_row(r: MessageRow, account_id: String) -> Self {
        MessageSummary {
            id: r.id,
            account_id,
            folder_id: r.folder_id,
            uid: r.uid as u32,
            subject: r.subject,
            from_name: r.from_name,
            from_addr: r.from_addr,
            date: r.date,
            snippet: r.snippet,
            seen: r.seen,
            flagged: r.flagged,
            has_attachments: r.has_attachments,
        }
    }
}

/// Attachment metadata shown in the reader (no bytes; download refetches).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentInfo {
    pub id: i64,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub is_inline: bool,
}

impl From<AttachmentRow> for AttachmentInfo {
    fn from(r: AttachmentRow) -> Self {
        AttachmentInfo {
            id: r.id,
            filename: r.filename,
            mime_type: r.mime_type,
            size_bytes: r.size_bytes,
            is_inline: r.is_inline,
        }
    }
}

/// A shipment detected in a message body by local heuristic parsing.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Shipment {
    pub id: i64,
    /// Stable lowercase carrier code (see `shipments::Carrier::as_str`), e.g.
    /// "ups", "royal_mail". The frontend maps this to a display label/glyph,
    /// mirroring how `Folder.role` is handled.
    pub carrier: String,
    pub tracking_number: Option<String>,
    /// The link captured from the email, or (when the email carried none) a
    /// synthesized carrier tracking-page URL — already resolved by
    /// `shipments::extract_shipments` before this row was stored.
    pub tracking_url: Option<String>,
    pub order_id: Option<String>,
    pub detected_at: String,
}

impl From<ShipmentRow> for Shipment {
    fn from(r: ShipmentRow) -> Self {
        // Round-trip through `Carrier` only to normalize an unrecognized
        // stored code defensively; the DB only ever holds values this
        // process itself wrote via `Carrier::as_str`.
        let carrier = Carrier::from_db_str(&r.carrier)
            .map(|c| c.as_str().to_string())
            .unwrap_or(r.carrier);
        Shipment {
            id: r.id,
            carrier,
            tracking_number: r.tracking_number,
            tracking_url: r.tracking_url,
            order_id: r.order_id,
            detected_at: r.detected_at,
        }
    }
}

/// A message body plus recipient lists and attachment metadata.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageBody {
    pub id: i64,
    pub html: Option<String>,
    pub text: Option<String>,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub reply_to_addrs: Vec<String>,
    pub attachments: Vec<AttachmentInfo>,
}

/// Input for adding a plain IMAP account: from Add account, or from Postmaster over the
/// single-instance socket (which is why it also serializes).
#[derive(Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImapAccountInput {
    pub email: String,
    pub display_name: String,
    pub imap_host: String,
    pub imap_port: u16,
    #[serde(default)]
    pub imap_tls: ImapTls,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: String,
    pub password: String,
}

/// The password never reaches a log through `{:?}`.
impl std::fmt::Debug for ImapAccountInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImapAccountInput")
            .field("email", &self.email)
            .field("display_name", &self.display_name)
            .field("imap_host", &self.imap_host)
            .field("imap_port", &self.imap_port)
            .field("imap_tls", &self.imap_tls)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// A plain-text message (with optional file attachments) submitted through an
/// account's SMTP server.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageInput {
    pub account_id: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub bcc_addrs: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub reply_to_message_id: Option<i64>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub draft_id: Option<i64>,
}

/// A saved compose draft (local SQLite row, optionally synced to IMAP `\Drafts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    pub id: i64,
    pub account_id: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub bcc_addrs: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub reply_to_message_id: Option<i64>,
    pub attachments: Vec<String>,
    pub message_id: String,
    pub remote_folder_id: Option<i64>,
    pub remote_uid: Option<u32>,
    pub updated_at: String,
}

impl From<DraftRow> for Draft {
    fn from(r: DraftRow) -> Self {
        Draft {
            id: r.id,
            account_id: r.account_id,
            to_addrs: r.to_addrs,
            cc_addrs: r.cc_addrs,
            bcc_addrs: r.bcc_addrs,
            subject: r.subject,
            body_text: r.body_text,
            reply_to_message_id: r.reply_to_message_id,
            attachments: r.attachments,
            message_id: r.message_id,
            remote_folder_id: r.remote_folder_id,
            remote_uid: r.remote_uid,
            updated_at: r.updated_at,
        }
    }
}

/// Input for creating or updating a local compose draft.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveDraftInput {
    pub id: Option<i64>,
    pub account_id: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub bcc_addrs: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub reply_to_message_id: Option<i64>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub remote_folder_id: Option<i64>,
    #[serde(default)]
    pub remote_uid: Option<u32>,
}
