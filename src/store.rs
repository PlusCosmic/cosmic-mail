//! SQLite persistence: schema, migrations, and query helpers.
//!
//! The database lives at `$XDG_DATA_HOME/cosmic-mail/mail.db`. A single
//! [`rusqlite::Connection`] is shared across threads behind a mutex (see
//! [`crate::state`]); this is adequate for the current scale.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

/// Folder role derived from IMAP SPECIAL-USE attributes or name heuristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Archive,
    Spam,
    Normal,
}

impl FolderRole {
    /// Wire/DB string form.
    pub fn as_str(self) -> &'static str {
        match self {
            FolderRole::Inbox => "inbox",
            FolderRole::Sent => "sent",
            FolderRole::Drafts => "drafts",
            FolderRole::Trash => "trash",
            FolderRole::Archive => "archive",
            FolderRole::Spam => "spam",
            FolderRole::Normal => "normal",
        }
    }

    /// Parse a stored DB role string back into a [`FolderRole`].
    pub fn from_db_str(s: &str) -> Self {
        match s {
            "inbox" => FolderRole::Inbox,
            "sent" => FolderRole::Sent,
            "drafts" => FolderRole::Drafts,
            "trash" => FolderRole::Trash,
            "archive" => FolderRole::Archive,
            "spam" => FolderRole::Spam,
            _ => FolderRole::Normal,
        }
    }
}

/// Path to the SQLite database file.
pub fn db_path() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()
        .context("could not determine data dir (XDG_DATA_HOME)")?
        .join("cosmic-mail");
    Ok(dir.join("mail.db"))
}

/// Open (creating if needed) the database and apply the schema.
pub fn open() -> Result<Connection> {
    let path = db_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let conn = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA foreign_keys=ON;",
    )
    .context("setting pragmas")?;
    init_schema(&conn)?;
    Ok(conn)
}

/// Create tables and indexes if they do not exist.
pub fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
CREATE TABLE IF NOT EXISTS folders (
  id INTEGER PRIMARY KEY,
  account_id TEXT NOT NULL,
  name TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'normal',
  uidvalidity INTEGER NOT NULL DEFAULT 0,
  last_seen_uid INTEGER NOT NULL DEFAULT 0,
  unread_count INTEGER NOT NULL DEFAULT 0,
  total_count INTEGER NOT NULL DEFAULT 0,
  history_complete INTEGER NOT NULL DEFAULT 0,
  UNIQUE(account_id, name)
);
CREATE TABLE IF NOT EXISTS messages (
  id INTEGER PRIMARY KEY,
  folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
  uid INTEGER NOT NULL,
  message_id TEXT,
  subject TEXT NOT NULL DEFAULT '',
  from_name TEXT NOT NULL DEFAULT '',
  from_addr TEXT NOT NULL DEFAULT '',
  to_addrs TEXT NOT NULL DEFAULT '[]',
  cc_addrs TEXT NOT NULL DEFAULT '[]',
  reply_to_addrs TEXT NOT NULL DEFAULT '[]',
  references_hdr TEXT NOT NULL DEFAULT '[]',
  date TEXT NOT NULL,
  snippet TEXT NOT NULL DEFAULT '',
  seen INTEGER NOT NULL DEFAULT 0,
  flagged INTEGER NOT NULL DEFAULT 0,
  has_attachments INTEGER NOT NULL DEFAULT 0,
  rfc822_size INTEGER NOT NULL DEFAULT 0,
  body_text TEXT, body_html TEXT,
  body_cached INTEGER NOT NULL DEFAULT 0,
  UNIQUE(folder_id, uid)
);
CREATE INDEX IF NOT EXISTS idx_messages_folder_date ON messages(folder_id, date DESC);
CREATE TABLE IF NOT EXISTS attachments (
  id INTEGER PRIMARY KEY,
  message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  part_index INTEGER NOT NULL,
  filename TEXT NOT NULL DEFAULT '',
  mime_type TEXT NOT NULL DEFAULT 'application/octet-stream',
  size_bytes INTEGER NOT NULL DEFAULT 0,
  is_inline INTEGER NOT NULL DEFAULT 0,
  content_id TEXT,
  UNIQUE(message_id, part_index)
);
CREATE INDEX IF NOT EXISTS idx_attachments_message ON attachments(message_id);

-- Shipments detected by local heuristic parsing of a cached message body
-- (see `shipments::extract_shipments`), populated at the same body-parse
-- hook as `attachments`. `carrier` is a stable lowercase code (see
-- `shipments::Carrier::as_str`), not a display label. Nullable columns
-- reflect what the heuristic actually found: e.g. Amazon shipment emails
-- often carry only a login-gated tracking link and an order id, no raw
-- tracking number. Rows are replaced wholesale per message on every parse
-- (see `replace_shipments`), so re-parsing the same message cannot
-- accumulate duplicates.
CREATE TABLE IF NOT EXISTS shipments (
  id INTEGER PRIMARY KEY,
  message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  carrier TEXT NOT NULL,
  tracking_number TEXT,
  tracking_url TEXT,
  order_id TEXT,
  detected_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_shipments_message ON shipments(message_id);

-- Local compose drafts, with optional IMAP `\Drafts` sync metadata.
CREATE TABLE IF NOT EXISTS drafts (
  id INTEGER PRIMARY KEY,
  account_id TEXT NOT NULL,
  to_addrs TEXT NOT NULL DEFAULT '[]',
  cc_addrs TEXT NOT NULL DEFAULT '[]',
  bcc_addrs TEXT NOT NULL DEFAULT '[]',
  subject TEXT NOT NULL DEFAULT '',
  body_text TEXT NOT NULL DEFAULT '',
  reply_to_message_id INTEGER,
  attachments TEXT NOT NULL DEFAULT '[]',
  message_id TEXT NOT NULL,
  remote_folder_id INTEGER,
  remote_uid INTEGER,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_drafts_account_updated ON drafts(account_id, updated_at DESC);
"#,
    )
    .context("creating schema")?;

    if !message_column_exists(conn, "rfc822_size")? {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN rfc822_size INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .context("adding message size column")?;
    }
    if !message_column_exists(conn, "body_cached")? {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN body_cached INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .context("adding body cache marker")?;
        conn.execute(
            "UPDATE messages SET body_cached = 1 \
             WHERE body_text IS NOT NULL OR body_html IS NOT NULL",
            [],
        )
        .context("marking existing cached bodies")?;
    }
    if !message_column_exists(conn, "reply_to_addrs")? {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN reply_to_addrs TEXT NOT NULL DEFAULT '[]'",
            [],
        )
        .context("adding message reply_to_addrs column")?;
    }
    if !message_column_exists(conn, "references_hdr")? {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN references_hdr TEXT NOT NULL DEFAULT '[]'",
            [],
        )
        .context("adding message references_hdr column")?;
    }

    if !folder_column_exists(conn, "history_complete")? {
        conn.execute(
            "ALTER TABLE folders ADD COLUMN history_complete INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .context("adding folder history_complete column")?;
        conn.execute(
            "UPDATE folders SET history_complete = 1 \
             WHERE total_count <= (SELECT COUNT(*) FROM messages m WHERE m.folder_id = folders.id)",
            [],
        )
        .context("initializing folder history_complete for existing rows")?;
    }

    init_fts_schema(conn)?;
    Ok(())
}

/// Create the external-content FTS5 index over `messages` and its sync triggers.
///
/// Guarded on the table's existence so this runs once. The index tracks the
/// searchable text columns; `body_text` is NULL until a body is cached, which
/// FTS5 indexes as empty until the `AFTER UPDATE` trigger fires from `set_body`.
/// On first creation, existing rows are backfilled with the FTS5 `rebuild`
/// command. See <https://sqlite.org/fts5.html#external_content_tables>.
fn init_fts_schema(conn: &Connection) -> Result<()> {
    if table_exists(conn, "messages_fts")? {
        return Ok(());
    }
    conn.execute_batch(
        r#"
CREATE VIRTUAL TABLE messages_fts USING fts5(
  subject, from_name, from_addr, snippet, body_text,
  content='messages', content_rowid='id'
);
CREATE TRIGGER messages_fts_ai AFTER INSERT ON messages BEGIN
  INSERT INTO messages_fts(rowid, subject, from_name, from_addr, snippet, body_text)
  VALUES (new.id, new.subject, new.from_name, new.from_addr, new.snippet, new.body_text);
END;
CREATE TRIGGER messages_fts_ad AFTER DELETE ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, subject, from_name, from_addr, snippet, body_text)
  VALUES ('delete', old.id, old.subject, old.from_name, old.from_addr, old.snippet, old.body_text);
END;
CREATE TRIGGER messages_fts_au
AFTER UPDATE OF subject, from_name, from_addr, snippet, body_text ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, subject, from_name, from_addr, snippet, body_text)
  VALUES ('delete', old.id, old.subject, old.from_name, old.from_addr, old.snippet, old.body_text);
  INSERT INTO messages_fts(rowid, subject, from_name, from_addr, snippet, body_text)
  VALUES (new.id, new.subject, new.from_name, new.from_addr, new.snippet, new.body_text);
END;
INSERT INTO messages_fts(messages_fts) VALUES ('rebuild');
"#,
    )
    .context("creating fts5 index")?;
    Ok(())
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?1",
            params![name],
            |r| r.get(0),
        )
        .context("checking table existence")?;
    Ok(count > 0)
}

fn folder_column_exists(conn: &Connection, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare("PRAGMA table_info(folders)")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn message_column_exists(conn: &Connection, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare("PRAGMA table_info(messages)")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

// --- Row projections ---------------------------------------------------------

/// A folder row as returned to the frontend.
#[derive(Debug, Clone)]
pub struct FolderRow {
    pub id: i64,
    pub account_id: String,
    pub name: String,
    pub role: String,
    pub unread_count: i64,
    pub total_count: i64,
    pub cached_count: i64,
    pub history_complete: bool,
    /// Kept for completeness; reconciliation reads it directly in `upsert_folder`.
    #[allow(dead_code)]
    pub uidvalidity: i64,
    pub last_seen_uid: i64,
}

/// A message summary row.
#[derive(Debug, Clone)]
pub struct MessageRow {
    pub id: i64,
    pub folder_id: i64,
    pub uid: i64,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub date: String,
    pub snippet: String,
    pub seen: bool,
    pub flagged: bool,
    pub has_attachments: bool,
}

/// Data required to upsert a message envelope.
#[derive(Debug, Clone)]
pub struct MessageUpsert {
    pub folder_id: i64,
    pub uid: u32,
    pub message_id: Option<String>,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub date: String,
    pub snippet: String,
    pub seen: bool,
    pub flagged: bool,
    pub has_attachments: bool,
    pub rfc822_size: u32,
}

/// Trusted metadata used to thread a reply without accepting raw headers from the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyMetadata {
    pub account_id: String,
    pub message_id: Option<String>,
    /// Ancestor RFC 5322 Message-IDs parsed from the message's `References`
    /// (or fallback `In-Reply-To`) header, normalized with `<...>`.
    pub references: Vec<String>,
}

/// A body prefetch target from the bounded inbox working set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyPrefetchCandidate {
    pub id: i64,
    pub uid: u32,
    pub rfc822_size: u32,
}

/// Attachment metadata extracted from a parsed message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentMeta {
    /// Stable mail-parser part id (position in deterministic parse order).
    pub part_index: u32,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u32,
    pub is_inline: bool,
    /// Content-ID normalized without angle brackets, when present.
    pub content_id: Option<String>,
}

/// A shipment detected by local body parsing, ready to persist. Mirrors
/// `shipments::ExtractedShipment` with the carrier already reduced to its
/// stable DB code (`shipments::Carrier::as_str`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShipmentInsert {
    pub carrier: String,
    pub tracking_number: Option<String>,
    pub tracking_url: Option<String>,
    pub order_id: Option<String>,
}

/// A shipment row as returned to the frontend.
#[derive(Debug, Clone)]
pub struct ShipmentRow {
    pub id: i64,
    pub carrier: String,
    pub tracking_number: Option<String>,
    pub tracking_url: Option<String>,
    pub order_id: Option<String>,
    pub detected_at: String,
}

