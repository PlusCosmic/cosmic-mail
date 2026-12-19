//! Dialogs: compose, add account, settings, and the command palette.

use rune::{col, el, row, text, text_input, Cursor, El, Key, KeyEvent, ScrollSpec, TextEdit, Tx};

use rune::Icon;

use super::chrome::{account_tag, base_tag};
use super::{
    btn, button, display, eyebrow, field_box, font, glyph, icon_button, icons, kbd, label, Kind,
    BODY, RADIUS, RADIUS_LG, SMALL,
};
use crate::accounts::ImapTls;
use crate::autoconfig::{DiscoveredKind, DiscoverySource};
use crate::ui::theme::{mix, scheme_words, Appearance, Palette};
use crate::ui::{
    Action, AddAccountForm, AddTab, ComposeForm, Modal, PaletteState, SettingsState, Ui, UpdateBusy,
};
use crate::update::{UpdateMethod, UpdateMode};

/// The open modal over a dimming scrim.
pub fn modal(s: &Ui, m: &Modal, p: &Palette) -> El {
    let (dialog, top) = match m {
        Modal::AddAccount(f) => (add_account(s, f, p), false),
        Modal::Settings(st) => (settings(s, st, p), false),
        Modal::Compose(f) => (compose(s, f, p), false),
        Modal::Palette(st) => (command_palette(st, p), true),
    };
    let dialog = dialog
        .fill(p.bg)
        .border(1.0, p.border)
        .radius(RADIUS)
        .shadow(24.0, 80.0, p.shadow.alpha(if p.dark { 0.6 } else { 0.28 }))
        .modal(true, |s: &mut Ui| s.close_modal());
    let scrim = col()
        .key("scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(p.shadow.alpha(if p.dark { 0.55 } else { 0.38 }))
        .items_center()
        .raise();
    if top {
        scrim.pt(110.0).child(dialog)
    } else {
        scrim.justify_center().py(24.0).child(dialog)
    }
}

fn dialog_head(title: &str, over: Option<String>, p: &Palette, enabled: bool) -> El {
    let mut words = col().grow(1.0).min_w(0.0).gap(3.0);
    if let Some(over) = over {
        words = words.child(eyebrow(over, p));
    }
    words = words.child(label(title.to_string(), display(23.0), p.fg));
    let close = if enabled {
        icon_button(
            "dialog-close",
            "Close",
            &icons::CLOSE,
            p.muted,
            p,
            |s, _| s.close_modal(),
        )
    } else {
        row().size(32.0, 32.0)
    };
    row()
        .key("dialog-head")
        .w_full()
        .pl(22.0)
        .pr(14.0)
        .pt(16.0)
        .pb(14.0)
        .gap(12.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(words)
        .child(close)
}

/// A labelled single-line field.
#[allow(clippy::too_many_arguments)]
fn field(
    key: &'static str,
    caption: &str,
    edit: &TextEdit,
    placeholder: &str,
    p: &Palette,
    enabled: bool,
    access: impl for<'a> Fn(&'a mut Ui) -> &'a mut TextEdit + 'static,
    extra: impl FnOnce(El) -> El,
) -> El {
    let mut input = text_input(edit, BODY)
        .key(key)
        .label(caption.to_string())
        .color(p.fg)
        .placeholder(placeholder.to_string(), p.muted_2)
        .single_line()
        .grow(1.0)
        .min_w(0.0)
        .on_edit(access);
    if !enabled {
        input = input.read_only(true);
    }
    input = extra(input);
    col()
        .w_full()
        .gap(4.0)
        .child(label(caption.to_string(), font(12.0, 600.0), p.muted))
        .child(field_box(format!("{key}-box"), edit.focused, p, input))
}

/// The open compose dialog's field. When the dialog closed under a pending
/// event, a scratch edit takes it (and the edit goes nowhere).
macro_rules! compose_field {
    ($name:ident) => {
        |s: &mut Ui| match &mut s.modal {
            Some(Modal::Compose(f)) => &mut f.$name,
            _ => &mut s.scratch_edit,
        }
    };
}

/// The open add-account dialog's field (scratch when it closed).
macro_rules! account_field {
    ($name:ident) => {
        |s: &mut Ui| match &mut s.modal {
            Some(Modal::AddAccount(f)) => &mut f.$name,
            _ => &mut s.scratch_edit,
        }
    };
}

/// Ctrl+Enter sends from any compose field.
fn send_on_ctrl_enter(e: El) -> El {
    e.on_input_key(|s: &mut Ui, ev: &KeyEvent, _tx: &mut Tx| {
        if ev.key == Key::Enter && (ev.mods.cmd || ev.mods.ctrl) {
            s.send_message();
            return true;
        }
        false
    })
}

fn compose_hdr_row(caption: &str, content: El, trailing: Option<El>, p: &Palette) -> El {
    let mut r = row()
        .w_full()
        .min_h(36.0)
        .pl(18.0)
        .pr(14.0)
        .py(4.0)
        .gap(10.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(
            row()
                .w(52.0)
                .child(label(caption.to_string(), font(12.0, 500.0), p.muted)),
        )
        .child(content);
    if let Some(t) = trailing {
        r = r.child(t);
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn compose_inline_input(
    key: &'static str,
    caption: &str,
    edit: &TextEdit,
    placeholder: &str,
    text_font: rune::tok::TextStyle,
    p: &Palette,
    enabled: bool,
    access: impl for<'a> Fn(&'a mut Ui) -> &'a mut TextEdit + 'static,
) -> El {
    let mut input = send_on_ctrl_enter(
        text_input(edit, text_font)
            .key(key)
            .label(caption.to_string())
            .color(p.fg)
            .placeholder(placeholder.to_string(), p.muted_2)
            .single_line()
            .grow(1.0)
            .min_w(0.0)
            .on_edit(access),
    );
    if !enabled {
        input = input.read_only(true);
    }
    input
}

fn mini_toggle(
    key: &'static str,
    caption: &'static str,
    active: bool,
    enabled: bool,
    p: &Palette,
    on: impl Fn(&mut Ui) + 'static,
) -> El {
    let mut chip = row()
        .key(key)
        .role("button")
        .label(caption)
        .px(7.0)
        .h(22.0)
        .center()
        .radius(RADIUS)
        .fill(if active {
            p.accent_soft
        } else {
            p.accent_soft.alpha(0.0)
        })
        .child(label(
            caption,
            font(11.5, 500.0),
            if active { p.accent } else { p.muted },
        ));
    if enabled {
        chip = chip
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(p.fg.alpha(0.06))
            .on_press(on);
    }
    chip
}

fn compose(s: &Ui, f: &ComposeForm, p: &Palette) -> El {
    let enabled = !f.busy;
    let is_reply = f.seed.reply_to_message_id.is_some();
    let has_draft_state = f.draft_id.is_some() || (f.has_user_edits() && !f.is_empty());
    let title = if f.draft_id.is_some() && !is_reply {
        "Draft"
    } else if is_reply {
        "Reply"
    } else {
        "New message"
    };
    let subtitle = if f.draft_id.is_some() && !f.is_dirty() {
        if f.remote_uid.is_some() {
            "Saved · synced to Drafts".to_string()
        } else {
            "Saved locally · syncs on close".to_string()
        }
    } else if f.has_user_edits() && !f.is_empty() && f.is_dirty() {
        "Saving draft…".to_string()
    } else if is_reply {
        f.seed
            .to_addrs
            .first()
            .map(|to| format!("Replying to {to}"))
            .unwrap_or_else(|| "Plain text · SMTP".to_string())
    } else {
        "Plain text · SMTP".to_string()
    };
    let saved_dot = f.draft_id.is_some() && !f.is_dirty();

    // Compact single-row title bar.
    let close = if enabled {
        icon_button(
            "dialog-close",
            "Close",
            &icons::CLOSE,
            p.muted,
            p,
            |s, _| s.close_modal(),
        )
    } else {
        row().size(28.0, 28.0)
    };
    let mut head_left =
        row()
            .grow(1.0)
            .min_w(0.0)
            .gap(8.0)
            .center_y()
            .child(label(title, font(13.5, 600.0), p.fg));
    if saved_dot {
        head_left = head_left.child(row().size(6.0, 6.0).radius(3.0).fill(p.accent));
    }
    head_left = head_left.child(label(subtitle, SMALL, p.muted));
    let head = row()
        .key("dialog-head")
        .w_full()
        .pl(18.0)
        .pr(10.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .fill(p.panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(head_left)
        .child(close);

    // From row: selectable chips when multiple accounts & new message, else compact inline address.
    let from_content = if s.accounts.len() > 1 && !is_reply {
        let mut chips = row()
            .key("compose-from")
            .grow(1.0)
            .min_w(0.0)
            .gap(5.0)
            .flex_wrap()
            .py(2.0);
        for acc in &s.accounts {
            let on = acc.id == f.account_id;
            let id = acc.id.clone();
            let name = if acc.display_name.is_empty() {
                acc.email.clone()
            } else {
                format!("{} <{}>", acc.display_name, acc.email)
            };
            let mut chip = row()
                .key(format!("from-{}", acc.id))
                .role("radio")
                .label(name.clone())
                .checked(on)
                .px(8.0)
                .h(22.0)
                .center()
                .radius(RADIUS)
                .border(
                    1.0,
                    if on {
                        p.accent_dim
                    } else {
                        p.border.alpha(0.0)
                    },
                )
                .fill(if on {
                    p.accent_soft
                } else {
                    p.accent_soft.alpha(0.0)
                })
                .child(label(
                    name,
                    font(12.0, if on { 500.0 } else { 400.0 }),
                    if on { p.fg } else { p.muted },
                ));
            if enabled {
                chip = chip
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .hover(p.fg.alpha(0.06))
                    .on_press(move |s: &mut Ui| {
                        if let Some(Modal::Compose(f)) = &mut s.modal {
                            f.account_id = id.clone();
                        }
                    });
            }
            chips = chips.child(chip);
        }
        chips
    } else {
        let sender_display = s
            .accounts
            .iter()
            .find(|a| a.id == f.account_id)
            .map(|acc| {
                if acc.display_name.is_empty() {
                    acc.email.clone()
                } else {
                    format!("{} <{}>", acc.display_name, acc.email)
                }
            })
            .unwrap_or_else(|| account_tag(s, &f.account_id));
        row().key("compose-from").grow(1.0).min_w(0.0).child(label(
            sender_display,
            font(12.5, 400.0),
            p.fg,
        ))
    };

    let cc_visible = f.show_cc || !f.cc.text.is_empty();
    let bcc_visible = f.show_bcc || !f.bcc.text.is_empty();
    let cc_bcc_toggles = row()
        .gap(3.0)
        .child(mini_toggle(
            "compose-toggle-cc",
            "Cc",
            cc_visible,
            enabled,
            p,
            |s| s.toggle_compose_cc(),
        ))
        .child(mini_toggle(
            "compose-toggle-bcc",
            "Bcc",
            bcc_visible,
            enabled,
            p,
            |s| s.toggle_compose_bcc(),
        ));

    // Generous borderless writing surface taking the majority of the dialog.
    let mut body_input = send_on_ctrl_enter(
        text_input(&f.body, BODY.lh(13.5 * 1.55))
            .key("compose-body")
            .label("Message body")
            .color(p.fg)
            .placeholder("Write your message…", p.muted_2)
            .grow(1.0)
            .min_w(0.0)
            .wrap()
            .on_edit(compose_field!(body)),
    );
    if !enabled {
        body_input = body_input.read_only(true);
    }
    let body_box = col()
        .key("compose-body-box")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(18.0)
        .py(14.0)
        .child(body_input.w_full())
        .scroll(ScrollSpec {
            stick_bottom: false,
        });

    let mut c = col()
        .key("compose")
        .role("dialog")
        .label("Compose message")
        .w(740.0)
        .max_w(920.0)
        .h_full()
        .max_h(760.0)
        .shrink()
        .min_h(0.0)
        .child(head)
        .child(compose_hdr_row("From", from_content, None, p))
        .child(compose_hdr_row(
            "To",
            compose_inline_input(
                "compose-to",
                "To",
                &f.to,
                "Recipients…",
                BODY,
                p,
                enabled,
                compose_field!(to),
            ),
            Some(cc_bcc_toggles),
            p,
        ));

    if cc_visible {
        c = c.child(compose_hdr_row(
            "Cc",
            compose_inline_input(
                "compose-cc",
                "Cc",
                &f.cc,
                "Add Cc recipients…",
                BODY,
                p,
                enabled,
                compose_field!(cc),
            ),
            None,
            p,
        ));
    }
    if bcc_visible {
        c = c.child(compose_hdr_row(
            "Bcc",
            compose_inline_input(
                "compose-bcc",
                "Bcc",
                &f.bcc,
                "Add Bcc recipients…",
                BODY,
                p,
                enabled,
                compose_field!(bcc),
            ),
            None,
            p,
        ));
    }

    c = c
        .child(compose_hdr_row(
            "Subject",
            compose_inline_input(
                "compose-subject",
                "Subject",
                &f.subject,
                "Subject",
                font(14.0, 600.0),
                p,
                enabled,
                compose_field!(subject),
            ),
            None,
            p,
        ))
        .child(body_box);

    // Compact attachments dock above the action bar when 1+ files are attached.
    let over_limit = f.attachments_over_limit();
    if !f.attachments.is_empty() {
        let total = f.total_attachment_bytes();
        let limit_mb = crate::send::MAX_ATTACHMENTS_BYTES / (1024 * 1024);
        let total_text = format!(
            "{} / {limit_mb} MB",
            crate::ui::format::format_bytes(total as f64)
        );
        let mut chips = row().grow(1.0).min_w(0.0).gap(6.0).flex_wrap().center_y();
        for (idx, att) in f.attachments.iter().enumerate() {
            let remove_path = att.path.clone();
            let size = crate::ui::format::format_bytes(att.size_bytes as f64);
            let mut rm = row()
                .key(format!("compose-att-remove-{idx}"))
                .role("button")
                .label(format!("Remove {}", att.name))
                .size(18.0, 18.0)
                .center()
                .radius(RADIUS)
                .child(glyph(&icons::CLOSE, 11.0, p.muted));
            if enabled {
                rm = rm
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .hover(p.fg.alpha(0.08))
                    .on_press(move |s: &mut Ui| s.remove_compose_attachment(&remove_path));
            }
            let chip = row()
                .key(format!("compose-att-{idx}"))
                .h(26.0)
                .pl(8.0)
                .pr(4.0)
                .gap(6.0)
                .center_y()
                .radius(RADIUS)
                .fill(p.bg)
                .border(1.0, p.border)
                .child(glyph(&icons::CLIP, 12.0, p.muted))
                .child(label(att.name.clone(), font(12.0, 500.0), p.fg))
                .child(label(size, font(11.0, 400.0), p.muted))
                .child(rm);
            chips = chips.child(chip);
        }
        let dock_row = row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(chips)
            .child(label(
                total_text,
                font(11.0, if over_limit { 600.0 } else { 400.0 }),
                if over_limit { p.error } else { p.muted },
            ));
        c = c.child(
            col()
                .key("compose-attachments")
                .w_full()
                .px(18.0)
                .py(9.0)
                .gap(6.0)
                .fill(p.panel)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                .child(dock_row),
        );
    }

    let displayed_error = f.error.clone().or_else(|| {
        over_limit.then(|| {
            let total = crate::ui::format::format_bytes(f.total_attachment_bytes() as f64);
            let limit_mb = crate::send::MAX_ATTACHMENTS_BYTES / (1024 * 1024);
            format!(
                "Attachments exceed the {limit_mb} MB limit ({total} total). Remove a file to send."
            )
        })
    });
    if let Some(err) = displayed_error {
        c = c.child(
            row()
                .w_full()
                .px(18.0)
                .py(7.0)
                .fill(p.panel)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                .child(error_line(&err, p)),
        );
    }

    let mut actions = row()
        .key("compose-actions")
        .w_full()
        .px(16.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
        .child(btn(
            "compose-attach",
            "Attach",
            Some(&icons::CLIP),
            None,
            Kind::Secondary,
            enabled,
            p,
            |s, tx| s.open_attach_dialog(tx),
        ));
    if has_draft_state {
        actions = actions.child(btn(
            "compose-discard",
            "Discard",
            Some(&icons::TRASH),
            None,
            Kind::Ghost,
            enabled,
            p,
            |s, _| s.discard_compose_draft(),
        ));
    }
    c.child(
        actions
            .child(el().grow(1.0))
            .child(btn(
                "compose-cancel",
                if has_draft_state {
                    "Save & close"
                } else {
                    "Cancel"
                },
                None,
                None,
                Kind::Ghost,
                enabled,
                p,
                |s, _| s.close_modal(),
            ))
            .child(btn(
                "compose-send",
                if f.busy { "Sending…" } else { "Send" },
                Some(&icons::SEND),
                Some("ctrl ⏎"),
                Kind::Primary,
                enabled,
                p,
                |s, _| s.send_message(),
            )),
    )
}

fn error_line(err: &str, p: &Palette) -> El {
    text(err.to_string())
        .key("dialog-error")
        .font(font(12.0, 400.0))
        .color(p.error)
        .wrap()
        .w_full()
}

fn tab(key: &'static str, caption: &'static str, on: bool, which: AddTab, p: &Palette) -> El {
    row()
        .key(key)
        .role("tab")
        .label(caption)
        .checked(on)
        .px(14.0)
        .h(30.0)
        .center()
        .border_sides(
            [0.0, 0.0, 2.0, 0.0],
            if on { p.accent } else { p.accent.alpha(0.0) },
        )
        .focusable(true)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut Ui| s.set_add_tab(which))
        .child(label(caption, BODY, if on { p.fg } else { p.muted }))
}

fn add_account(_s: &Ui, f: &AddAccountForm, p: &Palette) -> El {
    let enabled = !f.busy;
    let tabs = row()
        .key("add-tabs")
        .role("tablist")
        .w_full()
        .px(22.0)
        .gap(4.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(tab(
            "tab-imap",
            "IMAP",
            f.tab == AddTab::Imap,
            AddTab::Imap,
            p,
        ))
        .child(tab(
            "tab-gmail",
            "Gmail",
            f.tab == AddTab::Gmail,
            AddTab::Gmail,
            p,
        ));

    let mut body = col().key("add-body").w_full().px(22.0).py(18.0).gap(12.0);
    match f.tab {
        AddTab::Imap => {
            let pair = |a: El, b: El, narrow_b: bool| {
                let b = if narrow_b {
                    b.w(110.0)
                } else {
                    b.grow(1.0).min_w(0.0)
                };
                row()
                    .w_full()
                    .gap(10.0)
                    .child(a.grow(1.0).min_w(0.0))
                    .child(b)
            };
            body = body.child(pair(
                field(
                    "add-email",
                    "Email",
                    &f.email,
                    "you@example.com",
                    p,
                    enabled,
                    account_field!(email),
                    |e| {
                        e.on_input_change(|s: &mut Ui, _tx: &mut Tx| s.email_edited())
                            .on_submit(|s: &mut Ui, _tx: &mut Tx| s.run_discovery())
                    },
                ),
                field(
                    "add-display-name",
                    "Display name",
                    &f.display_name,
                    "",
                    p,
                    enabled,
                    account_field!(display_name),
                    |e| e,
                ),
                false,
            ));
            if let Some(status) = discovery_status(f, p) {
                body = body.child(status);
            }
            let imap_port_placeholder = if f.imap_tls == ImapTls::Starttls {
                "143"
            } else {
                "993"
            };
            let mut tls_choices = row()
                .key("add-imap-tls")
                .role("radiogroup")
                .label("IMAP security")
                .h(34.0)
                .gap(2.0)
                .px(3.0)
                .py(3.0)
                .center_y()
                .radius(RADIUS)
                .fill(p.panel_2)
                .border(1.0, p.border);
            for mode in ImapTls::ALL {
                let chosen = mode == f.imap_tls;
                let key = match mode {
                    ImapTls::Implicit => "add-imap-tls-implicit",
                    ImapTls::Starttls => "add-imap-tls-starttls",
                };
                let mut item = row()
                    .key(key)
                    .role("radio")
                    .label(mode.label())
                    .checked(chosen)
                    .h(26.0)
                    .px(11.0)
                    .center()
                    .radius(RADIUS)
                    .fill(if chosen { p.panel } else { p.panel_2 })
                    .child(label(
                        mode.label(),
                        font(12.0, 600.0),
                        if chosen { p.fg } else { p.muted },
                    ));
                if enabled {
                    item = item
                        .focusable(true)
                        .cursor(Cursor::Pointer)
                        .on_press(move |s: &mut Ui| s.set_add_imap_tls(mode));
                } else {
                    item = item.disabled(true).opacity(0.5);
                }
                tls_choices = tls_choices.child(item);
            }
            let imap_tls_field = col()
                .gap(4.0)
                .child(label("Security", font(12.0, 600.0), p.muted))
                .child(tls_choices);

            body = body
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .child(
                            field(
                                "add-imap-host",
                                "IMAP host",
                                &f.imap_host,
                                "imap.example.com",
                                p,
                                enabled,
                                account_field!(imap_host),
                                |e| e,
                            )
                            .grow(1.0)
                            .min_w(0.0),
                        )
                        .child(
                            field(
                                "add-imap-port",
                                "IMAP port",
                                &f.imap_port,
                                imap_port_placeholder,
                                p,
                                enabled,
                                account_field!(imap_port),
                                |e| {
                                    e.on_input_change(|s: &mut Ui, _tx: &mut Tx| {
                                        s.imap_port_edited()
                                    })
                                },
                            )
                            .w(82.0),
                        )
                        .child(imap_tls_field),
                )
                .child(pair(
                    field(
                        "add-smtp-host",
                        "SMTP host",
                        &f.smtp_host,
                        "smtp.example.com",
                        p,
                        enabled,
                        account_field!(smtp_host),
                        |e| e,
                    ),
                    field(
                        "add-smtp-port",
                        "SMTP port",
                        &f.smtp_port,
                        "587",
                        p,
                        enabled,
                        account_field!(smtp_port),
                        |e| e,
                    ),
                    true,
                ))
                .child(pair(
                    field(
                        "add-username",
                        "Username",
                        &f.username,
                        "defaults to email",
                        p,
                        enabled,
                        account_field!(username),
                        |e| e,
                    ),
                    field(
                        "add-password",
                        "Password",
                        &f.password,
                        "",
                        p,
                        enabled,
                        account_field!(password),
                        |e| {
                            e.secure()
                                .on_submit(|s: &mut Ui, _tx: &mut Tx| s.submit_imap_account())
                        },
                    ),
                    false,
                ));
            if let Some(err) = &f.error {
                body = body.child(error_line(err, p));
            }
            body = body.child(
                row()
                    .w_full()
                    .gap(8.0)
                    .child(el().grow(1.0))
                    .child(button("add-cancel", "Cancel", p, false, enabled, |s, _| {
                        s.close_modal()
                    }))
                    .child(button(
                        "add-submit",
                        if f.busy {
                            "Connecting…"
                        } else {
                            "Add account"
                        },
                        p,
                        true,
                        enabled,
                        |s, _| s.submit_imap_account(),
                    )),
            );
        }
        AddTab::Gmail => {
            body = body
                .child(
                    text(
                        "Gmail signs in with an app password: a 16-character password Google \
                         creates for one app. It needs 2-Step Verification on your Google \
                         account, and replaces your normal password here.",
                    )
                    .font(font(12.5, 400.0))
                    .color(p.muted)
                    .wrap()
                    .w_full(),
                )
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .child(
                            field(
                                "gmail-email",
                                "Email",
                                &f.email,
                                "you@gmail.com",
                                p,
                                enabled,
                                account_field!(email),
                                |e| e,
                            )
                            .grow(1.0)
                            .min_w(0.0),
                        )
                        .child(
                            field(
                                "gmail-display-name",
                                "Display name",
                                &f.display_name,
                                "",
                                p,
                                enabled,
                                account_field!(display_name),
                                |e| e,
                            )
                            .grow(1.0)
                            .min_w(0.0),
                        ),
                )
                .child(field(
                    "gmail-password",
                    "App password",
                    &f.password,
                    "16 characters",
                    p,
                    enabled,
                    account_field!(password),
                    |e| {
                        e.secure()
                            .on_submit(|s: &mut Ui, _tx: &mut Tx| s.submit_gmail_account())
                    },
                ));
            if let Some(err) = &f.error {
                body = body.child(error_line(err, p));
            }
            body = body.child(
                row()
                    .w_full()
                    .gap(8.0)
                    .child(btn(
                        "gmail-app-passwords",
                        "Create an app password",
                        Some(&icons::EXTERNAL),
                        None,
                        Kind::Secondary,
                        true,
                        p,
                        |s, _| s.open_link(crate::accounts::GMAIL_APP_PASSWORDS_URL),
                    ))
                    .child(el().grow(1.0))
                    .child(button(
                        "gmail-cancel",
                        "Cancel",
                        p,
                        false,
                        enabled,
                        |s, _| s.close_modal(),
                    ))
                    .child(button(
                        "gmail-submit",
                        if f.busy {
                            "Connecting…"
                        } else {
                            "Add account"
                        },
                        p,
                        true,
                        enabled,
                        |s, _| s.submit_gmail_account(),
                    )),
            );
        }
    }

    col()
        .key("add-account")
        .role("dialog")
        .label("Add account")
        .w(560.0)
        .child(dialog_head("Add an account", None, p, enabled))
        .child(tabs)
        .child(body)
}

/// The inline autodiscovery status: a toned notice under the email field.
fn discovery_status(f: &AddAccountForm, p: &Palette) -> Option<El> {
    let line = |msg: &str, tone: rune::Color, mark: &'static Icon| {
        row()
            .key("discovery")
            .w_full()
            .px(12.0)
            .py(9.0)
            .gap(10.0)
            .center_y()
            .radius(RADIUS_LG)
            .fill(mix(tone, 0.08, p.bg))
            .border(1.0, mix(tone, 0.4, p.border))
            .child(glyph(mark, 16.0, tone))
            .child(
                text(msg.to_string())
                    .font(font(12.5, 500.0))
                    .color(p.fg)
                    .wrap()
                    .grow(1.0)
                    .min_w(0.0),
            )
    };
    if f.detecting {
        return Some(line("Detecting settings…", p.info, &icons::SEARCH));
    }
    let d = f.discovered.as_ref()?;
    if d.kind == DiscoveredKind::Gmail {
        return Some(
            line(
                "This address is hosted by Google — add it with a Gmail app password",
                p.info,
                &icons::MAIL,
            )
            .child(button("use-gmail", "Use Gmail", p, true, true, |s, _| {
                s.set_add_tab(AddTab::Gmail)
            })),
        );
    }
    let found = |m| (m, p.ok, &icons::CHECK);
    let (msg, tone, mark) = match d.source {
        DiscoverySource::Ispdb => found("Settings found (Thunderbird ISPDB)"),
        DiscoverySource::Autoconfig => found("Settings found (provider autoconfig)"),
        DiscoverySource::Mx => found("Settings found (via MX lookup)"),
        DiscoverySource::Srv => found("Settings found (DNS SRV)"),
        DiscoverySource::Guess => (
            "Could not verify — guessed common defaults, please check",
            p.warn,
            &icons::ALERT,
        ),
    };
    Some(line(msg, tone, mark))
}

/// A labelled checkbox row in the settings dialog.
fn setting_toggle(
    key: &'static str,
    title: &'static str,
    description: &'static str,
    checked: bool,
    p: &Palette,
    toggle: fn(&mut crate::settings::Settings),
) -> El {
    let mut check = row()
        .size(18.0, 18.0)
        .center()
        .radius(RADIUS)
        .border(1.0, if checked { p.fill } else { p.border_strong })
        .fill(if checked { p.fill } else { p.panel_2 });
    if checked {
        check = check.child(glyph(&icons::CHECK, 13.0, p.fill_ink));
    }
    row()
        .key(key)
        .role("checkbox")
        .label(title)
        .checked(checked)
        .w_full()
        .gap(10.0)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut Ui| {
            let mut next = s.settings.clone();
            toggle(&mut next);
            s.update_settings(next);
        })
        .child(check.mt(2.0))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(label(title, font(13.5, 600.0), p.fg))
                .child(
                    text(description)
                        .font(font(12.5, 400.0).lh(18.0))
                        .color(p.muted)
                        .wrap()
                        .w_full(),
                ),
        )
}

/// The foundation's colour schemes as cards, and light, dark or the desktop's choice.
fn appearance(s: &Ui, p: &Palette) -> El {
    let mut modes = row()
        .key("appearance")
        .self_start()
        .role("radiogroup")
        .label("Appearance")
        .gap(2.0)
        .px(3.0)
        .py(3.0)
        .radius(RADIUS)
        .fill(p.panel_2)
        .border(1.0, p.border);
    for a in Appearance::ALL {
        let chosen = a == s.appearance;
        modes = modes.child(
            row()
                .key(format!("appearance-{}", a.name()))
                .role("radio")
                .label(a.label())
                .checked(chosen)
                .h(26.0)
                .px(14.0)
                .center()
                .radius(RADIUS)
                .fill(if chosen { p.panel } else { p.panel_2 })
                .focusable(true)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut Ui| s.set_appearance(a))
                .child(label(
                    a.label(),
                    font(12.5, 600.0),
                    if chosen { p.fg } else { p.muted },
                )),
        );
    }
    let schemes = rune_theme_foundation::parts::scheme_picker(
        s.scheme,
        p.dark,
        scheme_words,
        |s: &mut Ui, scheme, _tx: &mut Tx| s.set_scheme(scheme),
    );
    col().w_full().gap(12.0).child(modes).child(schemes)
}

