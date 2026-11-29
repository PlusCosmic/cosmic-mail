//! Desktop notifications via `notify-rust` on Windows, macOS and Linux.
//!
//! Clicking a notification's body emits `AppEvent::Activate`, which shows and
//! focuses the main window (reopening it if closed). Single-message new-mail
//! notifications also attach **Mark read** and (when the account has an archive
//! folder) **Archive** triage actions on every platform — via D-Bus actions on
//! Linux, native toast buttons on Windows, and the `Options` dropdown menu on
//! macOS — routed straight to the backend without opening or focusing the
//! window. Summary (>3) and test notifications stay click-to-focus only. Action
//! handling runs on a dedicated thread so waiting on the user never blocks the
//! sync engine.
//!
//! On Linux, notifications carry the app-name "Cosmic Mail" (so users can
//! theme/script per app-name in their notification daemon), a
//! `dev.pluscosmic.mail` desktop-entry hint, and a `default` action for body
//! clicks.
//!
//! Sound follows `Settings.notificationSound`: on macOS the system alert sound
//! (`NSUserNotificationDefaultSoundName`), on Windows the "Mail" toast sound, and
//! on Linux the freedesktop `message-new-email` sound-name hint (daemons that
//! play sounds honour it; mako plays none itself, but an `on-notify` rule can). Only the first
//! notification of a batch makes a sound.
//!
//! On macOS notifications are posted as the app bundle (`dev.pluscosmic.mail`,
//! registered with Launch Services by installing `Cosmic Mail.app`), so they carry
//! its name and icon and are allowed or muted under its entry in System Settings →
//! Notifications. Without that, `mac-notification-sys` posts them as Finder.
//!
//! On Windows toasts are posted under the AppUserModelID `dev.pluscosmic.mail`
//! (without one, `notify-rust` uses PowerShell's, and the toast reads "Windows
//! PowerShell"). The installer puts that id on its Start-menu shortcut, and the
//! app itself registers it under `HKCU\Software\Classes\AppUserModelId` before
//! its first toast, so the portable zip (no shortcut) is named Cosmic Mail too.

use std::sync::Arc;

use crate::events::{AppEvent, Events};
#[cfg(all(unix, not(target_os = "macos")))]
use notify_rust::Hint;
use notify_rust::{Notification, NotificationResponse};

const APP_NAME: &str = "Cosmic Mail";
const DESKTOP_ENTRY: &str = "dev.pluscosmic.mail";
/// XDG icon-theme name installed by the Linux package (`hicolor/*/apps/cosmic-mail.png`,
/// matching `Icon=cosmic-mail` in `dev.pluscosmic.mail.desktop`). macOS and Windows ignore
/// `.icon()` and take their icons from the app bundle and `IconUri` respectively.
const ICON_NAME: &str = "cosmic-mail";
const ACTION_DEFAULT: &str = "default";
const ACTION_MARK_READ: &str = "mark-read";
const ACTION_ARCHIVE: &str = "archive";

/// A single new-message notification's content and local message identity.
pub struct NewMail {
    pub message_id: i64,
    pub from_name: String,
    pub subject: String,
}

/// A headless triage action invoked from a notification button/menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriageAction {
    MarkRead(i64),
    Archive(i64),
}

/// Callback invoked when the user triggers a triage action on a notification.
///
/// Decoupled from `Backend` so notification handling stays unit-testable and
/// does not hold a strong `Arc<Backend>` cycle.
pub type ActionHandler = Arc<dyn Fn(TriageAction) + Send + Sync>;

/// Target metadata for a notification that offers triage actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TriageTarget {
    message_id: i64,
    can_archive: bool,
}

/// One notification to emit after batching.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Toast {
    summary: String,
    body: String,
    /// `Some` for single-message new-mail notifications; `None` for collapsed
    /// >3 summaries and test notifications (click-to-focus only).
    triage: Option<TriageTarget>,
}

/// What a platform `NotificationResponse` means to the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Activate,
    Triage(TriageAction),
    Ignore,
}

