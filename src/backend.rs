//! The backend service the UI drives: every operation the UI can request.
//!
//! These methods were the Tauri command handlers; they keep the same names,
//! validation, and error strings (see `docs/ARCHITECTURE.md`, "Commands"). They
//! validate inputs, delegate to the `store`/`sync`/`auth` modules, and translate
//! errors to [`AppError`] so the UI can show them verbatim in a toast. Async
//! methods do network I/O and must run on the backend's tokio runtime
//! ([`Backend::runtime`]); sync ones are quick local reads/writes.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use crate::accounts::{self, Account, AccountKind, ImapTls};
use crate::error::{AppError, AppResult};
use crate::events::{AppEvent, Events};
use crate::settings::{self, Settings};
use crate::shipments;
use crate::store;
use crate::sync::imap as sync_imap;
use crate::sync::SyncManager;
use crate::update::{self, Found, Prepared, Relaunch, UpdateInfo, UpdateMode, Version};
use crate::wire::{
    AttachmentInfo, Draft, Folder, ImapAccountInput, MessageBody, MessageSummary, SaveDraftInput,
    SendMessageInput, Shipment,
};

/// A thread-safe handle to the single SQLite connection.
///
/// A `Mutex`-wrapped `Connection` behind an `Arc` is adequate for the current
/// scale (light, bursty query load from the UI and a handful of sync tasks).
pub type Db = Arc<Mutex<Connection>>;

/// Shared backend state: the database, the per-account sync tasks, the event
/// sink, and the tokio runtime everything async runs on.
pub struct Backend {
    db: Db,
    sync: SyncManager,
    events: Events,
    runtime: tokio::runtime::Handle,
    updates: Mutex<UpdateState>,
    /// Held while an update downloads and prepares, so two never run at once.
    installing: tokio::sync::Mutex<()>,
}

/// What the updater knows (see "Updates" in `docs/ARCHITECTURE.md`).
#[derive(Default)]
struct UpdateState {
    /// The newer version the last check found.
    found: Option<Found>,
    /// A downloaded, verified update, installed at exit.
    prepared: Option<(Version, Prepared)>,
    /// Whether to start the new version after installing it.
    relaunch: Option<Relaunch>,
    /// The last `UpdateAvailable` sent: version and `ready`.
    announced: Option<(Version, bool)>,
}

/// How long after start the first background update check runs, and the gap between them.
const FIRST_UPDATE_CHECK: std::time::Duration = std::time::Duration::from_secs(60);
const UPDATE_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

impl Backend {
    /// Build the backend over an open database. `runtime` hosts sync tasks and
    /// async operations; `events` receives every backend event.
    pub fn new(conn: Connection, events: Events, runtime: tokio::runtime::Handle) -> Arc<Self> {
        Arc::new_cyclic(|weak: &std::sync::Weak<Backend>| {
            let weak = weak.clone();
            let action_runtime = runtime.clone();
            let on_action: crate::notifications::ActionHandler = Arc::new(move |action| {
                let Some(backend) = weak.upgrade() else {
                    return;
                };
                action_runtime.spawn(async move {
                    let result = match action {
                        crate::notifications::TriageAction::MarkRead(id) => {
                            backend.mark_read(id, true).await
                        }
                        crate::notifications::TriageAction::Archive(id) => {
                            backend.archive_message(id).await
                        }
                    };
                    if let Err(err) = result {
                        tracing::warn!(?action, error = %err, "notification triage action failed");
                    }
                });
            });
            Backend {
                db: Arc::new(Mutex::new(conn)),
                sync: SyncManager::new(runtime.clone(), on_action),
                events,
                runtime,
                updates: Mutex::new(UpdateState::default()),
                installing: tokio::sync::Mutex::new(()),
            }
        })
    }