/// Settings → Unified inbox: how each row shows its account.
fn account_marker(s: &Ui, p: &Palette) -> El {
    use crate::settings::AccountMarker;
    let mut choices = row()
        .key("account-marker")
        .self_start()
        .role("radiogroup")
        .label("Account marker")
        .gap(2.0)
        .px(3.0)
        .py(3.0)
        .radius(RADIUS)
        .fill(p.panel_2)
        .border(1.0, p.border);
    for marker in AccountMarker::ALL {
        let chosen = marker == s.settings.account_marker;
        let name = serde_json::to_value(marker)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        choices = choices.child(
            row()
                .key(format!("account-marker-{name}"))
                .role("radio")
                .label(marker.caption())
                .checked(chosen)
                .h(26.0)
                .px(14.0)
                .center()
                .radius(RADIUS)
                .fill(if chosen { p.panel } else { p.panel_2 })
                .focusable(true)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut Ui| s.set_account_marker(marker))
                .child(label(
                    marker.caption(),
                    font(12.5, 600.0),
                    if chosen { p.fg } else { p.muted },
                )),
        );
    }
    let explain = match s.settings.account_marker {
        AccountMarker::Label => "Each message shows its account's name.",
        _ => {
            "Each message carries its account's colour, the same as the account's \
             circle down the left. Hover the bar for the account's name."
        }
    };
    col().w_full().gap(10.0).child(choices).child(
        label(explain, font(12.5, 400.0).lh(18.0), p.muted)
            .wrap()
            .w_full(),
    )
}