/// Send notifications for a batch of new messages that arrived in an inbox
/// during one sync pass. Per the contract: 1..=3 messages produce one
/// notification each (with triage actions); more than 3 collapse into a single
/// summary notification (click-to-focus only). With `sound`, the first
/// notification of the batch plays the new-mail sound.
pub fn notify_new_mail(
    events: &Events,
    on_action: &ActionHandler,
    account_email: &str,
    new: &[NewMail],
    can_archive: bool,
    sound: bool,
) {
    for (i, toast) in batch(account_email, new, can_archive)
        .into_iter()
        .enumerate()
    {
        show(events, Some(on_action), &toast, sound && i == 0);
    }
}

/// The notifications to emit for one batch of new mail.
fn batch(account_email: &str, new: &[NewMail], can_archive: bool) -> Vec<Toast> {
    if new.len() > 3 {
        vec![Toast {
            summary: format!("{} new messages", new.len()),
            body: format!("in {account_email}"),
            triage: None,
        }]
    } else {
        new.iter()
            .map(|m| Toast {
                summary: format!("New mail — {}", m.from_name),
                body: m.subject.clone(),
                triage: Some(TriageTarget {
                    message_id: m.message_id,
                    can_archive,
                }),
            })
            .collect()
    }
}

/// Send a sample notification (used by the `test_notification` command), with
/// the new-mail sound when `sound` is on.
pub fn test(events: &Events, sound: bool) {
    let toast = Toast {
        summary: "Cosmic Mail".into(),
        body: "Notifications are working. Click to focus the window.".into(),
        triage: None,
    };
    show(events, None, &toast, sound);
}

/// Post macOS notifications as the app bundle rather than Finder. Must run
/// before the first notification; `mac-notification-sys` takes the identity
/// once per process.
#[cfg(target_os = "macos")]
fn set_macos_identity() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Err(err) = notify_rust::set_application(DESKTOP_ENTRY) {
            // Not registered with Launch Services (Cosmic Mail.app was never
            // installed): notifications still show, under another app's name.
            tracing::warn!(error = %err, "could not post notifications as {DESKTOP_ENTRY}");
        }
    });
}