/// An attachment row projected for the reader (non-secret, no bytes).
#[derive(Debug, Clone)]
pub struct AttachmentRow {
    pub id: i64,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub is_inline: bool,
}

/// Everything needed to refetch and extract a single attachment from the server.
#[derive(Debug, Clone)]
pub struct AttachmentLocation {
    /// Kept for completeness and tests; the save path locates by uid/folder.
    #[allow(dead_code)]
    pub message_id: i64,
    pub part_index: u32,
    pub filename: String,
    pub mime_type: String,
    pub uid: u32,
    pub account_id: String,
    pub folder_name: String,
}

// --- Folder queries ----------------------------------------------------------

/// Insert or update a folder for `(account_id, name)`, reconciling UIDVALIDITY.
///
/// If the stored UIDVALIDITY differs from the server's, the folder's cached
/// messages are wiped (returns `true` in that case) and counts are reset so the
/// next sync repopulates from scratch. Returns the folder rowid.
pub fn upsert_folder(
    conn: &Connection,
    account_id: &str,
    name: &str,
    role: FolderRole,
    uidvalidity: u32,
) -> Result<(i64, bool)> {
    let existing: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, uidvalidity FROM folders WHERE account_id = ?1 AND name = ?2",
            params![account_id, name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .context("looking up folder")?;

    match existing {
        Some((id, stored_uidvalidity)) => {
            let mut wiped = false;
            if stored_uidvalidity != uidvalidity as i64 && uidvalidity != 0 {
                // UIDVALIDITY changed: invalidate the cache for this folder.
                conn.execute("DELETE FROM messages WHERE folder_id = ?1", params![id])
                    .context("wiping messages on uidvalidity change")?;
                conn.execute(
                    "UPDATE folders SET uidvalidity = ?1, last_seen_uid = 0, \
                     unread_count = 0, total_count = 0, history_complete = 0, role = ?2 WHERE id = ?3",
                    params![uidvalidity, role.as_str(), id],
                )
                .context("resetting folder on uidvalidity change")?;
                wiped = true;
            } else {
                // Keep role up to date.
                conn.execute(
                    "UPDATE folders SET role = ?1 WHERE id = ?2",
                    params![role.as_str(), id],
                )
                .context("updating folder role")?;
            }
            Ok((id, wiped))
        }
        None => {
            conn.execute(
                "INSERT INTO folders (account_id, name, role, uidvalidity) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![account_id, name, role.as_str(), uidvalidity],
            )
            .context("inserting folder")?;
            Ok((conn.last_insert_rowid(), false))
        }
    }
}

/// List all folders for an account.
pub fn list_folders(conn: &Connection, account_id: &str) -> Result<Vec<FolderRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, name, role, unread_count, total_count, \
                (SELECT COUNT(*) FROM messages m WHERE m.folder_id = folders.id), \
                history_complete, uidvalidity, last_seen_uid \
         FROM folders WHERE account_id = ?1 ORDER BY \
         CASE role WHEN 'inbox' THEN 0 WHEN 'sent' THEN 1 WHEN 'drafts' THEN 2 \
         WHEN 'archive' THEN 3 WHEN 'spam' THEN 4 WHEN 'trash' THEN 5 ELSE 6 END, name",
    )?;
    let rows = stmt
        .query_map(params![account_id], row_to_folder)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting folders")?;
    Ok(rows)
}

/// Fetch a single folder by rowid.
pub fn get_folder(conn: &Connection, folder_id: i64) -> Result<Option<FolderRow>> {
    conn.query_row(
        "SELECT id, account_id, name, role, unread_count, total_count, \
                (SELECT COUNT(*) FROM messages m WHERE m.folder_id = folders.id), \
                history_complete, uidvalidity, last_seen_uid \
         FROM folders WHERE id = ?1",
        params![folder_id],
        row_to_folder,
    )
    .optional()
    .context("fetching folder")
}

/// List every `inbox`-role folder across all accounts whose older history has
/// not yet been completely cached.
pub fn list_incomplete_inbox_folders(conn: &Connection) -> Result<Vec<FolderRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, name, role, unread_count, total_count, \
                (SELECT COUNT(*) FROM messages m WHERE m.folder_id = folders.id), \
                history_complete, uidvalidity, last_seen_uid \
         FROM folders WHERE role = 'inbox' AND history_complete = 0 ORDER BY id",
    )?;
    let rows = stmt
        .query_map([], row_to_folder)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting incomplete inbox folders")?;
    Ok(rows)
}

fn row_to_folder(r: &rusqlite::Row<'_>) -> rusqlite::Result<FolderRow> {
    Ok(FolderRow {
        id: r.get(0)?,
        account_id: r.get(1)?,
        name: r.get(2)?,
        role: r.get(3)?,
        unread_count: r.get(4)?,
        total_count: r.get(5)?,
        cached_count: r.get(6)?,
        history_complete: r.get::<_, i64>(7)? != 0,
        uidvalidity: r.get(8)?,
        last_seen_uid: r.get(9)?,
    })
}

/// Record whether all older envelopes in a folder have been cached locally.
pub fn set_folder_history_complete(
    conn: &Connection,
    folder_id: i64,
    complete: bool,
) -> Result<()> {
    conn.execute(
        "UPDATE folders SET history_complete = ?1 WHERE id = ?2",
        params![complete as i64, folder_id],
    )
    .context("updating folder history_complete")?;
    Ok(())
}

/// Update the notification high-water mark for a folder.
pub fn set_last_seen_uid(conn: &Connection, folder_id: i64, uid: u32) -> Result<()> {
    conn.execute(
        "UPDATE folders SET last_seen_uid = ?1 WHERE id = ?2 AND last_seen_uid < ?1",
        params![uid, folder_id],
    )
    .context("updating last_seen_uid")?;
    Ok(())
}

/// Persist authoritative server counts returned by IMAP STATUS.
pub fn set_folder_counts(
    conn: &Connection,
    folder_id: i64,
    total_count: u32,
    unread_count: u32,
) -> Result<()> {
    conn.execute(
        "UPDATE folders SET total_count = ?1, unread_count = ?2 WHERE id = ?3",
        params![total_count, unread_count, folder_id],
    )
    .context("updating server folder counts")?;
    Ok(())
}

/// Adjust the authoritative unread count after a successful local flag change.
pub fn adjust_folder_unread_count(conn: &Connection, folder_id: i64, delta: i64) -> Result<()> {
    conn.execute(
        "UPDATE folders SET unread_count = MAX(0, unread_count + ?1) WHERE id = ?2",
        params![delta, folder_id],
    )
    .context("adjusting folder unread count")?;
    Ok(())
}

/// Best-effort bump of a target folder's server counts after a message lands in
/// it (e.g. a move/archive). Increments `total_count` by one and, when the
/// message was unseen, `unread_count` by one. The next IMAP STATUS reconciles
/// these authoritative counts.
pub fn increment_folder_counts(conn: &Connection, folder_id: i64, unseen: bool) -> Result<()> {
    conn.execute(
        "UPDATE folders SET total_count = total_count + 1 WHERE id = ?1",
        params![folder_id],
    )
    .context("incrementing folder total count")?;
    if unseen {
        conn.execute(
            "UPDATE folders SET unread_count = unread_count + 1 WHERE id = ?1",
            params![folder_id],
        )
        .context("incrementing folder unread count")?;
    }
    Ok(())
}

/// Find the first folder for an account carrying the given role, if any.
pub fn find_folder_by_role(
    conn: &Connection,
    account_id: &str,
    role: FolderRole,
) -> Result<Option<FolderRow>> {
    conn.query_row(
        "SELECT id, account_id, name, role, unread_count, total_count, \
                (SELECT COUNT(*) FROM messages m WHERE m.folder_id = folders.id), \
                history_complete, uidvalidity, last_seen_uid \
         FROM folders WHERE account_id = ?1 AND role = ?2 ORDER BY id LIMIT 1",
        params![account_id, role.as_str()],
        row_to_folder,
    )
    .optional()
    .context("finding folder by role")
}

// --- Message queries ---------------------------------------------------------

/// Insert or update a message by `(folder_id, uid)`. Preserves already-cached
/// body columns. Returns the message rowid.
pub fn upsert_message(conn: &Connection, m: &MessageUpsert) -> Result<i64> {
    let to_json = serde_json::to_string(&m.to_addrs).unwrap_or_else(|_| "[]".into());
    let cc_json = serde_json::to_string(&m.cc_addrs).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT INTO messages \
           (folder_id, uid, message_id, subject, from_name, from_addr, to_addrs, cc_addrs, \
             date, snippet, seen, flagged, has_attachments, rfc822_size) \
          VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14) \
          ON CONFLICT(folder_id, uid) DO UPDATE SET \
           message_id=excluded.message_id, subject=excluded.subject, \
           from_name=excluded.from_name, from_addr=excluded.from_addr, \
           to_addrs=excluded.to_addrs, cc_addrs=excluded.cc_addrs, date=excluded.date, \
           snippet=CASE WHEN excluded.snippet='' THEN messages.snippet \
                        ELSE excluded.snippet END, \
           seen=excluded.seen, flagged=excluded.flagged, \
            has_attachments=excluded.has_attachments, rfc822_size=excluded.rfc822_size",
        params![
            m.folder_id,
            m.uid,
            m.message_id,
            m.subject,
            m.from_name,
            m.from_addr,
            to_json,
            cc_json,
            m.date,
            m.snippet,
            m.seen as i64,
            m.flagged as i64,
            m.has_attachments as i64,
            m.rfc822_size,
        ],
    )
    .context("upserting message")?;

    let id: i64 = conn
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
            params![m.folder_id, m.uid],
            |r| r.get(0),
        )
        .context("reading message rowid")?;
    Ok(id)
}

/// A message row from the unified inbox query (includes account_id from folders join).
#[derive(Debug, Clone)]
pub struct UnifiedMessageRow {
    pub msg: MessageRow,
    pub account_id: String,
}