/// Settings → Updates: where things stand, Check now, the action this copy allows, and the mode.
fn updates(s: &Ui, p: &Palette) -> El {
    let enabled = crate::update::current_version().is_some();
    let busy = s.update_busy;
    let status = if !enabled && s.update.is_none() {
        "This is a development build. It doesn't check for updates.".to_string()
    } else {
        match (busy, &s.update) {
            (Some(UpdateBusy::Checking), _) => "Checking for updates…".to_string(),
            (Some(UpdateBusy::Installing), Some(u)) => {
                format!("Downloading Cosmic Mail {}…", u.version)
            }
            (_, Some(u)) if u.ready => format!(
                "Cosmic Mail {} is ready. It installs when Cosmic Mail restarts.",
                u.version
            ),
            (_, Some(u)) => match u.method {
                UpdateMethod::PackageManager => format!(
                    "Cosmic Mail {} is available. Install it with your system's package manager.",
                    u.version
                ),
                UpdateMethod::Download => format!(
                    "Cosmic Mail {} is available. This copy can't replace itself: \
                     download it from the release page.",
                    u.version
                ),
                _ => format!("Cosmic Mail {} is available.", u.version),
            },
            (_, None) if s.update_checked => "Cosmic Mail is up to date.".to_string(),
            (_, None) => format!("You have Cosmic Mail {}.", crate::VERSION),
        }
    };

    let mut actions = row().gap(8.0).center_y().child(button(
        "update-check",
        "Check now",
        p,
        false,
        enabled && busy.is_none(),
        |s, _| s.check_for_update(),
    ));
    if let Some(u) = &s.update {
        if u.method.installs() {
            actions = actions.child(button(
                "update-install",
                if u.ready {
                    "Restart to update"
                } else {
                    "Install and restart"
                },
                p,
                true,
                busy.is_none(),
                |s, _| s.install_update(),
            ));
        } else if u.method == UpdateMethod::Download {
            actions = actions.child(button(
                "update-download",
                "Open download page",
                p,
                true,
                true,
                |s, _| s.install_update(),
            ));
        }
    }

    let choices: &[(UpdateMode, &str)] = if crate::update::CAN_INSTALL {
        &[
            (UpdateMode::Off, "Off"),
            (UpdateMode::Notify, "Notify"),
            (UpdateMode::Auto, "Automatic"),
        ]
    } else {
        &[(UpdateMode::Off, "Off"), (UpdateMode::Notify, "Notify")]
    };
    let mut modes = row()
        .key("update-mode")
        .self_start()
        .role("radiogroup")
        .label("Update checks")
        .gap(2.0)
        .px(3.0)
        .py(3.0)
        .radius(RADIUS)
        .fill(p.panel_2)
        .border(1.0, p.border);
    for &(mode, caption) in choices {
        let chosen = mode == s.settings.updates;
        let name = serde_json::to_value(mode)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        modes = modes.child(
            row()
                .key(format!("update-mode-{name}"))
                .role("radio")
                .label(caption)
                .checked(chosen)
                .h(26.0)
                .px(14.0)
                .center()
                .radius(RADIUS)
                .fill(if chosen { p.panel } else { p.panel_2 })
                .focusable(true)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut Ui| s.set_update_mode(mode))
                .child(label(
                    caption,
                    font(12.5, 600.0),
                    if chosen { p.fg } else { p.muted },
                )),
        );
    }
    let explain = match s.settings.updates {
        UpdateMode::Off => "Cosmic Mail doesn't look for new versions by itself.",
        UpdateMode::Notify => "Cosmic Mail looks for new versions on GitHub and tells you.",
        UpdateMode::Auto => {
            "Cosmic Mail downloads new versions from GitHub and installs them when you \
             close the window or quit."
        }
    };

    col()
        .key("updates")
        .w_full()
        .gap(12.0)
        .child(
            text(status)
                .key("update-status")
                .font(font(13.0, 500.0).lh(19.0))
                .color(p.fg)
                .wrap()
                .w_full(),
        )
        .child(actions)
        .child(
            col().w_full().gap(8.0).child(modes).child(
                text(explain)
                    .font(font(12.5, 400.0).lh(18.0))
                    .color(p.muted)
                    .wrap()
                    .w_full(),
            ),
        )
}