/// Construct the platform `Notification` for a [`Toast`].
fn build_notification(toast: &Toast, sound: bool) -> Notification {
    let mut notification = Notification::new();
    notification
        .appname(APP_NAME)
        .summary(&toast.summary)
        .body(&toast.body)
        .icon(ICON_NAME);

    #[cfg(target_os = "macos")]
    if sound {
        notification.sound_name("NSUserNotificationDefaultSoundName");
    }
    #[cfg(target_os = "windows")]
    if sound {
        notification.sound_name("Mail");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    notification.hint(if sound {
        Hint::SoundName("message-new-email".to_string())
    } else {
        Hint::SuppressSound(true)
    });

    #[cfg(target_os = "windows")]
    notification.app_id(DESKTOP_ENTRY);

    // On Linux/XDG, the `default` action is what turns a body click into an
    // activation signal. macOS and Windows already report body clicks as
    // `NotificationResponse::Default` without a `default` action (adding one
    // there would render a spurious "Open" button).
    #[cfg(all(unix, not(target_os = "macos")))]
    notification
        .hint(Hint::DesktopEntry(DESKTOP_ENTRY.to_string()))
        .action(ACTION_DEFAULT, "Open");

    // Attach cross-OS triage actions for single-message notifications.
    // `Mark read` comes first so that if macOS's `Options` button is triggered
    // directly without opening its dropdown, `notify-rust`'s first-action
    // fallback never unexpectedly archives a message out of Inbox.
    if let Some(triage) = toast.triage {
        notification.action(ACTION_MARK_READ, "Mark read");
        if triage.can_archive {
            notification.action(ACTION_ARCHIVE, "Archive");
        }
    }

    notification
}

/// Build, show, and wire up the click and triage action listener for a notification.
fn show(events: &Events, on_action: Option<&ActionHandler>, toast: &Toast, sound: bool) {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut notification = build_notification(toast, sound);
    #[cfg(all(unix, not(target_os = "macos")))]
    let notification = build_notification(toast, sound);

    let triage = toast.triage;

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let events = events.clone();
        let on_action = on_action.cloned();
        // On macOS `show` only builds a handle; posting happens on the handle's
        // thread, either waiting for the response (`listen`) or, past the cap,
        // fire-and-forget on drop (which still waits up to a couple of seconds for
        // delivery). On Windows `show` posts the toast. Either way the identity is
        // set up here, off the sync engine's thread.
        std::thread::spawn(move || {
            #[cfg(target_os = "macos")]
            set_macos_identity();
            #[cfg(target_os = "windows")]
            register_windows_app_id();
            let slot = ClickListener::claim();
            if slot.is_none() {
                // Past the listener cap: drop action buttons so we don't render
                // buttons whose callbacks nobody is listening for.
                notification.actions.clear();
            }
            match notification.show() {
                Ok(handle) => match slot {
                    Some(_slot) => listen(&events, on_action.as_ref(), triage, |respond| {
                        handle.wait_for_response(respond)
                    }),
                    None => drop(handle),
                },
                Err(err) => tracing::warn!(error = %err, "failed to show notification"),
            }
        });
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    match notification.show() {
        Ok(handle) => {
            let events = events.clone();
            let on_action = on_action.cloned();
            // wait_for_response blocks until the user acts or the notification
            // closes; run it off the sync/async runtime on a dedicated thread.
            std::thread::spawn(move || {
                listen(&events, on_action.as_ref(), triage, |respond| {
                    handle.wait_for_response(respond)
                })
            });
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to show notification");
        }
    }
}

/// Block until the user clicks the notification, invokes a triage action, or
/// the notification closes. Runs on its own thread. `wait` is the handle's
/// `wait_for_response`, passed as a closure because `notify-rust` does not
/// export its Windows `NotificationHandle` type.
fn listen(
    events: &Events,
    on_action: Option<&ActionHandler>,
    triage: Option<TriageTarget>,
    wait: impl FnOnce(&dyn Fn(&NotificationResponse)) -> notify_rust::error::Result<()>,
) {
    let result = wait(
        &|response: &NotificationResponse| match interpret(response, triage) {
            Outcome::Activate => {
                tracing::debug!(?response, "notification click received");
                events.emit(AppEvent::Activate);
            }
            Outcome::Triage(action) => {
                tracing::debug!(?response, ?action, "notification triage action received");
                if let Some(handler) = on_action {
                    handler(action);
                }
            }
            Outcome::Ignore => {
                tracing::debug!(?response, "notification closed or ignored");
            }
        },
    );
    if let Err(err) = result {
        tracing::warn!(error = %err, "notification action listener failed");
    }
}

/// Map a platform response to an app outcome.
fn interpret(response: &NotificationResponse, triage: Option<TriageTarget>) -> Outcome {
    match response {
        NotificationResponse::Default => Outcome::Activate,
        NotificationResponse::Action(key) if key == ACTION_DEFAULT => Outcome::Activate,
        NotificationResponse::Action(key) if key == ACTION_MARK_READ => match triage {
            Some(target) => Outcome::Triage(TriageAction::MarkRead(target.message_id)),
            None => Outcome::Ignore,
        },
        NotificationResponse::Action(key) if key == ACTION_ARCHIVE => match triage {
            Some(target) if target.can_archive => {
                Outcome::Triage(TriageAction::Archive(target.message_id))
            }
            _ => Outcome::Ignore,
        },
        NotificationResponse::Action(_)
        | NotificationResponse::Reply(_)
        | NotificationResponse::Closed(_) => Outcome::Ignore,
    }
}

/// Register the AppUserModelID toasts are posted under, with Cosmic Mail's name
/// and (when `icon.png` sits beside the executable, as the installer and the
/// portable zip put it) icon, so Windows labels the toast as Cosmic Mail and not
/// PowerShell. Per user (HKCU), once per process; rewriting the same values is
/// harmless, and keeps `IconUri` right if a portable copy moves. The installer's
/// shortcut carries the id too, and its uninstaller removes the key.
#[cfg(target_os = "windows")]
fn register_windows_app_id() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let key = format!(r"HKCU\Software\Classes\AppUserModelId\{DESKTOP_ENTRY}");
        let mut values = vec![("DisplayName", APP_NAME.to_string())];
        let icon = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("icon.png")))
            .filter(|icon| icon.is_file());
        if let Some(icon) = icon {
            values.push(("IconUri", icon.display().to_string()));
        }
        for (name, data) in values {
            if let Err(err) = reg_add(&key, name, &data) {
                // Toasts still show; Windows may label them with the bare id.
                tracing::warn!(error = %err, "could not register {DESKTOP_ENTRY} ({name})");
            }
        }
    });
}