    /// The tokio runtime async operations must run on.
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }

    /// The event sink (shared with notifications and the theme watcher).
    pub fn events(&self) -> &Events {
        &self.events
    }

    /// Start background sync for every configured account (startup).
    pub fn start_all_syncs(&self) {
        match accounts::load_accounts() {
            Ok(accounts) => {
                for account in accounts {
                    self.start_sync(account);
                }
            }
            Err(err) => tracing::warn!(error = %err, "failed to load accounts at startup"),
        }
    }

    /// Spawn (or respawn) an account's sync task.
    fn start_sync(&self, account: Account) {
        self.sync
            .start(self.events.clone(), self.db.clone(), account);
    }

    /// List all configured accounts (public projection).
    pub fn list_accounts(&self) -> AppResult<Vec<accounts::AccountPublic>> {
        let accounts = accounts::load_accounts().map_err(AppError::from)?;
        Ok(accounts.iter().map(Account::public).collect())
    }

    /// Add a plain IMAP account, validating credentials by connecting first.
    pub async fn add_imap_account(
        &self,
        input: ImapAccountInput,
    ) -> AppResult<accounts::AccountPublic> {
        let id = uuid::Uuid::new_v4().to_string();
        let account = Account {
            id: id.clone(),
            email: input.email.clone(),
            display_name: input.display_name.clone(),
            kind: AccountKind::Imap,
            imap_host: input.imap_host.clone(),
            imap_port: input.imap_port,
            imap_tls: input.imap_tls,
            smtp_host: input.smtp_host.clone(),
            smtp_port: input.smtp_port,
            username: input.username.clone(),
        };

        // Store the password in the keyring, then validate by connecting.
        accounts::set_imap_password(&id, &input.password).map_err(AppError::from)?;

        if let Err(err) = sync_imap::connect(&account).await {
            // Roll back the secret we just stored.
            accounts::delete_secrets(&id, AccountKind::Imap);
            return Err(AppError::msg(format!(
                "Could not connect to the IMAP server: {err}"
            )));
        }

        accounts::add_account_to_disk(&account).map_err(AppError::from)?;

        // Kick off background sync.
        self.start_sync(account.clone());

        Ok(account.public())
    }

    /// Add an IMAP account handed over by Postmaster: refused if Cosmic Mail already has the
    /// address, otherwise exactly [`Backend::add_imap_account`], then the UI is told to reload.
    pub async fn add_handed_over_account(
        &self,
        input: ImapAccountInput,
    ) -> AppResult<accounts::AccountPublic> {
        let exists = accounts::load_accounts()
            .map_err(AppError::from)?
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(&input.email));
        if exists {
            return Err(AppError::msg(format!(
                "{} is already in Cosmic Mail",
                input.email
            )));
        }
        let account = self.add_imap_account(input).await?;
        self.events.emit(AppEvent::AccountsChanged);
        Ok(account)
    }

    /// Remove the account with this address, for Postmaster after it deletes the mailbox:
    /// exactly [`Backend::remove_account`], then the UI is told to reload.
    pub fn remove_account_by_email(&self, email: &str) -> AppResult<()> {
        let account = accounts::load_accounts()
            .map_err(AppError::from)?
            .into_iter()
            .find(|a| a.email.eq_ignore_ascii_case(email))
            .ok_or_else(|| AppError::msg(format!("{email} isn't in Cosmic Mail")))?;
        self.remove_account(account.id)?;
        self.events.emit(AppEvent::AccountsChanged);
        Ok(())
    }

    /// Run the interactive Gmail OAuth flow and register the account.
    pub async fn start_gmail_oauth(&self) -> AppResult<accounts::AccountPublic> {
        let outcome = crate::auth::oauth::run_oauth_flow()
            .await
            .map_err(AppError::from)?;

        // Reuse an existing account for this email if present.
        let existing = accounts::load_accounts()
            .map_err(AppError::from)?
            .into_iter()
            .find(|a| a.email == outcome.email && a.kind == AccountKind::Gmail);

        let account = match existing {
            Some(a) => a,
            None => Account {
                id: uuid::Uuid::new_v4().to_string(),
                email: outcome.email.clone(),
                display_name: outcome.email.clone(),
                kind: AccountKind::Gmail,
                imap_host: "imap.gmail.com".to_string(),
                imap_port: 993,
                imap_tls: ImapTls::Implicit,
                smtp_host: "smtp.gmail.com".to_string(),
                smtp_port: 587,
                username: outcome.email.clone(),
            },
        };

        accounts::set_oauth_refresh_token(&account.id, &outcome.refresh_token)
            .map_err(AppError::from)?;
        crate::auth::oauth::cache_token(&account.id, &outcome.access_token, outcome.expires_in);

        // Persist if new.
        if accounts::load_accounts()
            .map_err(AppError::from)?
            .iter()
            .all(|a| a.id != account.id)
        {
            accounts::add_account_to_disk(&account).map_err(AppError::from)?;
        }

        self.start_sync(account.clone());

        Ok(account.public())
    }

    /// Re-run the interactive Gmail OAuth consent for an existing account.
    ///
    /// Recovers from dead credentials (e.g. the 7-day refresh-token expiry of a
    /// "Testing"-status Google OAuth client) in place: the account, its folders,
    /// and its cached mail are untouched — only the keyring refresh token is
    /// replaced. Errors without storing anything if the completed consent belongs
    /// to a different Google account than the one being reconnected.
    pub async fn reauth_gmail_account(
        &self,
        account_id: String,
    ) -> AppResult<accounts::AccountPublic> {
        let account = load_account(&account_id)?;
        if account.kind != AccountKind::Gmail {
            return Err(AppError::msg(
                "Only Gmail accounts use OAuth re-authentication",
            ));
        }

        let outcome = crate::auth::oauth::run_oauth_flow()
            .await
            .map_err(AppError::from)?;

        if !outcome.email.eq_ignore_ascii_case(&account.email) {
            return Err(AppError::msg(format!(
                "You signed in as {}, but this account is {}. Sign in with the matching Google account.",
                outcome.email, account.email
            )));
        }

        accounts::set_oauth_refresh_token(&account.id, &outcome.refresh_token)
            .map_err(AppError::from)?;
        crate::auth::oauth::cache_token(&account.id, &outcome.access_token, outcome.expires_in);

        self.start_sync(account.clone());

        Ok(account.public())
    }

    /// Remove an account, its cached data, secrets, and running sync task.
    pub fn remove_account(&self, account_id: String) -> AppResult<()> {
        self.sync.stop(&account_id);

        let removed = accounts::remove_account_from_disk(&account_id).map_err(AppError::from)?;
        if let Some(account) = &removed {
            accounts::delete_secrets(&account.id, account.kind);
            if account.kind == AccountKind::Gmail {
                crate::auth::oauth::forget(&account.id);
            }
        }

        let conn = self
            .db
            .lock()
            .map_err(|_| AppError::msg("db lock poisoned"))?;
        store::delete_account_data(&conn, &account_id).map_err(AppError::from)?;
        Ok(())
    }

    /// Set the name mail from this account is sent under (trimmed; empty sends the bare
    /// address). Sending reads the account from disk, so the next message uses it.
    pub fn rename_account(
        &self,
        account_id: String,
        display_name: String,
    ) -> AppResult<accounts::AccountPublic> {
        accounts::rename_account_on_disk(&account_id, display_name.trim())
            .map_err(AppError::from)?
            .map(|a| a.public())
            .ok_or_else(|| AppError::msg("account not found"))
    }

    /// List a folder's folders.
    pub fn list_folders(&self, account_id: String) -> AppResult<Vec<Folder>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| AppError::msg("db lock poisoned"))?;
        let rows = store::list_folders(&conn, &account_id).map_err(AppError::from)?;
        Ok(rows.into_iter().map(Folder::from).collect())
    }

    /// Page messages for a folder, newest first.
    pub fn list_messages(
        &self,
        folder_id: i64,
        offset: i64,
        limit: i64,
    ) -> AppResult<Vec<MessageSummary>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| AppError::msg("db lock poisoned"))?;
        let folder = store::get_folder(&conn, folder_id)
            .map_err(AppError::from)?
            .ok_or_else(|| AppError::msg("folder not found"))?;
        let rows = store::page_messages(&conn, folder_id, offset, limit).map_err(AppError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| MessageSummary::from_row(r, folder.account_id.clone()))
            .collect())
    }

    /// Page messages across all inbox folders for all accounts, newest first.
    pub fn list_unified_messages(&self, offset: i64, limit: i64) -> AppResult<Vec<MessageSummary>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| AppError::msg("db lock poisoned"))?;
        let rows = store::page_unified_messages(&conn, offset, limit).map_err(AppError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| MessageSummary::from_row(r.msg, r.account_id))
            .collect())
    }

    /// Fetch up to `limit` older message envelopes from IMAP before a folder's
    /// oldest cached UID, caching them persistently in SQLite.
    pub async fn load_older_messages(&self, folder_id: i64, limit: u32) -> AppResult<u32> {
        let folder = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::get_folder(&conn, folder_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("folder not found"))?
        };
        if folder.history_complete {
            return Ok(0);
        }
        let account = load_account(&folder.account_id)?;
        crate::sync::backfill_folder(&self.events, &self.db, &account, folder_id, limit)
            .await
            .map_err(AppError::from)
    }

    /// Backfill up to `limit` older message envelopes from every account's
    /// incomplete `inbox`-role folder, for the unified inbox view.
    pub async fn load_older_unified_messages(&self, limit: u32) -> AppResult<u32> {
        let folders = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::list_incomplete_inbox_folders(&conn).map_err(AppError::from)?
        };
        if folders.is_empty() {
            return Ok(0);
        }

        let accounts = crate::accounts::load_accounts().map_err(AppError::from)?;
        let mut tasks = Vec::new();
        for folder in folders {
            let Some(account) = accounts.iter().find(|a| a.id == folder.account_id).cloned() else {
                continue;
            };
            let events = self.events.clone();
            let db = self.db.clone();
            tasks.push(async move {
                crate::sync::backfill_folder(&events, &db, &account, folder.id, limit).await
            });
        }
        if tasks.is_empty() {
            return Ok(0);
        }

        let results = futures::future::join_all(tasks).await;
        let mut total_added = 0u32;
        let mut any_ok = false;
        let mut first_err: Option<anyhow::Error> = None;
        for result in results {
            match result {
                Ok(n) => {
                    any_ok = true;
                    total_added = total_added.saturating_add(n);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "unified inbox backfill failed for one account");
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if any_ok {
            Ok(total_added)
        } else {
            Err(AppError::from(
                first_err.unwrap_or_else(|| anyhow::anyhow!("backfill failed")),
            ))
        }
    }

    /// Full-text search over the local cache, relevance-ranked.
    ///
    /// Searches cached envelopes and bodies via SQLite FTS5. When `account_id` is
    /// `null` the search spans every account; otherwise it is scoped to that
    /// account. This is local-cache-only — server-side IMAP SEARCH is not involved.
    pub fn search_messages(
        &self,
        query: String,
        account_id: Option<String>,
        offset: i64,
        limit: i64,
    ) -> AppResult<Vec<MessageSummary>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| AppError::msg("db lock poisoned"))?;
        let rows = store::search_messages(&conn, &query, account_id.as_deref(), offset, limit)
            .map_err(AppError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| MessageSummary::from_row(r.msg, r.account_id))
            .collect())
    }

    /// Get a message body, fetching from the server (and caching) if not present.
    pub async fn get_message_body(&self, message_id: i64) -> AppResult<MessageBody> {
        // Fast path: cached body.
        {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            if let Some(cached) = store::get_body(&conn, message_id).map_err(AppError::from)? {
                if cached.cached {
                    let attachments = store::list_attachments(&conn, message_id)
                        .map_err(AppError::from)?
                        .into_iter()
                        .map(AttachmentInfo::from)
                        .collect();
                    return Ok(MessageBody {
                        id: message_id,
                        html: cached.html,
                        text: cached.text,
                        to_addrs: cached.to_addrs,
                        cc_addrs: cached.cc_addrs,
                        reply_to_addrs: cached.reply_to_addrs,
                        attachments,
                    });
                }
            }
        }

        // Locate the message and its owning account/folder.
        let (_, uid, account_id, folder_name) = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::locate_message(&conn, message_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("message not found"))?
        };

        let account = load_account(&account_id)?;

        let mut session = sync_imap::connect(&account).await.map_err(AppError::from)?;
        sync_imap::select(&mut session, &folder_name)
            .await
            .map_err(AppError::from)?;
        let body = sync_imap::fetch_body(&mut session, uid)
            .await
            .map_err(AppError::from)?;
        let _ = session.logout().await;

        // Cache the fetched parts and attachment metadata.
        let attachments = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            let snippet = sync_imap::snippet_for_body(body.text.as_deref(), body.html.as_deref());
            store::set_body(
                &conn,
                message_id,
                &store::BodyUpdate {
                    text: body.text.as_deref(),
                    html: body.html.as_deref(),
                    to_addrs: &body.to_addrs,
                    cc_addrs: &body.cc_addrs,
                    reply_to_addrs: &body.reply_to_addrs,
                    references: &body.references,
                    snippet: snippet.as_deref(),
                },
            )
            .map_err(AppError::from)?;
            store::replace_attachments(&conn, message_id, &body.attachments)
                .map_err(AppError::from)?;

            let detected = shipments::extract_shipments(body.text.as_deref(), body.html.as_deref());
            let inserts: Vec<store::ShipmentInsert> =
                detected.into_iter().map(shipment_insert).collect();
            store::replace_shipments(&conn, message_id, &inserts).map_err(AppError::from)?;

            store::list_attachments(&conn, message_id)
                .map_err(AppError::from)?
                .into_iter()
                .map(AttachmentInfo::from)
                .collect()
        };

        Ok(MessageBody {
            id: message_id,
            html: body.html,
            text: body.text,
            to_addrs: body.to_addrs,
            cc_addrs: body.cc_addrs,
            reply_to_addrs: body.reply_to_addrs,
            attachments,
        })
    }

    /// List shipments detected in a message's cached body (empty until the body
    /// has been fetched, or if none were detected).
    pub fn list_shipments_for_message(&self, message_id: i64) -> AppResult<Vec<Shipment>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| AppError::msg("db lock poisoned"))?;
        let rows = store::list_shipments(&conn, message_id).map_err(AppError::from)?;
        Ok(rows.into_iter().map(Shipment::from).collect())
    }

    /// Save an attachment to the user's downloads directory, returning its path.
    ///
    /// Raw RFC822 is not cached, so this refetches the message (`BODY.PEEK[]`,
    /// non-marking), re-parses, extracts the part by its stable index, decodes it,
    /// and writes it under a sanitized, collision-suffixed filename.
    pub async fn save_attachment(&self, attachment_id: i64) -> AppResult<String> {
        let location = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::get_attachment(&conn, attachment_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("attachment not found"))?
        };

        let account = load_account(&location.account_id)?;

        let mut session = sync_imap::connect(&account).await.map_err(AppError::from)?;
        sync_imap::select(&mut session, &location.folder_name)
            .await
            .map_err(AppError::from)?;
        let bytes =
            sync_imap::fetch_attachment_bytes(&mut session, location.uid, location.part_index)
                .await
                .map_err(AppError::from)?;
        let _ = session.logout().await;

        let dir = crate::attachments::downloads_dir().map_err(AppError::from)?;
        let name = crate::attachments::safe_filename(
            &location.filename,
            &location.mime_type,
            attachment_id,
        );
        let path = crate::attachments::unique_path(&dir, &name);
        std::fs::write(&path, &bytes)
            .map_err(|e| AppError::msg(format!("Could not save attachment: {e}")))?;

        Ok(path.to_string_lossy().into_owned())
    }

    /// Set/clear the seen flag on the server and in the local cache.
    ///
    /// On a Gmail account, the same physical message is exposed under multiple
    /// folders (labels). After the primary update, this also updates the seen
    /// state of any other cached copies sharing the same RFC 5322 Message-ID
    /// within the account, so the unread count and paperclip-adjacent state
    /// don't go stale in other folders until they're next synced (Gmail
    /// propagates `\Seen` across labels server-side; the next sync of those
    /// folders reconciles regardless).
    pub async fn mark_read(&self, message_id: i64, seen: bool) -> AppResult<()> {
        let (folder_id, uid, account_id, folder_name) = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::locate_message(&conn, message_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("message not found"))?
        };

        let account = load_account(&account_id)?;

        let mut session = sync_imap::connect(&account).await.map_err(AppError::from)?;
        sync_imap::select(&mut session, &folder_name)
            .await
            .map_err(AppError::from)?;
        sync_imap::set_seen_flag(&mut session, uid, seen)
            .await
            .map_err(AppError::from)?;

        // Update SQLite as soon as the server accepts the flag (before the
        // extra logout RTT) so any concurrent IDLE STATUS wakeup or UI refetch
        // sees the local row already in sync with the server.
        let mut sibling_folders = Vec::new();
        {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            let changed = store::mark_seen(&conn, message_id, seen).map_err(AppError::from)?;
            if changed {
                let delta = if seen { -1 } else { 1 };
                store::adjust_folder_unread_count(&conn, folder_id, delta)
                    .map_err(AppError::from)?;
            }
            if account.kind == AccountKind::Gmail {
                let header = store::message_id_header(&conn, message_id).map_err(AppError::from)?;
                if let Some(header) = header.filter(|h| !h.is_empty()) {
                    sibling_folders = store::mark_seen_for_message_id_siblings(
                        &conn,
                        &account_id,
                        &header,
                        message_id,
                        seen,
                    )
                    .map_err(AppError::from)?;
                }
            }
        }
        let _ = session.logout().await;

        self.emit_messages_updated(folder_id);
        for sibling_folder_id in sibling_folders {
            self.emit_messages_updated(sibling_folder_id);
        }
        Ok(())
    }

    /// Set/clear the `\Flagged` flag on the server and in the local cache.
    pub async fn mark_flagged(&self, message_id: i64, flagged: bool) -> AppResult<()> {
        let (folder_id, uid, account_id, folder_name) = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::locate_message(&conn, message_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("message not found"))?
        };

        let account = load_account(&account_id)?;

        let mut session = sync_imap::connect(&account).await.map_err(AppError::from)?;
        sync_imap::select(&mut session, &folder_name)
            .await
            .map_err(AppError::from)?;
        sync_imap::set_flagged_flag(&mut session, uid, flagged)
            .await
            .map_err(AppError::from)?;

        {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::set_flagged(&conn, message_id, flagged).map_err(AppError::from)?;
        }
        let _ = session.logout().await;

        self.emit_messages_updated(folder_id);
        Ok(())
    }

    /// Move a message to another folder of the same account.
    ///
    /// Validates the target exists, belongs to the same account, and differs from
    /// the source, then performs the server move and removes the local row (the
    /// message reappears in the target on its next sync — no fabricated local row).
    pub async fn move_message(&self, message_id: i64, target_folder_id: i64) -> AppResult<()> {
        self.perform_move(message_id, target_folder_id).await
    }

    /// Move a message to the account's archive-role folder.
    pub async fn archive_message(&self, message_id: i64) -> AppResult<()> {
        let target_folder_id = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            let ctx = store::message_action_context(&conn, message_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("message not found"))?;
            store::find_folder_by_role(&conn, &ctx.account_id, store::FolderRole::Archive)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("This account has no archive folder"))?
                .id
        };
        self.perform_move(message_id, target_folder_id).await
    }

    /// Delete a message: permanent when already in trash, otherwise move to trash.
    pub async fn delete_message(&self, message_id: i64) -> AppResult<()> {
        let ctx = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::message_action_context(&conn, message_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("message not found"))?
        };

        // Already in trash: permanently delete on the server, then locally.
        if ctx.folder_role == store::FolderRole::Trash.as_str() {
            let account = load_account(&ctx.account_id)?;
            let mut session = sync_imap::connect(&account).await.map_err(AppError::from)?;
            sync_imap::select(&mut session, &ctx.folder_name)
                .await
                .map_err(AppError::from)?;
            sync_imap::delete_permanently(&mut session, ctx.uid)
                .await
                .map_err(AppError::from)?;
            let _ = session.logout().await;

            {
                let conn = self
                    .db
                    .lock()
                    .map_err(|_| AppError::msg("db lock poisoned"))?;
                store::remove_message(&conn, message_id).map_err(AppError::from)?;
            }
            self.emit_messages_updated(ctx.folder_id);
            return Ok(());
        }

        // Otherwise move to the account's trash folder.
        let target_folder_id = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::find_folder_by_role(&conn, &ctx.account_id, store::FolderRole::Trash)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("This account has no trash folder"))?
                .id
        };
        self.perform_move(message_id, target_folder_id).await
    }

    /// Submit a plain-text message through the selected account's SMTP server.
    ///
    /// For generic IMAP accounts, best-effort `APPEND`s the sent copy (with
    /// `\Seen`, `Bcc` already stripped) to the account's `Sent` folder and
    /// refreshes its tail. Gmail is skipped because its SMTP auto-saves to
    /// `[Gmail]/Sent Mail`.
    pub async fn send_message(&self, input: SendMessageInput) -> AppResult<()> {
        let account = load_account(&input.account_id)?;
        let reply_headers = if let Some(local_message_id) = input.reply_to_message_id {
            let metadata = {
                let conn = self
                    .db
                    .lock()
                    .map_err(|_| AppError::msg("db lock poisoned"))?;
                store::get_reply_metadata(&conn, local_message_id)
                    .map_err(AppError::from)?
                    .ok_or_else(|| AppError::msg("reply message not found"))?
            };
            if metadata.account_id != account.id {
                return Err(AppError::msg("reply message belongs to another account"));
            }
            crate::send::ReplyHeaders {
                in_reply_to: metadata.message_id,
                references: metadata.references,
            }
        } else {
            crate::send::ReplyHeaders::default()
        };

        let raw = crate::send::send(&account, &input, &reply_headers)
            .await
            .map_err(AppError::from)?;

        if account.kind != AccountKind::Gmail {
            let sent_folder = {
                let conn = self
                    .db
                    .lock()
                    .map_err(|_| AppError::msg("db lock poisoned"))?;
                store::find_folder_by_role(&conn, &account.id, store::FolderRole::Sent)
                    .map_err(AppError::from)?
            };
            if let Some(folder) = sent_folder {
                if let Err(err) = self
                    .append_and_refresh_sent(&account, &folder.name, &raw)
                    .await
                {
                    tracing::warn!(
                        account_id = %account.id,
                        folder = %folder.name,
                        error = %err,
                        "message sent via SMTP, but failed to append copy to Sent folder"
                    );
                }
            }
        }

        if let Some(draft_id) = input.draft_id {
            if let Err(err) = self.delete_draft(draft_id).await {
                tracing::warn!(
                    draft_id,
                    error = %err,
                    "message sent via SMTP, but failed to clean up saved draft"
                );
            }
        }
        Ok(())
    }

    /// List all local compose drafts for an account, newest updated first.
    pub fn list_drafts(&self, account_id: &str) -> AppResult<Vec<Draft>> {
        let conn = self
            .db
            .lock()
            .map_err(|_| AppError::msg("db lock poisoned"))?;
        let rows = store::list_drafts(&conn, account_id).map_err(AppError::from)?;
        Ok(rows.into_iter().map(Draft::from).collect())
    }

    /// Create or update a local compose draft synchronously in SQLite.
    pub fn save_draft(&self, input: SaveDraftInput) -> AppResult<Draft> {
        let account = load_account(&input.account_id)?;
        let message_id = crate::send::generate_message_id(&account.email);
        let updated_at = chrono::Utc::now().to_rfc3339();
        let conn = self
            .db
            .lock()
            .map_err(|_| AppError::msg("db lock poisoned"))?;
        let row = store::upsert_draft(
            &conn,
            &store::DraftUpsert {
                id: input.id,
                account_id: &input.account_id,
                to_addrs: &input.to_addrs,
                cc_addrs: &input.cc_addrs,
                bcc_addrs: &input.bcc_addrs,
                subject: &input.subject,
                body_text: &input.body_text,
                reply_to_message_id: input.reply_to_message_id,
                attachments: &input.attachments,
                message_id: &message_id,
                remote_folder_id: input.remote_folder_id,
                remote_uid: input.remote_uid,
                updated_at: &updated_at,
            },
        )
        .map_err(AppError::from)?;
        Ok(Draft::from(row))
    }

    /// Best-effort sync of a local draft to the account's IMAP `\Drafts` folder:
    /// `APPEND`s with `(\Draft \Seen)`, resolves the new UID via `Message-ID`,
    /// expunges any previous `remote_uid`, and persists the updated remote location.
    pub async fn sync_draft(&self, draft_id: i64) -> AppResult<Draft> {
        let (draft, drafts_folder, reply_headers) = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            let row = store::get_draft(&conn, draft_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("draft not found"))?;
            let drafts_folder =
                store::find_folder_by_role(&conn, &row.account_id, store::FolderRole::Drafts)
                    .map_err(AppError::from)?;
            let reply_headers = if let Some(parent_id) = row.reply_to_message_id {
                store::get_reply_metadata(&conn, parent_id)
                    .map_err(AppError::from)?
                    .filter(|m| m.account_id == row.account_id)
                    .map(|m| crate::send::ReplyHeaders {
                        in_reply_to: m.message_id,
                        references: m.references,
                    })
                    .unwrap_or_default()
            } else {
                crate::send::ReplyHeaders::default()
            };
            (Draft::from(row), drafts_folder, reply_headers)
        };

        let Some(folder) = drafts_folder else {
            // No server-side Drafts folder: keep the local draft as-is.
            return Ok(draft);
        };

        let account = load_account(&draft.account_id)?;
        let raw = crate::send::build_draft_rfc822(&account, &draft, &reply_headers)
            .map_err(AppError::from)?;

        let mut session = sync_imap::connect(&account).await.map_err(AppError::from)?;
        sync_imap::append_message(&mut session, &folder.name, Some("(\\Draft \\Seen)"), &raw)
            .await
            .map_err(AppError::from)?;

        let new_uid = match sync_imap::select(&mut session, &folder.name).await {
            Ok(()) => {
                let found = sync_imap::find_uid_by_message_id(&mut session, &draft.message_id)
                    .await
                    .unwrap_or(None);
                // Replace the previous remote copy so re-saves don't accumulate copies.
                if let Some(old_uid) = draft.remote_uid {
                    if draft.remote_folder_id == Some(folder.id) && Some(old_uid) != found {
                        if let Err(err) = sync_imap::delete_permanently(&mut session, old_uid).await
                        {
                            tracing::debug!(
                                draft_id,
                                old_uid,
                                error = %err,
                                "could not delete superseded remote draft copy"
                            );
                        } else if let Ok(conn) = self.db.lock() {
                            let _ = store::remove_message_by_uid(&conn, folder.id, old_uid);
                        }
                    }
                }
                found
            }
            Err(err) => {
                tracing::debug!(
                    draft_id,
                    folder = %folder.name,
                    error = %err,
                    "draft appended, but could not select Drafts to locate new UID"
                );
                None
            }
        };
        let _ = session.logout().await;

        let updated = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            let _ = store::set_draft_remote(&conn, draft.id, folder.id, new_uid);
            store::get_draft(&conn, draft.id)
                .map_err(AppError::from)?
                .map(Draft::from)
        };
        self.emit_messages_updated(folder.id);
        Ok(updated.unwrap_or(draft))
    }

    /// Delete a local draft immediately and best-effort expunge its remote copy
    /// from IMAP `\Drafts` when present.
    pub async fn delete_draft(&self, draft_id: i64) -> AppResult<()> {
        let deleted = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::delete_draft(&conn, draft_id).map_err(AppError::from)?
        };
        let Some(row) = deleted else {
            return Ok(());
        };

        if let (Some(folder_id), Some(uid)) = (row.remote_folder_id, row.remote_uid) {
            let folder_name = {
                let conn = self
                    .db
                    .lock()
                    .map_err(|_| AppError::msg("db lock poisoned"))?;
                store::get_folder(&conn, folder_id)
                    .map_err(AppError::from)?
                    .map(|f| f.name)
            };
            if let (Some(folder_name), Ok(account)) = (folder_name, load_account(&row.account_id)) {
                let cleanup: anyhow::Result<()> = async {
                    let mut session = sync_imap::connect(&account).await?;
                    sync_imap::select(&mut session, &folder_name).await?;
                    sync_imap::delete_permanently(&mut session, uid).await?;
                    let _ = session.logout().await;
                    Ok(())
                }
                .await;
                if let Err(err) = cleanup {
                    tracing::warn!(
                        draft_id,
                        folder = %folder_name,
                        uid,
                        error = %err,
                        "deleted local draft, but failed to remove remote copy from IMAP Drafts"
                    );
                } else {
                    if let Ok(conn) = self.db.lock() {
                        let _ = store::remove_message_by_uid(&conn, folder_id, uid);
                    }
                    self.emit_messages_updated(folder_id);
                }
            }
        }
        Ok(())
    }

    /// Best-effort IMAP `APPEND` of a sent message to `sent_folder_name` with
    /// `\Seen`, followed by a lightweight tail refresh on the same session so
    /// the real server-assigned UID appears in `Sent` immediately.
    async fn append_and_refresh_sent(
        &self,
        account: &Account,
        sent_folder_name: &str,
        raw: &[u8],
    ) -> anyhow::Result<()> {
        let mut session = sync_imap::connect(account).await?;
        sync_imap::append_message(&mut session, sent_folder_name, Some("(\\Seen)"), raw).await?;

        // Best-effort refresh of newly appended envelope(s) on the same session.
        let refresh: anyhow::Result<Option<i64>> = async {
            let status = sync_imap::status(&mut session, sent_folder_name).await?;
            let (folder_id, last_uid) = {
                let conn = self
                    .db
                    .lock()
                    .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
                let (folder_id, _) = store::upsert_folder(
                    &conn,
                    &account.id,
                    sent_folder_name,
                    store::FolderRole::Sent,
                    status.uidvalidity,
                )?;
                store::set_folder_counts(&conn, folder_id, status.exists, status.unseen)?;
                let cached_max = store::max_uid(&conn, folder_id)?;
                (folder_id, cached_max)
            };
            sync_imap::select(&mut session, sent_folder_name).await?;
            let mut envelopes = if last_uid == 0 {
                sync_imap::fetch_recent_envelopes(
                    &mut session,
                    status.exists,
                    crate::sync::BACKFILL_BATCH_LIMIT,
                )
                .await?
            } else {
                let uid_set = format!("{}:*", last_uid + 1);
                sync_imap::fetch_envelopes(&mut session, &uid_set).await?
            };
            envelopes.retain(|e| e.uid > last_uid);
            if !envelopes.is_empty() {
                let conn = self
                    .db
                    .lock()
                    .map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
                for env in &envelopes {
                    crate::sync::upsert_envelope(&conn, folder_id, env)?;
                }
            }
            Ok(Some(folder_id))
        }
        .await;

        let _ = session.logout().await;

        match refresh {
            Ok(Some(folder_id)) => self.emit_messages_updated(folder_id),
            Ok(None) => {}
            Err(err) => {
                tracing::debug!(
                    account_id = %account.id,
                    folder = %sent_folder_name,
                    error = %err,
                    "Sent folder append succeeded, but tail refresh failed"
                );
            }
        }
        Ok(())
    }

    /// Trigger a background re-sync for the account that owns a folder.
    pub fn sync_folder(&self, folder_id: i64) -> AppResult<()> {
        let account_id = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::get_folder(&conn, folder_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("folder not found"))?
                .account_id
        };
        self.restart_sync(&account_id)
    }

    /// Trigger a background re-sync for an account.
    pub fn sync_account(&self, account_id: String) -> AppResult<()> {
        self.restart_sync(&account_id)
    }

    /// Restart every configured account's background sync task (tray "Sync now").
    pub fn sync_all_accounts(&self) -> AppResult<usize> {
        let accounts = accounts::load_accounts().map_err(AppError::from)?;
        let count = accounts.len();
        for account in accounts {
            self.start_sync(account);
        }
        Ok(count)
    }

    /// Send a sample notification.
    pub fn test_notification(&self) -> AppResult<()> {
        let sound = crate::settings::load_settings().notification_sound;
        crate::notifications::test(&self.events, sound);
        Ok(())
    }

    /// Discover IMAP/SMTP settings for an email address (Thunderbird-style).
    ///
    /// Errors only on an invalid address; a "not found" result falls through to a
    /// heuristic guess with `confident: false`.
    pub async fn discover_account_config(
        &self,
        email: String,
    ) -> AppResult<crate::autoconfig::DiscoveredConfig> {
        crate::autoconfig::discover(&email)
            .await
            .map_err(|_| AppError::msg("Please enter a valid email address"))
    }

    /// Read global application settings.
    ///
    /// Never errors: a missing or malformed settings file yields defaults so the
    /// UI always has a value to render.
    pub fn get_settings(&self) -> Settings {
        settings::load_settings()
    }

    /// Persist global application settings and return the stored value.
    pub fn update_settings(&self, settings: Settings) -> AppResult<Settings> {
        settings::save_settings(&settings).map_err(AppError::from)?;
        Ok(settings)
    }

    // --- updates -----------------------------------------------------------------

    fn update_state(&self) -> std::sync::MutexGuard<'_, UpdateState> {
        self.updates.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ask GitHub for a newer version now (whatever `Settings.updates` says). `None` when
    /// this build is the newest.
    pub async fn check_for_update(&self) -> AppResult<Option<UpdateInfo>> {
        let current = update::current_version()
            .ok_or_else(|| AppError::msg("Development builds don't check for updates"))?;
        let method = update::detect_method();
        let found = update::check(current, method)
            .await
            .map_err(|e| AppError::msg(format!("Could not check for updates: {e:#}")))?;
        let mut state = self.update_state();
        state.found = found.clone();
        Ok(found.map(|f| {
            let ready = state
                .prepared
                .as_ref()
                .is_some_and(|(v, _)| *v == f.version);
            f.info(ready)
        }))
    }

    /// Download, verify and prepare the update the last check found; it installs when the
    /// process exits.
    pub async fn install_update(&self) -> AppResult<UpdateInfo> {
        let _one_at_a_time = self.installing.lock().await;
        let found = self
            .update_state()
            .found
            .clone()
            .ok_or_else(|| AppError::msg("There is no update to install"))?;
        if !found.method.installs() {
            return Err(AppError::msg(
                "This copy of Cosmic Mail can't install updates itself",
            ));
        }
        let already = self
            .update_state()
            .prepared
            .as_ref()
            .is_some_and(|(v, _)| *v == found.version);
        if already {
            return Ok(found.info(true));
        }
        let asset = found
            .asset
            .clone()
            .ok_or_else(|| AppError::msg("The release has no file for this computer"))?;
        let failed = |e: anyhow::Error| AppError::msg(format!("Could not update: {e:#}"));
        let dir = update::updates_dir().map_err(failed)?;
        let file = update::download(&asset, &dir).await.map_err(failed)?;
        let (method, version) = (found.method, found.version);
        let prepared = tokio::task::spawn_blocking(move || update::prepare(method, &file, version))
            .await
            .map_err(|e| AppError::msg(format!("Could not update: {e}")))?
            .map_err(failed)?;
        tracing::info!(%version, "update downloaded and prepared; it installs at exit");
        self.update_state().prepared = Some((version, prepared));
        Ok(found.info(true))
    }

    /// Start the new version after a prepared update installs (`background`: without its
    /// window). The UI quits the app next.
    pub fn restart_to_update(&self, background: bool) -> AppResult<()> {
        let mut state = self.update_state();
        if state.prepared.is_none() {
            return Err(AppError::msg("No update is ready to install"));
        }
        state.relaunch = Some(if background {
            Relaunch::Background
        } else {
            Relaunch::Foreground
        });
        Ok(())
    }

    /// The prepared update and whether to relaunch after it (the shell, at exit).
    pub fn take_prepared_update(&self) -> Option<(Prepared, Option<Relaunch>)> {
        let mut state = self.update_state();
        let (_, prepared) = state.prepared.take()?;
        Some((prepared, state.relaunch.take()))
    }

    /// Background update checks (the shell, at startup): a minute in, then every six
    /// hours, following `Settings.updates` each time. Release builds only.
    pub fn start_update_checks(self: &Arc<Self>) {
        if update::current_version().is_none() {
            return;
        }
        let backend = Arc::clone(self);
        self.runtime.spawn(async move {
            tokio::time::sleep(FIRST_UPDATE_CHECK).await;
            loop {
                backend.background_update_check().await;
                tokio::time::sleep(UPDATE_CHECK_EVERY).await;
            }
        });
    }

    async fn background_update_check(&self) {
        let mode = settings::load_settings().updates;
        if mode == UpdateMode::Off {
            tracing::debug!("update checks are off");
            return;
        }
        let mut info = match self.check_for_update().await {
            Ok(Some(info)) => {
                tracing::info!(version = %info.version, method = ?info.method, "an update is available");
                info
            }
            Ok(None) => {
                tracing::debug!("no newer version");
                return;
            }
            Err(err) => {
                tracing::info!(error = %err, "background update check failed");
                return;
            }
        };
        if mode == UpdateMode::Auto && info.method.installs() && !info.ready {
            match self.install_update().await {
                Ok(ready) => info = ready,
                Err(err) => tracing::warn!(error = %err, "could not prepare the update"),
            }
        }
        let Some(version) = Version::parse(&info.version) else {
            return;
        };
        let key = (version, info.ready);
        let new = {
            let mut state = self.update_state();
            let new = state.announced != Some(key);
            state.announced = Some(key);
            new
        };
        if new {
            self.events.emit(AppEvent::UpdateAvailable(info));
        }
    }

    // --- helpers -----------------------------------------------------------------

    /// Emit `mail:messages-updated { folderId }` (flags/deletions ⇒ refetch).
    fn emit_messages_updated(&self, folder_id: i64) {
        self.events.emit(AppEvent::MessagesUpdated { folder_id });
    }

    /// Move a message to `target_folder_id`, shared by move/archive/delete-to-trash.
    ///
    /// Validates the target (exists, same account, not the source folder) before any
    /// network work, performs the server move, removes the local row, bumps the
    /// target folder's counts, and emits `mail:messages-updated` for both folders.
    async fn perform_move(&self, message_id: i64, target_folder_id: i64) -> AppResult<()> {
        let (ctx, target_name) = {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            let ctx = store::message_action_context(&conn, message_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("message not found"))?;
            let target = store::get_folder(&conn, target_folder_id)
                .map_err(AppError::from)?
                .ok_or_else(|| AppError::msg("Target folder not found"))?;
            if target.account_id != ctx.account_id {
                return Err(AppError::msg(
                    "Moving messages between accounts is not supported",
                ));
            }
            if target.id == ctx.folder_id {
                return Err(AppError::msg("The message is already in that folder"));
            }
            (ctx, target.name)
        };

        let account = load_account(&ctx.account_id)?;

        let mut session = sync_imap::connect(&account).await.map_err(AppError::from)?;
        sync_imap::select(&mut session, &ctx.folder_name)
            .await
            .map_err(AppError::from)?;
        sync_imap::move_message(&mut session, ctx.uid, &target_name)
            .await
            .map_err(AppError::from)?;
        let _ = session.logout().await;

        {
            let conn = self
                .db
                .lock()
                .map_err(|_| AppError::msg("db lock poisoned"))?;
            store::remove_message(&conn, message_id).map_err(AppError::from)?;
            store::increment_folder_counts(&conn, target_folder_id, !ctx.seen)
                .map_err(AppError::from)?;
        }

        self.emit_messages_updated(ctx.folder_id);
        self.emit_messages_updated(target_folder_id);
        Ok(())
    }

    fn restart_sync(&self, account_id: &str) -> AppResult<()> {
        let account = load_account(account_id)?;
        self.start_sync(account);
        Ok(())
    }
}

/// Map a heuristic-detected shipment to its stored form (carrier reduced to
/// its stable DB code). Shared with the background prefetch hook in `sync::mod`.
pub(crate) fn shipment_insert(s: shipments::ExtractedShipment) -> store::ShipmentInsert {
    store::ShipmentInsert {
        carrier: s.carrier.as_str().to_string(),
        tracking_number: s.tracking_number,
        tracking_url: s.tracking_url,
        order_id: s.order_id,
    }
}

fn load_account(account_id: &str) -> AppResult<Account> {
    accounts::load_accounts()
        .map_err(AppError::from)?
        .into_iter()
        .find(|a| a.id == account_id)
        .ok_or_else(|| AppError::msg("account not found"))
}