fn settings(s: &Ui, st: &SettingsState, p: &Palette) -> El {
    let remote_row = setting_toggle(
        "setting-remote-images",
        "Always download remote images",
        "Load HTTP(S) images in HTML messages without asking each time. \
         Messages still render as text only; no scripts, forms, or other \
         remote resources are ever loaded — only images are affected.",
        s.settings.always_download_remote_images,
        p,
        |st| st.always_download_remote_images = !st.always_download_remote_images,
    );
    // Windows and macOS always draw the app's titlebar: nothing to choose there.
    let title_bar_row = crate::settings::HAS_TITLE_BAR_SETTING.then(|| {
        setting_toggle(
            "setting-title-bar",
            "Show the window title bar",
            "The system title bar and borders, to move, minimise and close the window. \
             Turn off under a tiling window manager such as Hyprland, which draws its \
             own. Takes effect the next time Cosmic Mail starts.",
            s.settings.window_title_bar,
            p,
            |st| st.window_title_bar = !st.window_title_bar,
        )
    });

    let notifications = col()
        .w_full()
        .gap(12.0)
        .child(setting_toggle(
            "setting-notification-sound",
            "Play a sound for new mail",
            "New-mail notifications play the system's notification sound.",
            s.settings.notification_sound,
            p,
            |st| st.notification_sound = !st.notification_sound,
        ))
        .child(
            button(
                "test-notification",
                "Send a test notification",
                p,
                false,
                true,
                |s, _| s.test_notification(),
            )
            .self_start(),
        );

    let mut accounts = col().key("settings-accounts").w_full().gap(6.0);
    for acc in &s.accounts {
        let id = acc.id.clone();
        let kind = if s.is_gmail(&acc.id) { "Gmail" } else { "IMAP" };
        let info = row()
            .gap(0.0)
            .child(label(acc.email.clone(), SMALL, p.muted).truncate().shrink());
        let name = if acc.display_name.is_empty() {
            acc.email.clone()
        } else {
            acc.display_name.clone()
        };
        let renaming = st
            .renaming
            .as_deref()
            .filter(|(i, _)| i == &acc.id)
            .map(|(_, e)| e);
        let heading = match renaming {
            Some(edit) => field_box(
                format!("rename-{id}-box"),
                edit.focused,
                p,
                text_input(edit, BODY)
                    .key(format!("rename-{id}"))
                    .label("Name on sent mail")
                    .color(p.fg)
                    .placeholder("Name on sent mail", p.muted_2)
                    .single_line()
                    .grow(1.0)
                    .min_w(0.0)
                    .on_edit(|s: &mut Ui| match &mut s.modal {
                        Some(Modal::Settings(SettingsState {
                            renaming: Some(r), ..
                        })) => &mut r.1,
                        _ => &mut s.scratch_edit,
                    })
                    .on_submit(|s: &mut Ui, tx: &mut Tx| {
                        s.save_rename();
                        tx.blur();
                    })
                    .on_input_key(|s: &mut Ui, ev: &KeyEvent, tx: &mut Tx| {
                        if ev.key != Key::Escape {
                            return false;
                        }
                        s.cancel_rename();
                        tx.blur();
                        true
                    }),
            ),
            None => row()
                .gap(8.0)
                .center_y()
                .child(label(name, font(13.5, 650.0), p.fg).truncate().shrink())
                .child(
                    row()
                        .px(6.0)
                        .h(18.0)
                        .center()
                        .radius(RADIUS)
                        .border(1.0, p.border)
                        .child(label(kind, font(10.5, 600.0), p.muted)),
                ),
        };
        let mut r = row()
            .key(format!("settings-account-{}", acc.id))
            .w_full()
            .px(12.0)
            .py(10.0)
            .gap(12.0)
            .center_y()
            .radius(RADIUS_LG)
            .fill(p.panel)
            .border(1.0, p.border)
            .child(
                row()
                    .size(32.0, 32.0)
                    .center()
                    .radius(16.0)
                    .fill(p.slot(s.account_slot(&acc.id)))
                    .child(label(
                        base_tag(acc)
                            .chars()
                            .next()
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_default(),
                        font(12.0, 700.0),
                        p.bg,
                    )),
            )
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(heading)
                    .child(info),
            );
        let armed = st.pending_removal.as_ref().map(|(i, _)| i) == Some(&acc.id);
        if renaming.is_some() {
            r = r
                .child(button(
                    format!("save-rename-{id}"),
                    "Save",
                    p,
                    true,
                    true,
                    |s, _| s.save_rename(),
                ))
                .child(button(
                    format!("cancel-rename-{id}"),
                    "Cancel",
                    p,
                    false,
                    true,
                    |s, _| s.cancel_rename(),
                ));
        } else if armed {
            let confirm_id = id.clone();
            r = r
                .child(
                    button(
                        format!("confirm-remove-{id}"),
                        "Confirm remove",
                        p,
                        false,
                        true,
                        move |s, _| s.request_remove_account(confirm_id.clone()),
                    )
                    .border(1.0, p.error),
                )
                .child(button(
                    format!("cancel-remove-{id}"),
                    "Cancel",
                    p,
                    false,
                    true,
                    |s, _| {
                        if let Some(Modal::Settings(st)) = &mut s.modal {
                            st.pending_removal = None;
                        }
                    },
                ));
        } else {
            let rename_id = id.clone();
            r = r.child(button(
                format!("rename-account-{id}"),
                "Edit name",
                p,
                false,
                true,
                move |s, _| s.start_rename(&rename_id),
            ));
            let remove_id = id.clone();
            r = r.child(
                button(
                    format!("remove-{id}"),
                    "Remove",
                    p,
                    false,
                    true,
                    move |s, _| s.request_remove_account(remove_id.clone()),
                )
                .border(1.0, mix(p.error, 0.45, p.border)),
            );
        }
        accounts = accounts.child(r);
    }
    if s.accounts.is_empty() {
        accounts = accounts.child(label("No accounts configured.", font(12.0, 400.0), p.muted));
    }

    let section = |title: &str, content: El| {
        col()
            .w_full()
            .gap(10.0)
            .child(eyebrow(title, p))
            .child(content)
    };
    col()
        .key("settings")
        .role("dialog")
        .label("Settings")
        .w(700.0)
        .shrink()
        .min_h(0.0)
        .child(dialog_head("Settings", None, p, true))
        .child(
            // Taller than the window (more accounts, platform-only sections):
            // shrink to fit and scroll rather than spill off both edges.
            col()
                .key("settings-body")
                .w_full()
                .shrink()
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .px(22.0)
                .py(18.0)
                .gap(22.0)
                .child(section("Appearance", appearance(s, p)))
                .child(section("Reading", remote_row))
                .child(section("Unified inbox", account_marker(s, p)))
                .child(section("Notifications", notifications))
                .children(title_bar_row.map(|row| section("Window", row)))
                .child(section("Accounts", accounts))
                .child(section("Updates", updates(s, p)))
                .child(section(
                    "About",
                    label(
                        format!("Cosmic Mail {}", crate::VERSION),
                        font(12.0, 400.0),
                        p.muted,
                    )
                    .key("about-version"),
                )),
        )
}