/// Page messages across all inbox folders for all accounts, newest first.
pub fn page_unified_messages(
    conn: &Connection,
    offset: i64,
    limit: i64,
) -> Result<Vec<UnifiedMessageRow>> {
    let mut stmt = conn.prepare(
        "SELECT m.id, m.folder_id, m.uid, m.subject, m.from_name, m.from_addr, m.date, \
                m.snippet, m.seen, m.flagged, m.has_attachments, f.account_id \
         FROM messages m \
         JOIN folders f ON f.id = m.folder_id \
         WHERE f.role = 'inbox' \
         ORDER BY m.date DESC LIMIT ?1 OFFSET ?2",
    )?;
    let rows = stmt
        .query_map(params![limit, offset], |r| {
            Ok(UnifiedMessageRow {
                msg: MessageRow {
                    id: r.get(0)?,
                    folder_id: r.get(1)?,
                    uid: r.get(2)?,
                    subject: r.get(3)?,
                    from_name: r.get(4)?,
                    from_addr: r.get(5)?,
                    date: r.get(6)?,
                    snippet: r.get(7)?,
                    seen: r.get::<_, i64>(8)? != 0,
                    flagged: r.get::<_, i64>(9)? != 0,
                    has_attachments: r.get::<_, i64>(10)? != 0,
                },
                account_id: r.get(11)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting unified messages")?;
    Ok(rows)
}

/// Build a safe FTS5 MATCH expression from raw user input.
///
/// Never pass untrusted text to MATCH directly: bareword operators (`AND`,
/// `OR`, `NEAR`) and punctuation (`-`, `(`, `)`, `"`, `*`, `:`) are FTS5 query
/// syntax and would either change the meaning or raise a syntax error. We split
/// on whitespace, double any embedded `"` to escape it, wrap each token in
/// double quotes so its contents are treated as literal text, and append `*`
/// for prefix matching. Tokens are joined by spaces (implicit AND).
///
/// Returns `None` when the query contains no tokens, so callers can skip the
/// query entirely rather than running an empty MATCH.
fn build_fts_match(query: &str) -> Option<String> {
    let expr = query
        .split_whitespace()
        .map(|token| format!("\"{}\"*", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    if expr.is_empty() {
        None
    } else {
        Some(expr)
    }
}

/// Full-text search over cached message envelopes and bodies, relevance-ranked.
///
/// Searches the local cache only (all folders in scope, any role). When
/// `account_id` is `Some`, results are limited to that account; `None` searches
/// every account. An empty/whitespace-only query returns no rows without
/// touching FTS. Rows map to the same shape as [`page_unified_messages`].
pub fn search_messages(
    conn: &Connection,
    query: &str,
    account_id: Option<&str>,
    offset: i64,
    limit: i64,
) -> Result<Vec<UnifiedMessageRow>> {
    let Some(match_expr) = build_fts_match(query) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare(
        "SELECT m.id, m.folder_id, m.uid, m.subject, m.from_name, m.from_addr, m.date, \
                m.snippet, m.seen, m.flagged, m.has_attachments, f.account_id \
         FROM messages_fts \
         JOIN messages m ON m.id = messages_fts.rowid \
         JOIN folders f ON f.id = m.folder_id \
         WHERE messages_fts MATCH ?1 AND (?2 IS NULL OR f.account_id = ?2) \
         ORDER BY rank LIMIT ?3 OFFSET ?4",
    )?;
    let rows = stmt
        .query_map(params![match_expr, account_id, limit, offset], |r| {
            Ok(UnifiedMessageRow {
                msg: MessageRow {
                    id: r.get(0)?,
                    folder_id: r.get(1)?,
                    uid: r.get(2)?,
                    subject: r.get(3)?,
                    from_name: r.get(4)?,
                    from_addr: r.get(5)?,
                    date: r.get(6)?,
                    snippet: r.get(7)?,
                    seen: r.get::<_, i64>(8)? != 0,
                    flagged: r.get::<_, i64>(9)? != 0,
                    has_attachments: r.get::<_, i64>(10)? != 0,
                },
                account_id: r.get(11)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting search results")?;
    Ok(rows)
}

/// Page messages for a folder, newest first.
pub fn page_messages(
    conn: &Connection,
    folder_id: i64,
    offset: i64,
    limit: i64,
) -> Result<Vec<MessageRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, folder_id, uid, subject, from_name, from_addr, date, snippet, \
                seen, flagged, has_attachments \
         FROM messages WHERE folder_id = ?1 ORDER BY date DESC LIMIT ?2 OFFSET ?3",
    )?;
    let rows = stmt
        .query_map(params![folder_id, limit, offset], row_to_message)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting messages")?;
    Ok(rows)
}

fn row_to_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: r.get(0)?,
        folder_id: r.get(1)?,
        uid: r.get(2)?,
        subject: r.get(3)?,
        from_name: r.get(4)?,
        from_addr: r.get(5)?,
        date: r.get(6)?,
        snippet: r.get(7)?,
        seen: r.get::<_, i64>(8)? != 0,
        flagged: r.get::<_, i64>(9)? != 0,
        has_attachments: r.get::<_, i64>(10)? != 0,
    })
}

/// Locate a message by rowid, returning `(folder_id, uid, account_id, folder_name)`.
pub fn locate_message(
    conn: &Connection,
    message_id: i64,
) -> Result<Option<(i64, u32, String, String)>> {
    conn.query_row(
        "SELECT m.folder_id, m.uid, f.account_id, f.name \
         FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id = ?1",
        params![message_id],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)? as u32,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )
    .optional()
    .context("locating message")
}

/// Everything a message action (flag/move/archive/delete) needs about one row:
/// its source folder, UID, owning account, folder name + role, and seen state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageActionContext {
    pub folder_id: i64,
    pub uid: u32,
    pub account_id: String,
    pub folder_name: String,
    pub folder_role: String,
    pub seen: bool,
}

/// Resolve the action context for a message rowid.
pub fn message_action_context(
    conn: &Connection,
    message_id: i64,
) -> Result<Option<MessageActionContext>> {
    conn.query_row(
        "SELECT m.folder_id, m.uid, f.account_id, f.name, f.role, m.seen \
         FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id = ?1",
        params![message_id],
        |r| {
            Ok(MessageActionContext {
                folder_id: r.get(0)?,
                uid: r.get::<_, i64>(1)? as u32,
                account_id: r.get(2)?,
                folder_name: r.get(3)?,
                folder_role: r.get(4)?,
                seen: r.get::<_, i64>(5)? != 0,
            })
        },
    )
    .optional()
    .context("reading message action context")
}

/// Resolve the account, RFC Message-ID, and ancestor References for a local message row.
pub fn get_reply_metadata(
    conn: &Connection,
    local_message_id: i64,
) -> Result<Option<ReplyMetadata>> {
    conn.query_row(
        "SELECT f.account_id, m.message_id, m.references_hdr \
         FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id = ?1",
        params![local_message_id],
        |r| {
            let refs_json: String = r.get(2)?;
            Ok(ReplyMetadata {
                account_id: r.get(0)?,
                message_id: r.get(1)?,
                references: serde_json::from_str(&refs_json).unwrap_or_default(),
            })
        },
    )
    .optional()
    .context("reading reply metadata")
}

/// Cached body parts plus recipient lists for a message.
#[derive(Debug, Clone)]
pub struct CachedBody {
    pub text: Option<String>,
    pub html: Option<String>,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub reply_to_addrs: Vec<String>,
    pub cached: bool,
}

/// Read cached body columns for a message (body parts may be `None`).
pub fn get_body(conn: &Connection, message_id: i64) -> Result<Option<CachedBody>> {
    conn.query_row(
        "SELECT body_text, body_html, to_addrs, cc_addrs, reply_to_addrs, body_cached \
         FROM messages WHERE id = ?1",
        params![message_id],
        |r| {
            let to_json: String = r.get(2)?;
            let cc_json: String = r.get(3)?;
            let reply_to_json: String = r.get(4)?;
            Ok(CachedBody {
                text: r.get(0)?,
                html: r.get(1)?,
                to_addrs: serde_json::from_str(&to_json).unwrap_or_default(),
                cc_addrs: serde_json::from_str(&cc_json).unwrap_or_default(),
                reply_to_addrs: serde_json::from_str(&reply_to_json).unwrap_or_default(),
                cached: r.get::<_, i64>(5)? != 0,
            })
        },
    )
    .optional()
    .context("reading cached body")
}

/// Fetched body fields persisted by [`set_body`].
#[derive(Debug, Clone, Copy, Default)]
pub struct BodyUpdate<'a> {
    pub text: Option<&'a str>,
    pub html: Option<&'a str>,
    pub to_addrs: &'a [String],
    pub cc_addrs: &'a [String],
    pub reply_to_addrs: &'a [String],
    pub references: &'a [String],
    pub snippet: Option<&'a str>,
}

/// Persist fetched body parts and parsed headers for a message.
pub fn set_body(conn: &Connection, message_id: i64, update: &BodyUpdate<'_>) -> Result<()> {
    let to_json = serde_json::to_string(update.to_addrs).unwrap_or_else(|_| "[]".into());
    let cc_json = serde_json::to_string(update.cc_addrs).unwrap_or_else(|_| "[]".into());
    let reply_to_json =
        serde_json::to_string(update.reply_to_addrs).unwrap_or_else(|_| "[]".into());
    let refs_json = serde_json::to_string(update.references).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "UPDATE messages SET body_text = ?1, body_html = ?2, to_addrs = ?3, cc_addrs = ?4, \
         reply_to_addrs = ?5, references_hdr = ?6, snippet = COALESCE(?7, snippet), \
         body_cached = 1 WHERE id = ?8",
        params![
            update.text,
            update.html,
            to_json,
            cc_json,
            reply_to_json,
            refs_json,
            update.snippet,
            message_id
        ],
    )
    .context("storing body")?;
    Ok(())
}

/// Replace all attachment rows for a message and reconcile `has_attachments`.
///
/// Runs in one transaction: the previous rows are deleted, the new metadata is
/// inserted, and `messages.has_attachments` is set from the real parse (true iff
/// at least one non-inline attachment exists). Called whenever a body is cached
/// from a full parse, so the envelope BODYSTRUCTURE heuristic is corrected once
/// the body is known. `has_attachments` is not an FTS-indexed column, so this
/// does not touch the search index.
pub fn replace_attachments(
    conn: &Connection,
    message_id: i64,
    attachments: &[AttachmentMeta],
) -> Result<()> {
    let tx = conn
        .unchecked_transaction()
        .context("beginning attachment transaction")?;
    tx.execute(
        "DELETE FROM attachments WHERE message_id = ?1",
        params![message_id],
    )
    .context("clearing old attachments")?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO attachments \
                   (message_id, part_index, filename, mime_type, size_bytes, is_inline, content_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .context("preparing attachment insert")?;
        for att in attachments {
            stmt.execute(params![
                message_id,
                att.part_index,
                att.filename,
                att.mime_type,
                att.size_bytes,
                att.is_inline as i64,
                att.content_id,
            ])
            .context("inserting attachment")?;
        }
    }
    let non_inline = attachments.iter().filter(|a| !a.is_inline).count();
    tx.execute(
        "UPDATE messages SET has_attachments = ?1 WHERE id = ?2",
        params![(non_inline > 0) as i64, message_id],
    )
    .context("updating has_attachments from parse")?;
    tx.commit().context("committing attachment transaction")?;
    Ok(())
}

/// Replace all shipment rows detected for a message.
///
/// Called at the same body-parse hook as `replace_attachments`, and follows
/// the identical wholesale delete-then-insert-in-one-transaction shape: the
/// previous rows are cleared and the freshly extracted set is inserted, so
/// re-parsing a message (which only happens on a foreground cache miss or
/// background prefetch — a cached body is never re-fetched) cannot
/// accumulate duplicate rows.
pub fn replace_shipments(
    conn: &Connection,
    message_id: i64,
    shipments: &[ShipmentInsert],
) -> Result<()> {
    let tx = conn
        .unchecked_transaction()
        .context("beginning shipment transaction")?;
    tx.execute(
        "DELETE FROM shipments WHERE message_id = ?1",
        params![message_id],
    )
    .context("clearing old shipments")?;
    if !shipments.is_empty() {
        let detected_at = chrono::Utc::now().to_rfc3339();
        let mut stmt = tx
            .prepare(
                "INSERT INTO shipments \
                   (message_id, carrier, tracking_number, tracking_url, order_id, detected_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .context("preparing shipment insert")?;
        for s in shipments {
            stmt.execute(params![
                message_id,
                s.carrier,
                s.tracking_number,
                s.tracking_url,
                s.order_id,
                detected_at,
            ])
            .context("inserting shipment")?;
        }
    }
    tx.commit().context("committing shipment transaction")?;
    Ok(())
}

/// List shipments detected for a message, in detection order.
pub fn list_shipments(conn: &Connection, message_id: i64) -> Result<Vec<ShipmentRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, carrier, tracking_number, tracking_url, order_id, detected_at \
         FROM shipments WHERE message_id = ?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![message_id], |r| {
            Ok(ShipmentRow {
                id: r.get(0)?,
                carrier: r.get(1)?,
                tracking_number: r.get(2)?,
                tracking_url: r.get(3)?,
                order_id: r.get(4)?,
                detected_at: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting shipments")?;
    Ok(rows)
}

/// Recompute the preview snippet of every message with a cached body and
/// update the rows whose snippet actually changes. Returns how many changed.
///
/// Snippet cleanup logic evolves (entity padding, URL soup, glued-text
/// fallback, …), but a cached body is never re-fetched, so rows snippeted by
/// an older version of the logic would otherwise stay wrong forever. This
/// pass runs once at every startup: the cached-body population is small
/// (bounded by the body prefetch/foreground-read paths), recomputing is pure
/// string work, and self-healing on each launch avoids any snippet-version
/// bookkeeping. Only rows whose recomputed snippet differs are UPDATEd —
/// the `messages_fts` AFTER UPDATE trigger fires on snippet writes, so
/// skipping no-op rows keeps the pass cheap. A `None` recompute result
/// (nothing usable in either body part) leaves the stored snippet untouched,
/// matching `set_body`'s COALESCE behavior.
pub fn heal_cached_snippets<F>(conn: &Connection, recompute: F) -> Result<usize>
where
    F: Fn(Option<&str>, Option<&str>) -> Option<String>,
{
    let mut stmt = conn
        .prepare("SELECT id, snippet, body_text, body_html FROM messages WHERE body_cached = 1")
        .context("preparing snippet healing query")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .context("querying cached bodies for snippet healing")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting cached bodies for snippet healing")?;

    let mut changed = 0;
    for (id, current, text, html) in rows {
        let Some(fresh) = recompute(text.as_deref(), html.as_deref()) else {
            continue;
        };
        if fresh == current {
            continue;
        }
        conn.execute(
            "UPDATE messages SET snippet = ?1 WHERE id = ?2",
            params![fresh, id],
        )
        .context("updating healed snippet")?;
        changed += 1;
    }
    Ok(changed)
}

/// List an attachment metadata rows for a message, ordered by parse position.
pub fn list_attachments(conn: &Connection, message_id: i64) -> Result<Vec<AttachmentRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, filename, mime_type, size_bytes, is_inline \
         FROM attachments WHERE message_id = ?1 ORDER BY part_index",
    )?;
    let rows = stmt
        .query_map(params![message_id], |r| {
            Ok(AttachmentRow {
                id: r.get(0)?,
                filename: r.get(1)?,
                mime_type: r.get(2)?,
                size_bytes: r.get(3)?,
                is_inline: r.get::<_, i64>(4)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting attachments")?;
    Ok(rows)
}

/// Resolve an attachment rowid to everything needed to refetch its bytes.
pub fn get_attachment(conn: &Connection, attachment_id: i64) -> Result<Option<AttachmentLocation>> {
    conn.query_row(
        "SELECT a.message_id, a.part_index, a.filename, a.mime_type, m.uid, f.account_id, f.name \
         FROM attachments a \
         JOIN messages m ON m.id = a.message_id \
         JOIN folders f ON f.id = m.folder_id \
         WHERE a.id = ?1",
        params![attachment_id],
        |r| {
            Ok(AttachmentLocation {
                message_id: r.get(0)?,
                part_index: r.get::<_, i64>(1)? as u32,
                filename: r.get(2)?,
                mime_type: r.get(3)?,
                uid: r.get::<_, i64>(4)? as u32,
                account_id: r.get(5)?,
                folder_name: r.get(6)?,
            })
        },
    )
    .optional()
    .context("locating attachment")
}

/// Select a bounded batch of uncached bodies from recent and unread inbox messages.
pub fn body_prefetch_candidates(
    conn: &Connection,
    folder_id: i64,
    working_set_limit: u32,
    fetch_limit: u32,
    maximum_size: u32,
) -> Result<Vec<BodyPrefetchCandidate>> {
    let mut stmt = conn.prepare(
        "WITH unread AS ( \
           SELECT id FROM messages WHERE folder_id = ?1 AND seen = 0 \
           ORDER BY date DESC LIMIT ?2 \
         ), recent AS ( \
           SELECT id FROM messages WHERE folder_id = ?1 ORDER BY date DESC LIMIT ?2 \
         ), working AS (SELECT id FROM unread UNION SELECT id FROM recent) \
         SELECT m.id, m.uid, m.rfc822_size FROM messages m \
         JOIN working w ON w.id = m.id \
         WHERE m.body_cached = 0 AND (m.rfc822_size = 0 OR m.rfc822_size <= ?3) \
         ORDER BY m.seen ASC, m.date DESC LIMIT ?4",
    )?;
    let rows = stmt
        .query_map(
            params![folder_id, working_set_limit, maximum_size, fetch_limit],
            |r| {
                Ok(BodyPrefetchCandidate {
                    id: r.get(0)?,
                    uid: r.get::<_, i64>(1)? as u32,
                    rfc822_size: r.get::<_, i64>(2)? as u32,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting body prefetch candidates")?;
    Ok(rows)
}

/// Store a size discovered separately for a pre-migration envelope.
pub fn set_message_size(conn: &Connection, message_id: i64, size: u32) -> Result<()> {
    conn.execute(
        "UPDATE messages SET rfc822_size = ?1 WHERE id = ?2",
        params![size, message_id],
    )
    .context("storing message size")?;
    Ok(())
}

/// Update the seen flag for a message in the local cache.
///
/// Returns whether the cached value actually changed.
pub fn mark_seen(conn: &Connection, message_id: i64, seen: bool) -> Result<bool> {
    let changed = conn
        .execute(
            "UPDATE messages SET seen = ?1 WHERE id = ?2 AND seen != ?1",
            params![seen as i64, message_id],
        )
        .context("marking seen")?;
    Ok(changed > 0)
}

/// Update the flagged (`\Flagged`) state for a message in the local cache.
///
/// Returns whether the cached value actually changed.
pub fn set_flagged(conn: &Connection, message_id: i64, flagged: bool) -> Result<bool> {
    let changed = conn
        .execute(
            "UPDATE messages SET flagged = ?1 WHERE id = ?2 AND flagged != ?1",
            params![flagged as i64, message_id],
        )
        .context("setting flagged")?;
    Ok(changed > 0)
}

/// Read the RFC 5322 Message-ID header cached for a message row, if any.
pub fn message_id_header(conn: &Connection, message_id: i64) -> Result<Option<String>> {
    let value: Option<Option<String>> = conn
        .query_row(
            "SELECT message_id FROM messages WHERE id = ?1",
            params![message_id],
            |r| r.get(0),
        )
        .optional()
        .context("reading message-id header")?;
    Ok(value.flatten())
}

/// Update the seen flag on every other cached copy of a message sharing the
/// same RFC 5322 Message-ID within an account, adjusting each affected
/// folder's unread count. Used for Gmail, where the same physical message is
/// exposed under multiple folders (labels): marking it seen in one folder
/// should not leave stale unread copies in the others until their next sync.
///
/// `exclude_message_row_id` is the row already updated by the caller (so it
/// is not touched again here). Rows whose cached `seen` value already
/// matches `seen` are left untouched. Returns the distinct folder ids that
/// were changed, so the caller can emit update events for them.
pub fn mark_seen_for_message_id_siblings(
    conn: &Connection,
    account_id: &str,
    message_id_header: &str,
    exclude_message_row_id: i64,
    seen: bool,
) -> Result<Vec<i64>> {
    let mut stmt = conn
        .prepare(
            "SELECT m.id, m.folder_id, m.seen \
             FROM messages m JOIN folders f ON f.id = m.folder_id \
             WHERE f.account_id = ?1 AND m.message_id = ?2 AND m.id != ?3",
        )
        .context("preparing sibling lookup")?;
    let rows = stmt
        .query_map(
            params![account_id, message_id_header, exclude_message_row_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)? != 0,
                ))
            },
        )
        .context("querying sibling messages")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collecting sibling messages")?;

    let mut changed_folders = Vec::new();
    for (row_id, folder_id, was_seen) in rows {
        if was_seen == seen {
            continue;
        }
        conn.execute(
            "UPDATE messages SET seen = ?1 WHERE id = ?2",
            params![seen as i64, row_id],
        )
        .context("updating sibling seen state")?;
        let delta = if seen { -1 } else { 1 };
        adjust_folder_unread_count(conn, folder_id, delta)?;
        if !changed_folders.contains(&folder_id) {
            changed_folders.push(folder_id);
        }
    }
    Ok(changed_folders)
}

/// Remove a message row from the local cache and adjust its source folder's
/// server-authoritative counts (`total_count -= 1`, and `unread_count -= 1`
/// when the message was unseen, both floored at 0).
///
/// The FTS5 delete trigger and the `attachments` foreign-key cascade clean up
/// the derived rows. The counts are best-effort until the next IMAP STATUS, in
/// the same spirit as [`adjust_folder_unread_count`]. A no-op if the row is gone.
pub fn remove_message(conn: &Connection, message_id: i64) -> Result<()> {
    let existing: Option<(i64, i64)> = conn
        .query_row(
            "SELECT folder_id, seen FROM messages WHERE id = ?1",
            params![message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .context("looking up message before removal")?;
    let Some((folder_id, seen)) = existing else {
        return Ok(());
    };
    conn.execute("DELETE FROM messages WHERE id = ?1", params![message_id])
        .context("removing message")?;
    conn.execute(
        "UPDATE folders SET total_count = MAX(0, total_count - 1) WHERE id = ?1",
        params![folder_id],
    )
    .context("decrementing folder total count")?;
    if seen == 0 {
        conn.execute(
            "UPDATE folders SET unread_count = MAX(0, unread_count - 1) WHERE id = ?1",
            params![folder_id],
        )
        .context("decrementing folder unread count")?;
    }
    Ok(())
}

/// Highest UID currently cached for a folder (0 if empty).
pub fn max_uid(conn: &Connection, folder_id: i64) -> Result<u32> {
    let v: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(uid), 0) FROM messages WHERE folder_id = ?1",
            params![folder_id],
            |r| r.get(0),
        )
        .context("computing max uid")?;
    Ok(v as u32)
}

/// Inclusive `(min_uid, max_uid)` window of cached messages in `folder_id` with
/// `uid <= up_to_uid`, optionally bounded to the newest `limit` cached rows.
///
/// Returns `None` if no cached rows fall within the bound.
pub fn cached_uid_window_up_to(
    conn: &Connection,
    folder_id: i64,
    up_to_uid: u32,
    limit: Option<u32>,
) -> Result<Option<(u32, u32)>> {
    let row: (Option<i64>, Option<i64>) = match limit {
        Some(limit) => conn
            .query_row(
                "SELECT MIN(uid), MAX(uid) FROM ( \
                   SELECT uid FROM messages WHERE folder_id = ?1 AND uid <= ?2 \
                   ORDER BY uid DESC LIMIT ?3 \
                 )",
                params![folder_id, up_to_uid, limit],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .context("computing bounded cached uid window")?,
        None => conn
            .query_row(
                "SELECT MIN(uid), MAX(uid) FROM messages WHERE folder_id = ?1 AND uid <= ?2",
                params![folder_id, up_to_uid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .context("computing full cached uid window")?,
    };
    match row {
        (Some(min), Some(max)) if min > 0 && max >= min => Ok(Some((min as u32, max as u32))),
        _ => Ok(None),
    }
}

/// Result of reconciling cached messages in a UID window against server `(UID FLAGS)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlagReconcileOutcome {
    pub updated: usize,
    pub removed: usize,
}

impl FlagReconcileOutcome {
    pub fn changed(self) -> bool {
        self.updated > 0 || self.removed > 0
    }
}

/// Reconcile cached rows in `[min_uid, max_uid]` against authoritative server
/// `uid -> (seen, flagged)` flags returned by `UID FETCH min:max (UID FLAGS)`.
///
/// Updates only rows whose `seen` or `flagged` actually differ (never touches
/// FTS-indexed columns), and deletes cached rows inside `[min_uid, max_uid]`
/// whose UID is missing from `server_flags` (expunged or moved elsewhere).
/// Leaves `folders.total_count`/`unread_count` untouched because IMAP `STATUS`
/// owns those server-authoritative counters.
pub fn reconcile_folder_flags(
    conn: &Connection,
    folder_id: i64,
    min_uid: u32,
    max_uid: u32,
    server_flags: &HashMap<u32, (bool, bool)>,
) -> Result<FlagReconcileOutcome> {
    let tx = conn
        .unchecked_transaction()
        .context("beginning flag reconcile transaction")?;
    let cached: Vec<(i64, u32, bool, bool)> = {
        let mut stmt = tx
            .prepare(
                "SELECT id, uid, seen, flagged FROM messages \
                 WHERE folder_id = ?1 AND uid >= ?2 AND uid <= ?3",
            )
            .context("preparing cached flag lookup")?;
        let rows = stmt
            .query_map(params![folder_id, min_uid, max_uid], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)? as u32,
                    r.get::<_, i64>(2)? != 0,
                    r.get::<_, i64>(3)? != 0,
                ))
            })
            .context("querying cached flags")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collecting cached flags")?;
        rows
    };

    let mut outcome = FlagReconcileOutcome::default();
    for (id, uid, seen, flagged) in cached {
        match server_flags.get(&uid) {
            Some(&(srv_seen, srv_flagged)) => {
                if srv_seen != seen || srv_flagged != flagged {
                    tx.execute(
                        "UPDATE messages SET seen = ?1, flagged = ?2 WHERE id = ?3",
                        params![srv_seen as i64, srv_flagged as i64, id],
                    )
                    .context("updating reconciled message flags")?;
                    outcome.updated += 1;
                }
            }
            None => {
                tx.execute("DELETE FROM messages WHERE id = ?1", params![id])
                    .context("pruning externally removed message")?;
                outcome.removed += 1;
            }
        }
    }
    tx.commit()
        .context("committing flag reconcile transaction")?;
    Ok(outcome)
}

/// Lowest UID currently cached for a folder (0 if empty).
pub fn min_uid(conn: &Connection, folder_id: i64) -> Result<u32> {
    let v: i64 = conn
        .query_row(
            "SELECT COALESCE(MIN(uid), 0) FROM messages WHERE folder_id = ?1",
            params![folder_id],
            |r| r.get(0),
        )
        .context("computing min uid")?;
    Ok(v as u32)
}

/// Remove a cached message by `(folder_id, uid)` (e.g. after expunging an old remote draft).
pub fn remove_message_by_uid(conn: &Connection, folder_id: i64, uid: u32) -> Result<bool> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
            params![folder_id, uid as i64],
            |r| r.get(0),
        )
        .optional()
        .context("looking up message by folder and uid")?;
    if let Some(id) = id {
        remove_message(conn, id)?;
        return Ok(true);
    }
    Ok(false)
}

/// A persisted compose draft row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftRow {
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

/// Input for [`upsert_draft`].
#[derive(Debug, Clone)]
pub struct DraftUpsert<'a> {
    pub id: Option<i64>,
    pub account_id: &'a str,
    pub to_addrs: &'a [String],
    pub cc_addrs: &'a [String],
    pub bcc_addrs: &'a [String],
    pub subject: &'a str,
    pub body_text: &'a str,
    pub reply_to_message_id: Option<i64>,
    pub attachments: &'a [String],
    /// Generated RFC 5322 Message-ID used when inserting a new draft (existing
    /// rows keep their stored `message_id`).
    pub message_id: &'a str,
    pub remote_folder_id: Option<i64>,
    pub remote_uid: Option<u32>,
    pub updated_at: &'a str,
}

fn read_draft_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DraftRow> {
    let to_json: String = r.get(2)?;
    let cc_json: String = r.get(3)?;
    let bcc_json: String = r.get(4)?;
    let att_json: String = r.get(8)?;
    let remote_uid: Option<i64> = r.get(11)?;
    Ok(DraftRow {
        id: r.get(0)?,
        account_id: r.get(1)?,
        to_addrs: serde_json::from_str(&to_json).unwrap_or_default(),
        cc_addrs: serde_json::from_str(&cc_json).unwrap_or_default(),
        bcc_addrs: serde_json::from_str(&bcc_json).unwrap_or_default(),
        subject: r.get(5)?,
        body_text: r.get(6)?,
        reply_to_message_id: r.get(7)?,
        attachments: serde_json::from_str(&att_json).unwrap_or_default(),
        message_id: r.get(9)?,
        remote_folder_id: r.get(10)?,
        remote_uid: remote_uid.and_then(|u| u32::try_from(u).ok()),
        updated_at: r.get(12)?,
    })
}

const DRAFT_COLUMNS: &str = "id, account_id, to_addrs, cc_addrs, bcc_addrs, subject, body_text, \
                             reply_to_message_id, attachments, message_id, remote_folder_id, \
                             remote_uid, updated_at";

/// Insert or update a local compose draft, returning the stored row.
pub fn upsert_draft(conn: &Connection, d: &DraftUpsert<'_>) -> Result<DraftRow> {
    let to_json = serde_json::to_string(d.to_addrs).unwrap_or_else(|_| "[]".into());
    let cc_json = serde_json::to_string(d.cc_addrs).unwrap_or_else(|_| "[]".into());
    let bcc_json = serde_json::to_string(d.bcc_addrs).unwrap_or_else(|_| "[]".into());
    let att_json = serde_json::to_string(d.attachments).unwrap_or_else(|_| "[]".into());

    let id = if let Some(existing_id) = d.id {
        let updated = conn
            .execute(
                "UPDATE drafts SET account_id = ?1, to_addrs = ?2, cc_addrs = ?3, bcc_addrs = ?4, \
                 subject = ?5, body_text = ?6, reply_to_message_id = ?7, attachments = ?8, \
                 remote_folder_id = COALESCE(?9, remote_folder_id), \
                 remote_uid = COALESCE(?10, remote_uid), updated_at = ?11 WHERE id = ?12",
                params![
                    d.account_id,
                    to_json,
                    cc_json,
                    bcc_json,
                    d.subject,
                    d.body_text,
                    d.reply_to_message_id,
                    att_json,
                    d.remote_folder_id,
                    d.remote_uid.map(i64::from),
                    d.updated_at,
                    existing_id,
                ],
            )
            .context("updating draft")?;
        if updated > 0 {
            existing_id
        } else {
            conn.execute(
                "INSERT INTO drafts (account_id, to_addrs, cc_addrs, bcc_addrs, subject, \
                 body_text, reply_to_message_id, attachments, message_id, remote_folder_id, \
                 remote_uid, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    d.account_id,
                    to_json,
                    cc_json,
                    bcc_json,
                    d.subject,
                    d.body_text,
                    d.reply_to_message_id,
                    att_json,
                    d.message_id,
                    d.remote_folder_id,
                    d.remote_uid.map(i64::from),
                    d.updated_at,
                ],
            )
            .context("inserting draft")?;
            conn.last_insert_rowid()
        }
    } else {
        conn.execute(
            "INSERT INTO drafts (account_id, to_addrs, cc_addrs, bcc_addrs, subject, \
             body_text, reply_to_message_id, attachments, message_id, remote_folder_id, \
             remote_uid, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                d.account_id,
                to_json,
                cc_json,
                bcc_json,
                d.subject,
                d.body_text,
                d.reply_to_message_id,
                att_json,
                d.message_id,
                d.remote_folder_id,
                d.remote_uid.map(i64::from),
                d.updated_at,
            ],
        )
        .context("inserting draft")?;
        conn.last_insert_rowid()
    };

    get_draft(conn, id)?.ok_or_else(|| anyhow::anyhow!("draft vanished after upsert"))
}