/// Set one string value under an HKCU key with `reg.exe` (fixed arguments, no
/// shell; no console window flashes up).
#[cfg(target_os = "windows")]
fn reg_add(key: &str, name: &str, data: &str) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = Command::new("reg")
        .args(["add", key, "/v", name, "/t", "REG_SZ", "/d", data, "/f"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    anyhow::ensure!(status.success(), "reg add exited with {status}");
    Ok(())
}

/// A click listener's slot (macOS and Windows). A listener thread waits until its
/// notification is clicked or goes away: on macOS a notification left in
/// Notification Center keeps it waiting until clicked or cleared; on Windows the
/// toast's `Dismissed` event ends it when the toast leaves the screen. So the
/// number of listeners is capped; past the cap a notification still shows, and
/// a click on it still brings the app forward on macOS (AppKit activates the
/// bundle), it just can't reopen a closed window.
#[cfg(any(target_os = "macos", target_os = "windows"))]
struct ClickListener;

#[cfg(any(target_os = "macos", target_os = "windows"))]
static CLICK_LISTENERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl ClickListener {
    const MAX: usize = 32;

    fn claim() -> Option<ClickListener> {
        use std::sync::atomic::Ordering;
        CLICK_LISTENERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < Self::MAX).then_some(n + 1)
            })
            .ok()
            .map(|_| ClickListener)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl Drop for ClickListener {
    fn drop(&mut self) {
        CLICK_LISTENERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn mail(n: usize) -> Vec<NewMail> {
        (0..n)
            .map(|i| NewMail {
                message_id: (i as i64) + 100,
                from_name: format!("Sender {i}"),
                subject: format!("Subject {i}"),
            })
            .collect()
    }

    #[test]
    fn up_to_three_messages_notify_one_each() {
        let out = batch("me@example.com", &mail(3), true);
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[0],
            Toast {
                summary: "New mail — Sender 0".into(),
                body: "Subject 0".into(),
                triage: Some(TriageTarget {
                    message_id: 100,
                    can_archive: true,
                }),
            }
        );
        assert_eq!(
            out[2].triage,
            Some(TriageTarget {
                message_id: 102,
                can_archive: true,
            })
        );
    }

    #[test]
    fn more_than_three_collapse_into_one_without_triage_actions() {
        let out = batch("me@example.com", &mail(4), true);
        assert_eq!(
            out,
            vec![Toast {
                summary: "4 new messages".into(),
                body: "in me@example.com".into(),
                triage: None,
            }]
        );
    }

    #[test]
    fn build_notification_attaches_expected_actions_in_order() {
        let single_archivable = Toast {
            summary: "New mail — Alice".into(),
            body: "Hi".into(),
            triage: Some(TriageTarget {
                message_id: 7,
                can_archive: true,
            }),
        };
        let n = build_notification(&single_archivable, false);
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(
            n.actions,
            vec![
                "default",
                "Open",
                "mark-read",
                "Mark read",
                "archive",
                "Archive",
            ]
        );
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        assert_eq!(
            n.actions,
            vec!["mark-read", "Mark read", "archive", "Archive"]
        );

        let single_no_archive = Toast {
            summary: "New mail — Alice".into(),
            body: "Hi".into(),
            triage: Some(TriageTarget {
                message_id: 7,
                can_archive: false,
            }),
        };
        let n = build_notification(&single_no_archive, false);
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(n.actions, vec!["default", "Open", "mark-read", "Mark read"]);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        assert_eq!(n.actions, vec!["mark-read", "Mark read"]);

        let summary = Toast {
            summary: "4 new messages".into(),
            body: "in me@example.com".into(),
            triage: None,
        };
        let n = build_notification(&summary, false);
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(n.actions, vec!["default", "Open"]);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        assert!(n.actions.is_empty());
    }

    #[test]
    fn interpret_distinguishes_clicks_triage_and_ignores() {
        use notify_rust::CloseReason;

        let target = Some(TriageTarget {
            message_id: 42,
            can_archive: true,
        });
        let no_archive = Some(TriageTarget {
            message_id: 42,
            can_archive: false,
        });

        assert_eq!(
            interpret(&NotificationResponse::Default, target),
            Outcome::Activate
        );
        assert_eq!(
            interpret(&NotificationResponse::Action("default".into()), target),
            Outcome::Activate
        );
        assert_eq!(
            interpret(&NotificationResponse::Action("mark-read".into()), target),
            Outcome::Triage(TriageAction::MarkRead(42))
        );
        assert_eq!(
            interpret(&NotificationResponse::Action("archive".into()), target),
            Outcome::Triage(TriageAction::Archive(42))
        );
        assert_eq!(
            interpret(&NotificationResponse::Action("archive".into()), no_archive),
            Outcome::Ignore
        );
        assert_eq!(
            interpret(&NotificationResponse::Action("mark-read".into()), None),
            Outcome::Ignore
        );
        assert_eq!(
            interpret(&NotificationResponse::Action("archive".into()), None),
            Outcome::Ignore
        );
        assert_eq!(
            interpret(&NotificationResponse::Action("unknown".into()), target),
            Outcome::Ignore
        );
        assert_eq!(
            interpret(
                &NotificationResponse::Closed(CloseReason::Dismissed),
                target
            ),
            Outcome::Ignore
        );
        assert_eq!(
            interpret(&NotificationResponse::Reply("hi".into()), target),
            Outcome::Ignore
        );
    }

    #[test]
    fn listen_routes_triage_without_activating_window() {
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let emitted_clone = emitted.clone();
        let events = Events::new(move |ev| emitted_clone.lock().unwrap().push(ev));

        let actions = Arc::new(Mutex::new(Vec::new()));
        let actions_clone = actions.clone();
        let handler: ActionHandler = Arc::new(move |act| actions_clone.lock().unwrap().push(act));

        let target = Some(TriageTarget {
            message_id: 42,
            can_archive: true,
        });

        listen(&events, Some(&handler), target, |respond| {
            respond(&NotificationResponse::Action("archive".into()));
            Ok(())
        });
        assert!(emitted.lock().unwrap().is_empty());
        assert_eq!(*actions.lock().unwrap(), vec![TriageAction::Archive(42)]);

        listen(&events, Some(&handler), target, |respond| {
            respond(&NotificationResponse::Action("mark-read".into()));
            Ok(())
        });
        assert!(emitted.lock().unwrap().is_empty());
        assert_eq!(
            *actions.lock().unwrap(),
            vec![TriageAction::Archive(42), TriageAction::MarkRead(42)]
        );

        listen(&events, Some(&handler), target, |respond| {
            respond(&NotificationResponse::Default);
            Ok(())
        });
        assert_eq!(*emitted.lock().unwrap(), vec![AppEvent::Activate]);
        assert_eq!(actions.lock().unwrap().len(), 2);
    }

    #[test]
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn click_listeners_are_capped() {
        let held: Vec<_> = std::iter::from_fn(ClickListener::claim)
            .take(ClickListener::MAX + 1)
            .collect();
        assert_eq!(held.len(), ClickListener::MAX);
        drop(held);
        assert!(ClickListener::claim().is_some(), "slots come back on drop");
    }

    #[test]
    fn nothing_new_notifies_nothing() {
        assert!(batch("me@example.com", &[], true).is_empty());
    }
}
