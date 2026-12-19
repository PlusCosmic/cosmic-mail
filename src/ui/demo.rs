//! A built-in demo mailbox for headless renders and UI tests.
//!
//! `--snap out.png [--scene NAME]` renders these states without a backend, a
//! profile or the network. Nothing here is reachable from a normal launch.

use crate::accounts::{AccountKind, AccountPublic, ImapTls};
use crate::settings::AccountMarker;
use crate::sync::SyncState;
use crate::wire::{AttachmentInfo, Draft, Folder, MessageBody, MessageSummary, Shipment};

use super::compose::ComposeSeed;
use super::theme::Appearance;
use super::{html, AddAccountForm, ColorScheme, ComposeForm, Inbox, Modal, SettingsState, Ui};

/// A named demo state: a change to [`state`].
pub type Scene = (&'static str, fn(&mut Ui));

/// Named states for `--scene`.
pub const SCENES: &[Scene] = &[
    ("default", |_| {}),
    ("welcome", welcome),
    ("folder", folder_view),
    ("backfill", backfill_view),
    ("unread", |s| s.filter = super::Filter::Unread),
    ("search", search),
    ("compose", compose),
    ("compose-attachments", compose_attachments),
    ("compose-draft", compose_draft),
    ("drafts", drafts_folder),
    ("reply", reply),
    ("palette", palette),
    ("move", move_picker),
    ("add-account", add_account),
    ("add-account-starttls", add_account_starttls),
    ("add-account-gmail", add_account_gmail),
    ("settings", settings),
    ("settings-update", settings_update),
    ("settings-rename", settings_rename),
    ("marker-label", |s| three_accounts(s, AccountMarker::Label)),
    ("marker-left-line", |s| {
        three_accounts(s, AccountMarker::LeftLine)
    }),
    ("marker-left-inset", |s| {
        three_accounts(s, AccountMarker::LeftInset)
    }),
    ("marker-right-line", |s| {
        three_accounts(s, AccountMarker::RightLine)
    }),
    ("marker-right-inset", |s| {
        three_accounts(s, AccountMarker::RightInset)
    }),
    ("toasts", toasts),
    ("light", |s| s.appearance = Appearance::Light),
    ("oxblood", |s| s.scheme = ColorScheme::Oxblood),
    ("ink", |s| s.scheme = ColorScheme::Ink),
    ("walnut", |s| s.scheme = ColorScheme::Walnut),
    ("graphite", |s| s.scheme = ColorScheme::Graphite),
    ("graphite-light", |s| {
        s.scheme = ColorScheme::Graphite;
        s.appearance = Appearance::Light;
    }),
];

fn account(id: &str, email: &str, name: &str, kind: AccountKind) -> AccountPublic {
    AccountPublic {
        id: id.into(),
        email: email.into(),
        display_name: name.into(),
        kind,
    }
}

fn folder(id: i64, account: &str, name: &str, role: &str, unread: i64, total: i64) -> Folder {
    Folder {
        id,
        account_id: account.into(),
        name: name.into(),
        role: role.into(),
        unread_count: unread,
        total_count: total,
        cached_count: total,
        history_complete: true,
    }
}

/// Dates relative to now, so list rows read naturally.
fn ago(minutes: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339()
}

#[allow(clippy::too_many_arguments)]
fn message(
    id: i64,
    account: &str,
    folder_id: i64,
    from: (&str, &str),
    subject: &str,
    snippet: &str,
    minutes: i64,
    seen: bool,
    flagged: bool,
) -> MessageSummary {
    MessageSummary {
        id,
        account_id: account.into(),
        folder_id,
        uid: id as u32,
        subject: subject.into(),
        from_name: from.0.into(),
        from_addr: from.1.into(),
        date: ago(minutes),
        snippet: snippet.into(),
        seen,
        flagged,
        has_attachments: false,
    }
}

/// A table-layout order mail, the shape most transactional mail takes: a hidden
/// preheader, a coloured bar, a step tracker, a button, item rows and a footer.
const DEMO_HTML: &str = r#"<!doctype html>
<html><head><style>
.pre{display:none}
body{margin:0;font-family:Helvetica,Arial,sans-serif;color:#1d2321}
.bar td{background:#1f3a2e;color:#e6efe9;font-weight:700;font-size:14px;padding:10px 12px}
.dot{width:14px;height:14px;border-radius:7px;background:#2f8f5b}
.dot.todo{background:#dde3df}
.btn{display:inline-block;background:#2f8f5b;color:#ffffff;border-radius:18px;padding:8px 18px;text-decoration:none;font-size:14px}
.muted{color:#5f6b66;font-size:13px}
.foot{background:#f1f4f2;color:#5f6b66;font-size:12px;padding:16px}
</style></head>
<body>
<div class="pre">Your order #114-5521 has shipped</div>
<table width="100%" cellpadding="0" cellspacing="0"><tr><td align="center">
<table width="560" cellpadding="0" cellspacing="0">
  <tr class="bar"><td align="center">Your orders</td><td align="center">Your account</td><td align="center">Help</td></tr>
  <tr><td colspan="3" style="padding:18px 16px 6px;font-size:18px;font-weight:700" align="center">Your order has shipped!</td></tr>
  <tr><td colspan="3" style="padding:8px 16px">
    <table width="100%"><tr>
      <td align="center"><div class="dot"></div><div class="muted">Ordered</div></td>
      <td align="center"><div class="dot"></div><div style="font-size:13px;font-weight:700">Shipped</div></td>
      <td align="center"><div class="dot todo"></div><div class="muted">Out for delivery</div></td>
      <td align="center"><div class="dot todo"></div><div class="muted">Delivered</div></td>
    </tr></table>
  </td></tr>
  <tr><td colspan="3" style="padding:12px 16px">
    <p style="margin:0 0 4px">Hi Harry,</p>
    <p style="margin:0 0 12px">Order <b>#114-5521</b> is on its way and should arrive <b>Thursday, before 7pm</b>.</p>
    <a class="btn" href="https://www.ups.com/track?tracknum=1Z999AA10123456784">Track parcel</a>
  </td></tr>
  <tr><td colspan="3" style="padding:8px 16px">
    <table width="100%" style="border-top:1px solid #dde3df">
      <tr><td style="padding:10px 0">Mechanical keyboard (tactile)<div class="muted">Qty 1</div></td>
          <td align="right">&pound;89<sup style="font-size:10px">00</sup></td></tr>
      <tr><td style="padding:10px 0">Spare keycaps<div class="muted">Qty 2</div></td>
          <td align="right">&pound;24<sup style="font-size:10px">50</sup></td></tr>
      <tr><td style="padding:10px 0;border-top:1px solid #dde3df"><b>Total</b></td>
          <td align="right" style="border-top:1px solid #dde3df"><b>&pound;113.50</b></td></tr>
    </table>
  </td></tr>
  <tr><td colspan="3" class="foot">Thanks for shopping with us. Questions?
    <a href="https://partsshop.example/help" style="color:#2f8f5b">Contact the Parts Shop team</a>.</td></tr>
</table>
</td></tr></table>
</body></html>
"#;

/// The demo mailbox: two accounts, a unified inbox, one open message.
pub fn state() -> Ui {
    let mut s = Ui::new(None, Inbox::default());
    // Fixed, so renders don't depend on the machine's light or dark setting.
    s.appearance = Appearance::Dark;
    s.loading_accounts = false;
    s.accounts = vec![
        account("a1", "harry@pluscosmic.dev", "Harry", AccountKind::Imap),
        account(
            "a2",
            "harry.leach@gmail.com",
            "Harry (Gmail)",
            AccountKind::Gmail,
        ),
    ];
    s.folders.insert(
        "a1".into(),
        vec![
            folder(1, "a1", "INBOX", "inbox", 3, 42),
            folder(2, "a1", "Sent", "sent", 0, 120),
            folder(3, "a1", "Drafts", "drafts", 0, 2),
            folder(4, "a1", "Archive", "archive", 0, 812),
            folder(5, "a1", "Trash", "trash", 0, 9),
            folder(6, "a1", "Receipts", "", 1, 33),
        ],
    );
    s.folders.insert(
        "a2".into(),
        vec![
            folder(11, "a2", "INBOX", "inbox", 2, 1204),
            folder(12, "a2", "[Gmail]/Sent Mail", "sent", 0, 340),
            folder(13, "a2", "[Gmail]/All Mail", "archive", 0, 5022),
            folder(14, "a2", "[Gmail]/Spam", "spam", 0, 17),
            folder(15, "a2", "[Gmail]/Trash", "trash", 0, 4),
        ],
    );
    s.sync_states.insert("a1".into(), SyncState::Idle);
    s.sync_states.insert("a2".into(), SyncState::Syncing);
    s.messages = vec![
        message(
            101,
            "a1",
            1,
            ("The Parts Shop", "orders@partsshop.example"),
            "Your order has shipped",
            "Your order #114-5521 has shipped and is on its way. Track the parcel…",
            4,
            false,
            false,
        ),
        message(
            102,
            "a2",
            11,
            ("Mira Okafor", "mira@studio.example"),
            "Re: Thursday's review",
            "Sounds good — I moved the review to 3pm so we can include the new mocks.",
            38,
            false,
            true,
        ),
        message(
            103,
            "a1",
            1,
            ("GitHub", "noreply@github.com"),
            "[cosmic-mail] Rune port is ready for review",
            "A new pull request was opened: port the frontend to Rune.",
            95,
            false,
            false,
        ),
        message(
            104,
            "a2",
            11,
            ("Jonas Weber", "jonas@weber.example"),
            "Photos from the trip",
            "Finally sorted through them, here's the shared album link.",
            60 * 5,
            true,
            false,
        ),
        message(
            105,
            "a1",
            1,
            ("Hetzner Online", "billing@hetzner.example"),
            "Invoice 2026-1102",
            "Your invoice for November is available in the console.",
            60 * 26,
            true,
            false,
        ),
        message(
            106,
            "a2",
            11,
            ("Ana Lima", "ana@lima.example"),
            "Lunch next week?",
            "I'm around Tuesday or Wednesday if either works for you.",
            60 * 50,
            true,
            true,
        ),
        message(
            107,
            "a1",
            1,
            ("omarchy", "news@omarchy.example"),
            "Release notes: themes and state dir",
            "Themes now live under ~/.local/state/omarchy/current.",
            60 * 24 * 9,
            true,
            false,
        ),
        message(
            108,
            "a2",
            11,
            ("Calendar", "calendar-notification@google.example"),
            "Updated invitation: Planning",
            "This event has been updated. Thursday 10:00 – 11:00.",
            60 * 24 * 40,
            true,
            false,
        ),
    ];
    s.offset = 0;
    s.has_more = true;
    s.selected_message = Some(101);
    let body = MessageBody {
        id: 101,
        html: Some(DEMO_HTML.into()),
        text: Some("Your order has shipped.".into()),
        to_addrs: vec!["harry@pluscosmic.dev".into()],
        cc_addrs: Vec::new(),
        reply_to_addrs: Vec::new(),
        attachments: vec![AttachmentInfo {
            id: 1,
            filename: "invoice-114-5521.pdf".into(),
            mime_type: "application/pdf".into(),
            size_bytes: 48_213,
            is_inline: false,
        }],
    };
    s.body_lines = body.html.as_deref().map(html::render).unwrap_or_default();
    s.body = Some(body);
    s.reset_mail_layout();
    s.shipments = vec![Shipment {
        id: 1,
        carrier: "ups".into(),
        tracking_number: Some("1Z999AA10123456784".into()),
        tracking_url: Some("https://www.ups.com/track?tracknum=1Z999AA10123456784".into()),
        order_id: Some("114-5521".into()),
        detected_at: ago(4),
    }];
    s
}

fn welcome(s: &mut Ui) {
    s.accounts.clear();
    s.folders.clear();
    s.messages.clear();
    s.selected_message = None;
    s.body = None;
}

fn folder_view(s: &mut Ui) {
    s.unified = false;
    s.selected_account = Some("a1".into());
    s.selected_folder = Some(1);
    s.messages.retain(|m| m.account_id == "a1");
}

fn backfill_view(s: &mut Ui) {
    folder_view(s);
    s.has_more = false;
    if let Some(inbox) = s
        .folders
        .get_mut("a1")
        .and_then(|list| list.iter_mut().find(|f| f.id == 1))
    {
        inbox.total_count = 1_497;
        inbox.cached_count = 200;
        inbox.history_complete = false;
    }
}

fn search(s: &mut Ui) {
    s.search_active = true;
    s.search_query = "invoice".into();
    s.messages
        .retain(|m| m.subject.contains("Invoice") || m.snippet.contains("invoice"));
    s.has_more = false;
    s.selected_message = None;
    s.body = None;
}

fn compose(s: &mut Ui) {
    s.modal = Some(Modal::Compose(Box::new(ComposeForm::new(
        ComposeSeed::new_message("a1".into()),
    ))));
}

fn compose_attachments(s: &mut Ui) {
    let mut form = ComposeForm::new(ComposeSeed::new_message("a1".into()));
    form.to.replace_text("alex@example.com");
    form.to.focused = false;
    form.subject.replace_text("Q3 invoice & screenshot");
    form.body.replace_text(
        "Hi Alex,\n\nAttached the updated Q3 invoice PDF and the dashboard screenshot from this morning.\n\nLet me know if you need the raw CSV export as well and I'll send that over too.\n\nThanks,\nHarry",
    );
    form.body.focused = true;
    form.attachments = vec![
        super::ComposeAttachment {
            path: std::path::PathBuf::from("/tmp/invoice-114-5521.pdf"),
            name: "invoice-114-5521.pdf".into(),
            size_bytes: 48_213,
        },
        super::ComposeAttachment {
            path: std::path::PathBuf::from("/tmp/dashboard-screenshot.png"),
            name: "dashboard-screenshot.png".into(),
            size_bytes: 1_363_149,
        },
    ];
    s.modal = Some(Modal::Compose(Box::new(form)));
}

fn sample_draft() -> Draft {
    Draft {
        id: 1,
        account_id: "a1".into(),
        to_addrs: vec!["alex@example.com".into()],
        cc_addrs: Vec::new(),
        bcc_addrs: Vec::new(),
        subject: "Q3 invoice & screenshot".into(),
        body_text: "Hi Alex,\n\nAttached the updated Q3 invoice PDF and the dashboard screenshot from this morning.\n\nLet me know if you need the raw CSV export as well.".into(),
        reply_to_message_id: None,
        attachments: vec![
            "/tmp/invoice-114-5521.pdf".into(),
            "/tmp/dashboard-screenshot.png".into(),
        ],
        message_id: "<draft-1@pluscosmic.dev>".into(),
        remote_folder_id: Some(3),
        remote_uid: Some(50),
        updated_at: chrono::Utc::now().to_rfc3339(),
    }
}

fn compose_draft(s: &mut Ui) {
    let draft = sample_draft();
    let mut form = ComposeForm::from_draft(&draft);
    if let Some(a) = form.attachments.get_mut(0) {
        a.size_bytes = 48_213;
    }
    if let Some(a) = form.attachments.get_mut(1) {
        a.size_bytes = 1_363_149;
    }
    s.drafts.insert("a1".into(), vec![draft]);
    s.modal = Some(Modal::Compose(Box::new(form)));
}

fn drafts_folder(s: &mut Ui) {
    let draft = sample_draft();
    s.drafts.insert("a1".into(), vec![draft]);
    s.unified = false;
    s.has_more = false;
    s.selected_account = Some("a1".into());
    s.selected_folder = Some(3);
    s.selected_message = None;
    s.selected_draft = Some(1);
    s.body = None;
    s.messages = vec![MessageSummary {
        id: 501,
        account_id: "a1".into(),
        folder_id: 3,
        uid: 51,
        subject: "Re: Thursday's review".into(),
        from_name: "Harry".into(),
        from_addr: "harry@pluscosmic.dev".into(),
        date: (chrono::Utc::now() - chrono::Duration::hours(18)).to_rfc3339(),
        snippet: "Draft created on another device — select and press e to edit…".into(),
        seen: true,
        flagged: false,
        has_attachments: false,
    }];
}

fn reply(s: &mut Ui) {
    s.open_reply(false);
}

fn palette(s: &mut Ui) {
    s.open_palette();
}

fn move_picker(s: &mut Ui) {
    s.open_move_picker();
}

fn add_account(s: &mut Ui) {
    let mut form = AddAccountForm::new();
    form.email.replace_text("someone@fastmail.example");
    form.email.focused = false;
    form.email_was_focused = false;
    form.imap_host.replace_text("imap.fastmail.example");
    form.smtp_host.replace_text("smtp.fastmail.example");
    form.autofilled = Some(form.host_snapshot());
    form.discovered_for = Some("someone@fastmail.example".into());
    form.discovered = Some(crate::autoconfig::DiscoveredConfig {
        kind: crate::autoconfig::DiscoveredKind::Imap,
        imap_host: "imap.fastmail.example".into(),
        imap_port: 993,
        imap_tls: ImapTls::Implicit,
        smtp_host: "smtp.fastmail.example".into(),
        smtp_port: 587,
        username: String::new(),
        source: crate::autoconfig::DiscoverySource::Ispdb,
        confident: true,
    });
    s.modal = Some(Modal::AddAccount(Box::new(form)));
}

fn add_account_starttls(s: &mut Ui) {
    let mut form = AddAccountForm::new();
    form.email.replace_text("bob@example.org");
    form.email.focused = false;
    form.email_was_focused = false;
    form.imap_host.replace_text("imap.example.org");
    form.imap_port.replace_text("143");
    form.imap_tls = ImapTls::Starttls;
    form.smtp_host.replace_text("smtp.example.org");
    form.username.replace_text("bob@example.org");
    form.autofilled = Some(form.host_snapshot());
    form.discovered_for = Some("bob@example.org".into());
    form.discovered = Some(crate::autoconfig::DiscoveredConfig {
        kind: crate::autoconfig::DiscoveredKind::Imap,
        imap_host: "imap.example.org".into(),
        imap_port: 143,
        imap_tls: ImapTls::Starttls,
        smtp_host: "smtp.example.org".into(),
        smtp_port: 587,
        username: "bob@example.org".into(),
        source: crate::autoconfig::DiscoverySource::Autoconfig,
        confident: true,
    });
    s.modal = Some(Modal::AddAccount(Box::new(form)));
}

fn add_account_gmail(s: &mut Ui) {
    let mut form = AddAccountForm::new();
    form.tab = super::AddTab::Gmail;
    form.email.text = "harry.leach@gmail.com".into();
    form.display_name.text = "Harry".into();
    form.email.focused = false;
    form.email_was_focused = false;
    form.password.text = "abcd efgh ijkl mnop".into();
    form.password.focused = true;
    s.modal = Some(Modal::AddAccount(Box::new(form)));
}

fn settings(s: &mut Ui) {
    s.modal = Some(Modal::Settings(SettingsState::default()));
}

/// The unified inbox with a second account on the first one's domain, marking accounts
/// with `marker`.
fn three_accounts(s: &mut Ui, marker: AccountMarker) {
    s.accounts.insert(
        1,
        account("a3", "harry2@pluscosmic.dev", "Harry", AccountKind::Imap),
    );
    s.sync_states.insert("a3".into(), SyncState::Idle);
    for m in s.messages.iter_mut().filter(|m| [103, 105].contains(&m.id)) {
        m.account_id = "a3".into();
    }
    s.settings.account_marker = marker;
}

/// Settings editing an account's display name.
fn settings_rename(s: &mut Ui) {
    settings(s);
    s.start_rename("a1");
}

/// Settings scrolled to Updates, with a newer version found.
fn settings_update(s: &mut Ui) {
    s.modal = Some(Modal::Settings(SettingsState::default()));
    s.update = Some(crate::update::UpdateInfo {
        version: "0.1.160".into(),
        current_version: "0.1.149".into(),
        release_url: "https://github.com/PlusCosmic/cosmic-mail/releases/tag/v0.1.160".into(),
        method: crate::update::UpdateMethod::Installer,
        ready: false,
    });
    s.reveal = Some("updates".into());
}

fn toasts(s: &mut Ui) {
    s.toast("Message sent", false);
    s.toast(
        "Sync error: connection refused (imap.example.com:993)",
        true,
    );
}