/// Read one draft by id.
pub fn get_draft(conn: &Connection, id: i64) -> Result<Option<DraftRow>> {
    conn.query_row(
        &format!("SELECT {DRAFT_COLUMNS} FROM drafts WHERE id = ?1"),
        params![id],
        read_draft_row,
    )
    .optional()
    .context("reading draft")
}

/// List all local drafts for an account, newest updated first.
pub fn list_drafts(conn: &Connection, account_id: &str) -> Result<Vec<DraftRow>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {DRAFT_COLUMNS} FROM drafts WHERE account_id = ?1 \
             ORDER BY updated_at DESC, id DESC"
        ))
        .context("preparing list_drafts")?;
    let rows = stmt
        .query_map(params![account_id], read_draft_row)
        .context("querying drafts")?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .context("reading draft rows")
}

/// Record the IMAP `\Drafts` folder id and UID for a synced draft.
pub fn set_draft_remote(
    conn: &Connection,
    id: i64,
    remote_folder_id: i64,
    remote_uid: Option<u32>,
) -> Result<bool> {
    let n = conn
        .execute(
            "UPDATE drafts SET remote_folder_id = ?1, remote_uid = ?2 WHERE id = ?3",
            params![remote_folder_id, remote_uid.map(i64::from), id],
        )
        .context("updating draft remote location")?;
    Ok(n > 0)
}