fn command_palette(st: &PaletteState, p: &Palette) -> El {
    let results = st.results();
    let selected = st.selected.min(results.len().saturating_sub(1));
    let input = text_input(&st.query, font(16.0, 400.0))
        .key("palette-input")
        .label("Command palette")
        .role("combobox")
        .color(p.fg)
        .placeholder(st.placeholder, p.muted_2)
        .single_line()
        .grow(1.0)
        .min_w(0.0)
        .on_edit(|s: &mut Ui| match &mut s.modal {
            Some(Modal::Palette(st)) => &mut st.query,
            _ => &mut s.scratch_edit,
        })
        .on_input_change(|s: &mut Ui, _tx: &mut Tx| {
            if let Some(Modal::Palette(st)) = &mut s.modal {
                st.selected = 0;
            }
        })
        .on_input_key(|s: &mut Ui, ev: &KeyEvent, tx: &mut Tx| palette_key(s, ev, tx));

    let mut list = col()
        .key("palette-list")
        .role("listbox")
        .label("Commands")
        .w_full()
        .max_h(400.0)
        .px(8.0)
        .py(8.0)
        .gap(2.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    if results.is_empty() {
        list = list.child(row().px(14.0).py(10.0).child(label(
            "No matching commands",
            font(12.0, 400.0),
            p.muted,
        )));
    }
    for (pos, &i) in results.iter().enumerate() {
        let cmd = &st.commands[i];
        let on = pos == selected;
        let action = cmd.action.clone();
        let mut item = row()
            .key(format!("pal-{}", cmd.id))
            .role("option")
            .label(cmd.title.clone())
            .checked(on)
            .w_full()
            .px(8.0)
            .h(42.0)
            .gap(12.0)
            .center_y()
            .radius(RADIUS)
            .fill(if on { p.panel } else { p.panel.alpha(0.0) })
            .border(1.0, if on { p.border } else { p.border.alpha(0.0) })
            .child(
                row()
                    .size(28.0, 28.0)
                    .center()
                    .radius(RADIUS)
                    .fill(if on { p.fill } else { p.panel_2 })
                    .child(glyph(
                        action_icon(&cmd.action),
                        15.0,
                        if on { p.fill_ink } else { p.muted },
                    )),
            )
            .cursor(Cursor::Pointer)
            .on_hover(move |s: &mut Ui| {
                if let Some(Modal::Palette(st)) = &mut s.modal {
                    st.selected = pos;
                }
            })
            .on_press_tx(move |s: &mut Ui, tx: &mut Tx| {
                s.modal = None;
                s.run_action(action.clone(), tx);
            })
            .child(
                label(cmd.title.clone(), font(13.5, 400.0), p.fg)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            );
        if let Some(h) = cmd.hint {
            item = item.child(kbd(h, p));
        }
        list = list.child(item);
    }

    col()
        .key("palette")
        .role("dialog")
        .label("Command palette")
        .w(620.0)
        .child(
            row()
                .key("palette-head")
                .w_full()
                .px(16.0)
                .h(54.0)
                .gap(12.0)
                .center_y()
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
                .child(glyph(&icons::CHEVRON, 17.0, p.muted))
                .child(input)
                .child(kbd("ctrl k", p)),
        )
        .child(list)
        .child({
            let hint = |keys: &[&str], what: &str| {
                let mut r = row().gap(3.0).center_y();
                for k in keys {
                    r = r.child(kbd(k, p));
                }
                r.child(label(what.to_string(), SMALL, p.muted).ml(3.0))
            };
            row()
                .w_full()
                .px(16.0)
                .py(8.0)
                .gap(16.0)
                .center_y()
                .fill(p.panel_2)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                .child(hint(&["↑", "↓"], "select"))
                .child(hint(&["⏎"], "run"))
                .child(hint(&["esc"], "close"))
                .child(el().grow(1.0))
                .child(label(
                    format!("{} of {} commands", results.len(), st.commands.len()),
                    SMALL,
                    p.muted,
                ))
        })
}

/// The icon a palette command shows, by what it does.
fn action_icon(a: &Action) -> &'static Icon {
    match a {
        Action::Unified => &icons::INBOX,
        Action::OpenAccount(_) => &icons::MAIL,
        Action::GoFolder(_) => &icons::FOLDER,
        Action::Compose => &icons::PEN,
        Action::Reply { all: false } => &icons::REPLY,
        Action::Reply { all: true } => &icons::REPLY_ALL,
        Action::ToggleRead => &icons::MAIL_OPEN,
        Action::Archive => &icons::ARCHIVE,
        Action::Delete => &icons::TRASH,
        Action::ToggleFlag => &icons::FLAG,
        Action::MovePicker | Action::MoveTo { .. } => &icons::MOVE,
        Action::SyncFolder | Action::SyncAccount(_) => &icons::SYNC,
        Action::AddAccount => &icons::PLUS,
        Action::OpenSettings => &icons::SLIDERS,
        Action::FocusSearch => &icons::SEARCH,
    }
}