/// Delete a local draft, returning the deleted row (if it existed) so callers
/// can clean up its remote IMAP UID.
pub fn delete_draft(conn: &Connection, id: i64) -> Result<Option<DraftRow>> {
    let row = get_draft(conn, id)?;
    if row.is_some() {
        conn.execute("DELETE FROM drafts WHERE id = ?1", params![id])
            .context("deleting draft")?;
    }
    Ok(row)
}

/// Delete cached messages, folders, and drafts for an account (used on account removal).
pub fn delete_account_data(conn: &Connection, account_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM drafts WHERE account_id = ?1",
        params![account_id],
    )
    .context("deleting account drafts")?;
    conn.execute(
        "DELETE FROM messages WHERE folder_id IN \
         (SELECT id FROM folders WHERE account_id = ?1)",
        params![account_id],
    )
    .context("deleting account messages")?;
    conn.execute(
        "DELETE FROM folders WHERE account_id = ?1",
        params![account_id],
    )
    .context("deleting account folders")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_counts_are_independent_of_cached_message_count() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "account", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        set_folder_counts(&conn, folder_id, 1_497, 12).expect("set server counts");

        let message_id = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id,
                uid: 1_690,
                message_id: None,
                subject: "test".into(),
                from_name: "Sender".into(),
                from_addr: "sender@example.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-10T00:00:00Z".into(),
                snippet: String::new(),
                seen: true,
                flagged: false,
                has_attachments: false,
                rfc822_size: 100,
            },
        )
        .expect("cache one message");

        assert!(mark_seen(&conn, message_id, false).expect("mark unread"));
        adjust_folder_unread_count(&conn, folder_id, 1).expect("increment unread count");
        let folder = get_folder(&conn, folder_id)
            .expect("read folder")
            .expect("folder exists");
        assert_eq!(folder.total_count, 1_497);
        assert_eq!(folder.unread_count, 13);

        assert!(mark_seen(&conn, message_id, true).expect("mark read"));
        adjust_folder_unread_count(&conn, folder_id, -1).expect("decrement unread count");
        assert!(!mark_seen(&conn, message_id, true).expect("repeat mark read"));
        let folder = get_folder(&conn, folder_id)
            .expect("read folder")
            .expect("folder exists");
        assert_eq!(folder.total_count, 1_497);
        assert_eq!(folder.unread_count, 12);
    }

    #[test]
    fn reply_metadata_keeps_account_and_rfc_message_id() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "account", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        let local_id = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id,
                uid: 42,
                message_id: Some("<parent@example.com>".into()),
                subject: String::new(),
                from_name: String::new(),
                from_addr: "sender@example.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-12T00:00:00Z".into(),
                snippet: String::new(),
                seen: true,
                flagged: false,
                has_attachments: false,
                rfc822_size: 100,
            },
        )
        .expect("insert message");

        assert_eq!(
            get_reply_metadata(&conn, local_id).expect("read metadata"),
            Some(ReplyMetadata {
                account_id: "account".into(),
                message_id: Some("<parent@example.com>".into()),
                references: Vec::new(),
            })
        );

        let reply_to = vec!["Support <support@example.com>".into()];
        let refs = vec!["<root@example.com>".into(), "<mid@example.com>".into()];
        set_body(
            &conn,
            local_id,
            &BodyUpdate {
                text: Some("hello"),
                reply_to_addrs: &reply_to,
                references: &refs,
                ..Default::default()
            },
        )
        .expect("cache body with reply-to and references");

        let body = get_body(&conn, local_id)
            .expect("read body")
            .expect("message exists");
        assert_eq!(body.reply_to_addrs, reply_to);
        assert_eq!(
            get_reply_metadata(&conn, local_id).expect("read metadata after set_body"),
            Some(ReplyMetadata {
                account_id: "account".into(),
                message_id: Some("<parent@example.com>".into()),
                references: refs,
            })
        );
    }

    #[test]
    fn body_prefetch_is_bounded_prioritized_and_tracks_empty_bodies() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "account", "INBOX", FolderRole::Inbox, 1).expect("insert folder");

        let mut ids = Vec::new();
        for uid in 1..=6 {
            let id = upsert_message(
                &conn,
                &MessageUpsert {
                    folder_id,
                    uid,
                    message_id: None,
                    subject: format!("message {uid}"),
                    from_name: String::new(),
                    from_addr: "sender@example.com".into(),
                    to_addrs: Vec::new(),
                    cc_addrs: Vec::new(),
                    date: format!("2026-07-12T00:00:0{uid}Z"),
                    snippet: String::new(),
                    seen: uid != 2,
                    flagged: false,
                    has_attachments: false,
                    rfc822_size: if uid == 6 { 2_000_000 } else { 100 },
                },
            )
            .expect("insert message");
            ids.push(id);
        }

        let candidates =
            body_prefetch_candidates(&conn, folder_id, 5, 3, 1_048_576).expect("select candidates");
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].uid, 2, "unread messages come first");
        assert!(candidates.iter().all(|candidate| candidate.uid != 6));

        let empty_id = ids[1];
        set_body(&conn, empty_id, &BodyUpdate::default()).expect("cache empty body");
        let cached = get_body(&conn, empty_id)
            .expect("read body")
            .expect("message exists");
        assert!(cached.cached);
        assert!(cached.text.is_none());
        assert!(cached.html.is_none());
        let candidates = body_prefetch_candidates(&conn, folder_id, 5, 5, 1_048_576)
            .expect("select candidates again");
        assert!(candidates.iter().all(|candidate| candidate.id != empty_id));
    }

    #[test]
    fn replace_attachments_reconciles_has_attachments_and_lists_and_locates() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        let message_id = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id,
                uid: 5,
                message_id: None,
                subject: "s".into(),
                from_name: String::new(),
                from_addr: "a@b.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-14T00:00:00Z".into(),
                snippet: String::new(),
                seen: true,
                flagged: false,
                // Envelope heuristic guessed no attachment.
                has_attachments: false,
                rfc822_size: 100,
            },
        )
        .expect("insert message");

        let metas = vec![
            AttachmentMeta {
                part_index: 2,
                filename: "report.pdf".into(),
                mime_type: "application/pdf".into(),
                size_bytes: 1024,
                is_inline: false,
                content_id: None,
            },
            AttachmentMeta {
                part_index: 3,
                filename: String::new(),
                mime_type: "image/png".into(),
                size_bytes: 200,
                is_inline: true,
                content_id: Some("logo@x".into()),
            },
        ];
        replace_attachments(&conn, message_id, &metas).expect("store attachments");

        // has_attachments becomes true from the real parse (one non-inline part).
        let has: i64 = conn
            .query_row(
                "SELECT has_attachments FROM messages WHERE id = ?1",
                params![message_id],
                |r| r.get(0),
            )
            .expect("read has_attachments");
        assert_eq!(has, 1);

        let listed = list_attachments(&conn, message_id).expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].filename, "report.pdf");
        assert_eq!(listed[0].mime_type, "application/pdf");
        assert_eq!(listed[0].size_bytes, 1024);
        assert!(!listed[0].is_inline);
        assert!(listed[1].is_inline);

        // get_attachment joins through to the owning message/folder/account.
        let loc = get_attachment(&conn, listed[0].id)
            .expect("get")
            .expect("attachment exists");
        assert_eq!(loc.message_id, message_id);
        assert_eq!(loc.part_index, 2);
        assert_eq!(loc.uid, 5);
        assert_eq!(loc.account_id, "acct");
        assert_eq!(loc.folder_name, "INBOX");

        // Replacing with only inline attachments flips has_attachments back off.
        replace_attachments(
            &conn,
            message_id,
            &[AttachmentMeta {
                part_index: 1,
                filename: String::new(),
                mime_type: "image/gif".into(),
                size_bytes: 10,
                is_inline: true,
                content_id: Some("only-inline@x".into()),
            }],
        )
        .expect("replace attachments");
        let has: i64 = conn
            .query_row(
                "SELECT has_attachments FROM messages WHERE id = ?1",
                params![message_id],
                |r| r.get(0),
            )
            .expect("read has_attachments");
        assert_eq!(has, 0);
        assert_eq!(list_attachments(&conn, message_id).expect("list").len(), 1);

        // Deleting the message cascades to its attachment rows.
        conn.execute("DELETE FROM messages WHERE id = ?1", params![message_id])
            .expect("delete message");
        assert!(list_attachments(&conn, message_id)
            .expect("list")
            .is_empty());
    }

    #[test]
    fn replace_shipments_dedupes_on_reparse_and_cascades_on_delete() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        let message_id = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id,
                uid: 9,
                message_id: None,
                subject: "Your package has shipped".into(),
                from_name: String::new(),
                from_addr: "shipping@example.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-14T00:00:00Z".into(),
                snippet: String::new(),
                seen: true,
                flagged: false,
                has_attachments: false,
                rfc822_size: 100,
            },
        )
        .expect("insert message");

        let shipments = vec![
            ShipmentInsert {
                carrier: "ups".into(),
                tracking_number: Some("1Z999AA10123456784".into()),
                tracking_url: Some("https://www.ups.com/track?tracknum=1Z999AA10123456784".into()),
                order_id: None,
            },
            ShipmentInsert {
                carrier: "amazon".into(),
                tracking_number: None,
                tracking_url: None,
                order_id: Some("123-4567890-1234567".into()),
            },
        ];
        replace_shipments(&conn, message_id, &shipments).expect("store shipments");
        replace_shipments(&conn, message_id, &shipments).expect("re-store same shipments");

        // Re-parsing the same message (same extraction result) must not
        // accumulate duplicate rows.
        let listed = list_shipments(&conn, message_id).expect("list shipments");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].carrier, "ups");
        assert_eq!(
            listed[0].tracking_number.as_deref(),
            Some("1Z999AA10123456784")
        );
        assert_eq!(listed[1].carrier, "amazon");
        assert_eq!(listed[1].order_id.as_deref(), Some("123-4567890-1234567"));
        assert!(!listed[0].detected_at.is_empty());

        // A re-parse that finds fewer shipments drops the stale ones.
        replace_shipments(&conn, message_id, &shipments[..1]).expect("replace with fewer");
        assert_eq!(list_shipments(&conn, message_id).expect("list").len(), 1);

        // Deleting the message cascades to its shipment rows.
        conn.execute("DELETE FROM messages WHERE id = ?1", params![message_id])
            .expect("delete message");
        assert!(list_shipments(&conn, message_id).expect("list").is_empty());
    }

    /// Pins the capability the search feature depends on: the bundled SQLite must
    /// be compiled with `SQLITE_ENABLE_FTS5`. If this fails, the bundled build no
    /// longer enables FTS5 and search needs a rusqlite feature flag.
    #[test]
    fn fts5_is_compiled_into_bundled_sqlite() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        conn.execute_batch("CREATE VIRTUAL TABLE probe USING fts5(body);")
            .expect("bundled sqlite must expose FTS5");
    }

    #[test]
    fn set_flagged_reports_changes_and_persists() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        let id = insert_searchable(&conn, folder_id, 1, "s", "f", "a@b.com", "");

        assert!(set_flagged(&conn, id, true).expect("flag"));
        // Idempotent: no change on a repeat.
        assert!(!set_flagged(&conn, id, true).expect("flag again"));
        let flagged: i64 = conn
            .query_row(
                "SELECT flagged FROM messages WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .expect("read flagged");
        assert_eq!(flagged, 1);
        assert!(set_flagged(&conn, id, false).expect("unflag"));
    }

    #[test]
    fn remove_message_adjusts_counts_drops_fts_and_cascades_attachments() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        conn.execute_batch("PRAGMA foreign_keys=ON;")
            .expect("enable foreign keys");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        set_folder_counts(&conn, folder_id, 2, 1).expect("set server counts");

        // One seen message and one unseen message.
        let seen_id = insert_searchable(&conn, folder_id, 1, "alpha", "f", "a@b.com", "");
        let unseen_id = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id,
                uid: 2,
                message_id: None,
                subject: "beta unique".into(),
                from_name: String::new(),
                from_addr: "c@d.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-14T00:00:02Z".into(),
                snippet: String::new(),
                seen: false,
                flagged: false,
                has_attachments: false,
                rfc822_size: 100,
            },
        )
        .expect("insert unseen message");

        // Attach a row so we can verify the cascade.
        replace_attachments(
            &conn,
            seen_id,
            &[AttachmentMeta {
                part_index: 2,
                filename: "a.pdf".into(),
                mime_type: "application/pdf".into(),
                size_bytes: 10,
                is_inline: false,
                content_id: None,
            }],
        )
        .expect("attach");

        // Removing the seen message: total down by one, unread unchanged.
        remove_message(&conn, seen_id).expect("remove seen");
        let folder = get_folder(&conn, folder_id)
            .expect("read folder")
            .expect("folder exists");
        assert_eq!(folder.total_count, 1);
        assert_eq!(folder.unread_count, 1);
        // FTS row gone: the subject no longer matches.
        assert!(search_messages(&conn, "alpha", None, 0, 50)
            .expect("search")
            .is_empty());
        // Attachment cascade fired.
        assert!(list_attachments(&conn, seen_id).expect("list").is_empty());

        // Removing the unseen message: both counts drop by one.
        remove_message(&conn, unseen_id).expect("remove unseen");
        let folder = get_folder(&conn, folder_id)
            .expect("read folder")
            .expect("folder exists");
        assert_eq!(folder.total_count, 0);
        assert_eq!(folder.unread_count, 0);

        // Removing a nonexistent row is a no-op and floors at zero.
        remove_message(&conn, 99_999).expect("remove missing");
        let folder = get_folder(&conn, folder_id)
            .expect("read folder")
            .expect("folder exists");
        assert_eq!(folder.total_count, 0);
        assert_eq!(folder.unread_count, 0);
    }

    #[test]
    fn mark_seen_for_message_id_siblings_updates_other_folders_only() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (inbox_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("inbox");
        let (archive_id, _) =
            upsert_folder(&conn, "acct", "All Mail", FolderRole::Archive, 1).expect("archive");
        let (other_acct_folder, _) =
            upsert_folder(&conn, "other-acct", "INBOX", FolderRole::Inbox, 1).expect("other acct");
        set_folder_counts(&conn, inbox_id, 5, 2).expect("set inbox counts");
        set_folder_counts(&conn, archive_id, 5, 2).expect("set archive counts");
        set_folder_counts(&conn, other_acct_folder, 5, 2).expect("set other acct counts");

        let shared_message_id = "<gmail-shared@example.com>";
        let make = |folder_id: i64, uid: u32, account: &str| {
            upsert_message(
                &conn,
                &MessageUpsert {
                    folder_id,
                    uid,
                    message_id: Some(shared_message_id.into()),
                    subject: "s".into(),
                    from_name: String::new(),
                    from_addr: "a@b.com".into(),
                    to_addrs: Vec::new(),
                    cc_addrs: Vec::new(),
                    date: format!("2026-07-14T00:00:{uid:02}Z"),
                    snippet: String::new(),
                    seen: false,
                    flagged: false,
                    has_attachments: false,
                    rfc822_size: 100,
                },
            )
            .unwrap_or_else(|_| panic!("insert message for {account}"))
        };

        let inbox_row = make(inbox_id, 1, "acct");
        let archive_row = make(archive_id, 1, "acct");
        // Same Message-ID under a *different* account must never be touched.
        let other_acct_row = make(other_acct_folder, 1, "other-acct");

        // A distinct message in the archive folder (different Message-ID)
        // must never be touched either.
        let unrelated_row = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id: archive_id,
                uid: 2,
                message_id: Some("<unrelated@example.com>".into()),
                subject: "s".into(),
                from_name: String::new(),
                from_addr: "a@b.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-14T00:00:02Z".into(),
                snippet: String::new(),
                seen: false,
                flagged: false,
                has_attachments: false,
                rfc822_size: 100,
            },
        )
        .expect("insert unrelated message");

        // Mark the inbox copy seen (as `mark_read` already did for the row
        // itself), then propagate to siblings sharing the Message-ID.
        assert!(mark_seen(&conn, inbox_row, true).expect("mark inbox copy seen"));
        let changed =
            mark_seen_for_message_id_siblings(&conn, "acct", shared_message_id, inbox_row, true)
                .expect("propagate to siblings");

        assert_eq!(changed, vec![archive_id]);

        let read_seen = |id: i64| -> bool {
            conn.query_row(
                "SELECT seen FROM messages WHERE id = ?1",
                params![id],
                |r| r.get::<_, i64>(0),
            )
            .expect("read seen")
                != 0
        };
        assert!(read_seen(archive_row), "archive sibling marked seen");
        assert!(
            !read_seen(other_acct_row),
            "other account's copy must be untouched"
        );
        assert!(
            !read_seen(unrelated_row),
            "message with a different Message-ID must be untouched"
        );

        // Unread counts: archive folder drops by one; other account/folder
        // and the (already updated by the caller) inbox folder are
        // untouched by this call.
        let archive = get_folder(&conn, archive_id).unwrap().unwrap();
        assert_eq!(archive.unread_count, 1);
        let other = get_folder(&conn, other_acct_folder).unwrap().unwrap();
        assert_eq!(other.unread_count, 2);

        // Calling again is a no-op: both rows already match `seen = true`.
        let changed_again =
            mark_seen_for_message_id_siblings(&conn, "acct", shared_message_id, inbox_row, true)
                .expect("second propagate is a no-op");
        assert!(changed_again.is_empty());
    }

    #[test]
    fn heal_cached_snippets_recomputes_stale_rows_and_skips_current_ones() {
        use crate::sync::imap::snippet_for_body;

        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        let read_snippet = |id: i64| -> String {
            conn.query_row(
                "SELECT snippet FROM messages WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .expect("read snippet")
        };

        // A cached body whose stored snippet predates the entity-padding
        // cleanup: literal &zwnj; padding survived into the snippet.
        let entity_text = "A Message From Our Team &zwnj; &zwnj; &zwnj; Real update here";
        let stale_id = insert_searchable(
            &conn,
            folder_id,
            1,
            "Wilson",
            "Team",
            "team@example.com",
            "",
        );
        set_body(
            &conn,
            stale_id,
            &BodyUpdate {
                text: Some(entity_text),
                // Simulate the old logic having stored a padded snippet. The
                // "staletoken" marker lets the FTS assertion below prove the
                // snippet column was re-indexed without colliding with the
                // body_text column (which legitimately keeps the raw entities).
                snippet: Some("staletoken A Message From Our Team &zwnj; &zwnj; Real update here"),
                ..Default::default()
            },
        )
        .expect("cache body with stale snippet");

        // A cached body whose snippet already matches the current logic.
        let fresh_text = "Hi team, quick update on the roadmap for next week.";
        let fresh_id =
            insert_searchable(&conn, folder_id, 2, "Roadmap", "PM", "pm@example.com", "");
        let fresh_snippet = snippet_for_body(Some(fresh_text), None);
        set_body(
            &conn,
            fresh_id,
            &BodyUpdate {
                text: Some(fresh_text),
                snippet: fresh_snippet.as_deref(),
                ..Default::default()
            },
        )
        .expect("cache body with current snippet");

        // An envelope-only row (no cached body) must never be touched.
        let uncached_id = insert_searchable(
            &conn,
            folder_id,
            3,
            "Envelope",
            "S",
            "s@example.com",
            "envelope snippet &zwnj; stays",
        );

        let changed = heal_cached_snippets(&conn, snippet_for_body).expect("heal");
        assert_eq!(changed, 1, "only the stale cached row is rewritten");
        assert_eq!(
            read_snippet(stale_id),
            "A Message From Our Team Real update here"
        );
        assert_eq!(read_snippet(fresh_id), fresh_text);
        assert_eq!(read_snippet(uncached_id), "envelope snippet &zwnj; stays");

        // The healed snippet is re-indexed (the FTS AFTER UPDATE trigger
        // fired): the old snippet's marker token no longer matches anything.
        assert!(
            search_messages(&conn, "staletoken", None, 0, 50)
                .expect("search")
                .is_empty(),
            "the stale snippet must be gone from the FTS index"
        );

        // Second run is a no-op: everything already matches current logic.
        let changed_again = heal_cached_snippets(&conn, snippet_for_body).expect("heal again");
        assert_eq!(changed_again, 0);
    }

    #[test]
    fn message_id_header_reads_null_and_present_values() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("folder");
        let with_id = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id,
                uid: 1,
                message_id: Some("<a@b.com>".into()),
                subject: String::new(),
                from_name: String::new(),
                from_addr: "a@b.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-14T00:00:00Z".into(),
                snippet: String::new(),
                seen: true,
                flagged: false,
                has_attachments: false,
                rfc822_size: 0,
            },
        )
        .expect("insert with id");
        let without_id = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id,
                uid: 2,
                message_id: None,
                subject: String::new(),
                from_name: String::new(),
                from_addr: "a@b.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-14T00:00:01Z".into(),
                snippet: String::new(),
                seen: true,
                flagged: false,
                has_attachments: false,
                rfc822_size: 0,
            },
        )
        .expect("insert without id");

        assert_eq!(
            message_id_header(&conn, with_id).expect("read"),
            Some("<a@b.com>".to_string())
        );
        assert_eq!(message_id_header(&conn, without_id).expect("read"), None);
        assert_eq!(
            message_id_header(&conn, 999_999).expect("read missing"),
            None
        );
    }

    #[test]
    fn increment_folder_counts_tracks_unseen() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "Archive", FolderRole::Archive, 1).expect("insert folder");
        set_folder_counts(&conn, folder_id, 5, 0).expect("set counts");

        increment_folder_counts(&conn, folder_id, false).expect("add seen");
        let folder = get_folder(&conn, folder_id).unwrap().unwrap();
        assert_eq!(folder.total_count, 6);
        assert_eq!(folder.unread_count, 0);

        increment_folder_counts(&conn, folder_id, true).expect("add unseen");
        let folder = get_folder(&conn, folder_id).unwrap().unwrap();
        assert_eq!(folder.total_count, 7);
        assert_eq!(folder.unread_count, 1);
    }

    #[test]
    fn find_folder_by_role_and_action_context_resolve() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (inbox_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("inbox");
        let (trash_id, _) =
            upsert_folder(&conn, "acct", "Trash", FolderRole::Trash, 1).expect("trash");
        // A different account's archive must not be resolved for "acct".
        upsert_folder(&conn, "other", "All Mail", FolderRole::Archive, 1).expect("other archive");

        assert_eq!(
            find_folder_by_role(&conn, "acct", FolderRole::Trash)
                .expect("find trash")
                .map(|f| f.id),
            Some(trash_id)
        );
        assert!(find_folder_by_role(&conn, "acct", FolderRole::Archive)
            .expect("find archive")
            .is_none());

        let msg_id = upsert_message(
            &conn,
            &MessageUpsert {
                folder_id: inbox_id,
                uid: 7,
                message_id: None,
                subject: "s".into(),
                from_name: String::new(),
                from_addr: "a@b.com".into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: "2026-07-14T00:00:00Z".into(),
                snippet: String::new(),
                seen: false,
                flagged: false,
                has_attachments: false,
                rfc822_size: 100,
            },
        )
        .expect("insert message");

        let ctx = message_action_context(&conn, msg_id)
            .expect("context")
            .expect("message exists");
        assert_eq!(
            ctx,
            MessageActionContext {
                folder_id: inbox_id,
                uid: 7,
                account_id: "acct".into(),
                folder_name: "INBOX".into(),
                folder_role: "inbox".into(),
                seen: false,
            }
        );
        assert!(message_action_context(&conn, 12_345)
            .expect("missing context")
            .is_none());
    }

    #[test]
    fn fts_query_builder_escapes_and_prefixes() {
        assert_eq!(build_fts_match("   "), None);
        assert_eq!(build_fts_match(""), None);
        assert_eq!(build_fts_match("hello"), Some("\"hello\"*".into()));
        assert_eq!(
            build_fts_match("hello world"),
            Some("\"hello\"* \"world\"*".into()),
        );
        // Embedded double quotes are doubled so they stay literal inside the token.
        assert_eq!(build_fts_match("a\"b"), Some("\"a\"\"b\"*".into()));
    }

    fn insert_searchable(
        conn: &Connection,
        folder_id: i64,
        uid: u32,
        subject: &str,
        from_name: &str,
        from_addr: &str,
        snippet: &str,
    ) -> i64 {
        upsert_message(
            conn,
            &MessageUpsert {
                folder_id,
                uid,
                message_id: None,
                subject: subject.into(),
                from_name: from_name.into(),
                from_addr: from_addr.into(),
                to_addrs: Vec::new(),
                cc_addrs: Vec::new(),
                date: format!("2026-07-12T00:00:{uid:02}Z"),
                snippet: snippet.into(),
                seen: true,
                flagged: false,
                has_attachments: false,
                rfc822_size: 100,
            },
        )
        .expect("insert message")
    }

    #[test]
    fn adversarial_queries_never_raise_fts_syntax_errors() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        insert_searchable(
            &conn,
            folder_id,
            1,
            "Quarterly report",
            "Finance",
            "finance@example.com",
            "numbers inside",
        );

        // Each of these embeds FTS5 query operators / punctuation as literal text.
        for q in [
            "AND",
            "OR",
            "NEAR",
            "report AND finance",
            "foo-bar",
            "(unbalanced",
            "a\"b",
            "*",
            "col:val",
            "^caret",
            "報告",
        ] {
            let hits = search_messages(&conn, q, None, 0, 50)
                .unwrap_or_else(|e| panic!("query {q:?} must not error: {e}"));
            // We only assert it does not raise a syntax error; matches are optional.
            let _ = hits;
        }
    }

    #[test]
    fn search_matches_each_indexed_column_and_prefixes() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        let id = insert_searchable(
            &conn,
            folder_id,
            1,
            "Invoice attached",
            "Alice Merchant",
            "billing@shop.example",
            "your receipt is ready",
        );

        // Subject, from_name, from_addr, and snippet are all searchable.
        for q in ["invoice", "merchant", "shop.example", "receipt"] {
            let hits = search_messages(&conn, q, None, 0, 50).expect("search");
            assert_eq!(hits.len(), 1, "query {q:?} should match");
            assert_eq!(hits[0].msg.id, id);
        }

        // Prefix matching: a partial token still matches.
        let hits = search_messages(&conn, "invo", None, 0, 50).expect("prefix search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].msg.id, id);

        // A token that appears nowhere returns nothing.
        assert!(search_messages(&conn, "zzznomatch", None, 0, 50)
            .expect("search")
            .is_empty());
    }

    #[test]
    fn search_indexes_body_text_after_set_body() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        let id = insert_searchable(&conn, folder_id, 1, "Meeting", "Bob", "bob@example.com", "");

        // Body is not cached yet — a body-only term does not match.
        assert!(search_messages(&conn, "asparagus", None, 0, 50)
            .expect("search")
            .is_empty());

        // Caching the body fires the AFTER UPDATE trigger and indexes body_text.
        set_body(
            &conn,
            id,
            &BodyUpdate {
                text: Some("the asparagus harvest was excellent"),
                snippet: Some("the asparagus harvest"),
                ..Default::default()
            },
        )
        .expect("set body");

        let hits = search_messages(&conn, "asparagus", None, 0, 50).expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].msg.id, id);
    }

    #[test]
    fn envelope_resync_with_empty_snippet_keeps_body_derived_snippet() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("insert folder");
        let read_snippet = |id: i64| -> String {
            conn.query_row(
                "SELECT snippet FROM messages WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .expect("read snippet")
        };

        // Envelope sync stores the message with an empty snippet.
        let id = insert_searchable(&conn, folder_id, 7, "Sale", "Shop", "shop@example.com", "");
        assert_eq!(read_snippet(id), "");

        // Body prefetch derives a real snippet.
        set_body(
            &conn,
            id,
            &BodyUpdate {
                text: Some("Big Sale! View in browser"),
                snippet: Some("Big Sale! View in browser"),
                ..Default::default()
            },
        )
        .expect("set body");
        assert_eq!(read_snippet(id), "Big Sale! View in browser");

        // A later envelope re-sync upserts the same (folder_id, uid) with an
        // empty snippet; the body-derived snippet must survive.
        let id_again =
            insert_searchable(&conn, folder_id, 7, "Sale", "Shop", "shop@example.com", "");
        assert_eq!(id_again, id, "upsert hits the same row");
        assert_eq!(read_snippet(id), "Big Sale! View in browser");

        // A non-empty incoming snippet still overwrites.
        insert_searchable(
            &conn,
            folder_id,
            7,
            "Sale",
            "Shop",
            "shop@example.com",
            "fresher snippet",
        );
        assert_eq!(read_snippet(id), "fresher snippet");
    }

    #[test]
    fn search_scopes_to_account_and_drops_deleted_rows() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_a, _) =
            upsert_folder(&conn, "acct-a", "INBOX", FolderRole::Inbox, 1).expect("folder a");
        let (folder_b, _) =
            upsert_folder(&conn, "acct-b", "INBOX", FolderRole::Inbox, 1).expect("folder b");
        insert_searchable(&conn, folder_a, 1, "shared keyword", "A", "a@a.example", "");
        insert_searchable(&conn, folder_b, 1, "shared keyword", "B", "b@b.example", "");

        // Unscoped search sees both accounts.
        assert_eq!(
            search_messages(&conn, "shared", None, 0, 50)
                .expect("search")
                .len(),
            2
        );
        // Scoped search sees only the requested account.
        let scoped = search_messages(&conn, "shared", Some("acct-a"), 0, 50).expect("search");
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].account_id, "acct-a");

        // Deleting an account's cached rows removes them from the index (AFTER DELETE).
        delete_account_data(&conn, "acct-a").expect("delete account data");
        let after = search_messages(&conn, "shared", None, 0, 50).expect("search");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].account_id, "acct-b");
    }

    #[test]
    fn reconcile_folder_flags_updates_changed_prunes_missing_and_respects_window() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");
        let (folder_id, _) =
            upsert_folder(&conn, "acct", "INBOX", FolderRole::Inbox, 1).expect("folder");
        set_folder_counts(&conn, folder_id, 4, 2).expect("counts");

        let insert_uid = |uid: u32, seen: bool, flagged: bool, subject: &str| {
            upsert_message(
                &conn,
                &MessageUpsert {
                    folder_id,
                    uid,
                    message_id: None,
                    subject: subject.into(),
                    from_name: "Sender".into(),
                    from_addr: "s@example.com".into(),
                    to_addrs: Vec::new(),
                    cc_addrs: Vec::new(),
                    date: format!("2026-07-{uid:02}T00:00:00Z"),
                    snippet: String::new(),
                    seen,
                    flagged,
                    has_attachments: false,
                    rfc822_size: 100,
                },
            )
            .expect("insert")
        };

        // Older row outside the bounded recent window (uid 10).
        insert_uid(10, false, false, "old keep");
        // Inside the window: 20 changes seen+flagged, 21 stays identical, 22 was deleted on server.
        insert_uid(20, false, false, "changed");
        insert_uid(21, true, false, "unchanged");
        insert_uid(22, false, false, "deleted elsewhere");

        // Bounded window of newest 3 covers 20..=22, leaving 10 untouched.
        assert_eq!(
            cached_uid_window_up_to(&conn, folder_id, 22, Some(3)).expect("bounded window"),
            Some((20, 22))
        );
        assert_eq!(
            cached_uid_window_up_to(&conn, folder_id, 22, None).expect("full window"),
            Some((10, 22))
        );

        let mut server = HashMap::new();
        server.insert(20, (true, true));
        server.insert(21, (true, false));
        // UID 22 intentionally absent (removed on another client).

        let outcome = reconcile_folder_flags(&conn, folder_id, 20, 22, &server).expect("reconcile");
        assert_eq!(
            outcome,
            FlagReconcileOutcome {
                updated: 1,
                removed: 1,
            }
        );

        // Second pass with identical server state is a no-op.
        let again = reconcile_folder_flags(&conn, folder_id, 20, 22, &server).expect("reconcile 2");
        assert!(!again.changed());

        let rows = page_messages(&conn, folder_id, 0, 10).expect("page");
        let by_uid: HashMap<i64, (bool, bool)> =
            rows.iter().map(|r| (r.uid, (r.seen, r.flagged))).collect();
        // Outside window (10) untouched; 20 updated; 21 unchanged; 22 pruned (also from FTS).
        assert_eq!(by_uid.get(&10), Some(&(false, false)));
        assert_eq!(by_uid.get(&20), Some(&(true, true)));
        assert_eq!(by_uid.get(&21), Some(&(true, false)));
        assert!(!by_uid.contains_key(&22));
        assert!(search_messages(&conn, "deleted elsewhere", None, 0, 10)
            .expect("fts search")
            .is_empty());
    }

    #[test]
    fn history_complete_migrates_existing_folders_and_resets_on_uidvalidity_change() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        // Pre-migration schema without `history_complete`.
        conn.execute_batch(
            r#"
CREATE TABLE folders (
  id INTEGER PRIMARY KEY,
  account_id TEXT NOT NULL,
  name TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'normal',
  uidvalidity INTEGER NOT NULL DEFAULT 0,
  last_seen_uid INTEGER NOT NULL DEFAULT 0,
  unread_count INTEGER NOT NULL DEFAULT 0,
  total_count INTEGER NOT NULL DEFAULT 0,
  UNIQUE(account_id, name)
);
CREATE TABLE messages (
  id INTEGER PRIMARY KEY,
  folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
  uid INTEGER NOT NULL,
  message_id TEXT,
  subject TEXT NOT NULL DEFAULT '',
  from_name TEXT NOT NULL DEFAULT '',
  from_addr TEXT NOT NULL DEFAULT '',
  to_addrs TEXT NOT NULL DEFAULT '[]',
  cc_addrs TEXT NOT NULL DEFAULT '[]',
  date TEXT NOT NULL,
  snippet TEXT NOT NULL DEFAULT '',
  seen INTEGER NOT NULL DEFAULT 0,
  flagged INTEGER NOT NULL DEFAULT 0,
  has_attachments INTEGER NOT NULL DEFAULT 0,
  rfc822_size INTEGER NOT NULL DEFAULT 0,
  body_text TEXT, body_html TEXT,
  body_cached INTEGER NOT NULL DEFAULT 0,
  UNIQUE(folder_id, uid)
);
INSERT INTO folders (id, account_id, name, role, uidvalidity, total_count)
  VALUES (1, 'a1', 'INBOX', 'inbox', 10, 500);
INSERT INTO folders (id, account_id, name, role, uidvalidity, total_count)
  VALUES (2, 'a2', 'INBOX', 'inbox', 20, 2);
INSERT INTO messages (folder_id, uid, date) VALUES (1, 300, '2026-07-10T00:00:00Z');
INSERT INTO messages (folder_id, uid, date) VALUES (1, 305, '2026-07-11T00:00:00Z');
INSERT INTO messages (folder_id, uid, date) VALUES (2, 1, '2026-07-10T00:00:00Z');
INSERT INTO messages (folder_id, uid, date) VALUES (2, 2, '2026-07-11T00:00:00Z');
"#,
        )
        .expect("seed pre-migration schema");

        init_schema(&conn).expect("migrate schema");

        // Verify reply_to_addrs and references_hdr columns were added and default to empty.
        assert!(message_column_exists(&conn, "reply_to_addrs").expect("check reply_to_addrs"));
        assert!(message_column_exists(&conn, "references_hdr").expect("check references_hdr"));
        let migrated_meta = get_reply_metadata(&conn, 1)
            .expect("read migrated metadata")
            .expect("message 1 exists");
        assert!(migrated_meta.references.is_empty());

        let f1 = get_folder(&conn, 1).expect("f1").expect("exists");
        assert_eq!(f1.cached_count, 2);
        assert!(!f1.history_complete);
        assert_eq!(min_uid(&conn, 1).expect("min_uid f1"), 300);

        let f2 = get_folder(&conn, 2).expect("f2").expect("exists");
        assert_eq!(f2.cached_count, 2);
        assert!(f2.history_complete);

        let incomplete = list_incomplete_inbox_folders(&conn).expect("incomplete inboxes");
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].id, 1);

        // Marking complete removes it from incomplete inboxes, and a UIDVALIDITY
        // change resets history_complete back to false alongside wiping messages.
        set_folder_history_complete(&conn, 1, true).expect("mark complete");
        assert!(list_incomplete_inbox_folders(&conn)
            .expect("incomplete after mark")
            .is_empty());

        let (id, wiped) =
            upsert_folder(&conn, "a1", "INBOX", FolderRole::Inbox, 11).expect("bump uidvalidity");
        assert_eq!(id, 1);
        assert!(wiped);
        let f1_after = get_folder(&conn, 1).expect("f1 after").expect("exists");
        assert!(!f1_after.history_complete);
        assert_eq!(f1_after.cached_count, 0);
        assert_eq!(min_uid(&conn, 1).expect("min_uid empty"), 0);
    }

    #[test]
    fn drafts_crud_preserves_message_id_and_cleans_up_on_account_delete() {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        init_schema(&conn).expect("initialize schema");

        let to = vec!["alice@example.com".into()];
        let atts = vec!["/tmp/a.pdf".into()];
        let created = upsert_draft(
            &conn,
            &DraftUpsert {
                id: None,
                account_id: "a1",
                to_addrs: &to,
                cc_addrs: &[],
                bcc_addrs: &[],
                subject: "First draft",
                body_text: "Hello",
                reply_to_message_id: Some(7),
                attachments: &atts,
                message_id: "<d1@example.com>",
                remote_folder_id: None,
                remote_uid: None,
                updated_at: "2026-11-29T10:00:00Z",
            },
        )
        .expect("create draft");
        assert_eq!(created.message_id, "<d1@example.com>");
        assert_eq!(created.attachments, atts);

        // Updating preserves the original `message_id`.
        let updated = upsert_draft(
            &conn,
            &DraftUpsert {
                id: Some(created.id),
                account_id: "a1",
                to_addrs: &to,
                cc_addrs: &[],
                bcc_addrs: &[],
                subject: "Updated draft",
                body_text: "Hello world",
                reply_to_message_id: Some(7),
                attachments: &[],
                message_id: "<ignored-new@example.com>",
                remote_folder_id: None,
                remote_uid: None,
                updated_at: "2026-11-29T10:05:00Z",
            },
        )
        .expect("update draft");
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.message_id, "<d1@example.com>");
        assert_eq!(updated.subject, "Updated draft");
        assert!(updated.attachments.is_empty());

        assert!(set_draft_remote(&conn, created.id, 9, Some(42)).expect("set remote"));
        let listed = list_drafts(&conn, "a1").expect("list drafts");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].remote_folder_id, Some(9));
        assert_eq!(listed[0].remote_uid, Some(42));

        let deleted = delete_draft(&conn, created.id)
            .expect("delete draft")
            .expect("row existed");
        assert_eq!(deleted.remote_uid, Some(42));
        assert!(list_drafts(&conn, "a1").expect("empty").is_empty());

        // Deleting account data wipes its drafts too.
        let _d2 = upsert_draft(
            &conn,
            &DraftUpsert {
                id: None,
                account_id: "a1",
                to_addrs: &[],
                cc_addrs: &[],
                bcc_addrs: &[],
                subject: "Orphan check",
                body_text: "",
                reply_to_message_id: None,
                attachments: &[],
                message_id: "<d2@example.com>",
                remote_folder_id: None,
                remote_uid: None,
                updated_at: "2026-11-29T10:06:00Z",
            },
        )
        .expect("create d2");
        delete_account_data(&conn, "a1").expect("delete account data");
        assert!(list_drafts(&conn, "a1").expect("wiped").is_empty());
    }
}