/// Palette keys: arrows / Ctrl-N/P move, Enter runs, Escape closes.
fn palette_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(Modal::Palette(st)) = &mut s.modal else {
        return false;
    };
    let n = st.results().len();
    let step = |st: &mut PaletteState, d: isize| {
        if n > 0 {
            st.selected = ((st.selected.min(n - 1) as isize + d).rem_euclid(n as isize)) as usize;
        }
    };
    match &ev.key {
        Key::Down => step(st, 1),
        Key::Up => step(st, -1),
        Key::Command('n') if ev.mods.ctrl => step(st, 1),
        Key::Command('p') if ev.mods.ctrl => step(st, -1),
        Key::Enter => {
            let results = st.results();
            let action = results
                .get(st.selected.min(n.saturating_sub(1)))
                .map(|&i| st.commands[i].action.clone());
            // Close first so focus a command requests (search, a modal) wins.
            s.modal = None;
            if let Some(action) = action {
                s.run_action(action, tx);
            }
        }
        Key::Escape => s.modal = None,
        _ => return false,
    }
    if let Some(Modal::Palette(st)) = &s.modal {
        if let Some(&i) = st.results().get(st.selected) {
            tx.scroll_into_view(format!("pal-{}", st.commands[i].id));
        }
    }
    true
}
