//! The system dialogs that ask the user to approve allowlisting an app, and
//! agents acting on the parts of an app the user hides.
//!
//! CFUserNotification alerts: the UserNotificationCenter system process
//! draws and runs them, so the calling thread needs no event loop of its
//! own, and the window belongs to an app agents may never control (policy.rs).

use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{
    CFOptionFlags, CFString, CFUserNotification, kCFUserNotificationAlternateResponse,
    kCFUserNotificationCautionAlertLevel, kCFUserNotificationOtherResponse,
};
use objc2_foundation::{NSFileManager, NSString};

use crate::ports::{Consent, Grant, HiddenActionConsent, PortResult};

/// After this long without an answer the dialog closes and counts as a no.
const TIMEOUT_SECS: f64 = 120.0;

pub struct MacConsent;

impl Consent for MacConsent {
    fn confirm_allow(&self, bundle_id: &str) -> PortResult<Grant> {
        let (header, message) = dialog_text(bundle_id, installed_app_name(bundle_id).as_deref());
        // The two ways to allow are the alternate and other buttons.
        let (status, response) = alert(&header, &message, Some("Allow, content only"));
        answer(status, response)
    }
}

impl HiddenActionConsent for MacConsent {
    fn confirm_hidden_action(&self, app_name: &str, bundle_id: &str, menus: bool) -> PortResult<bool> {
        let (header, message) = hidden_action_text(app_name, bundle_id, menus);
        let (status, response) = alert(&header, &message, None);
        hidden_action_answer(status, response)
    }
}

/// Shows a caution alert whose default button, which Return picks, is Don't
/// Allow, with Allow as the alternate button and `other` as a third. Blocks
/// until a button is clicked or the timeout; returns the status and response.
fn alert(header: &str, message: &str, other: Option<&str>) -> (i32, CFOptionFlags) {
    let mut response: CFOptionFlags = 0;
    let other = other.map(CFString::from_str);
    // SAFETY: every string is a valid CFString; `response` outlives the call.
    let status = unsafe {
        CFUserNotification::display_alert(
            TIMEOUT_SECS,
            kCFUserNotificationCautionAlertLevel,
            None,
            None,
            None,
            Some(&CFString::from_str(header)),
            Some(&CFString::from_str(message)),
            Some(&CFString::from_static_str("Don't Allow")),
            Some(&CFString::from_static_str("Allow")),
            other.as_deref(),
            &mut response,
        )
    };
    (status, response)
}

fn answer(status: i32, response: CFOptionFlags) -> PortResult<Grant> {
    if status != 0 {
        return Err(format!(
            "cannot show the confirmation dialog (error {status}); \
             run `look-at-this allow` in your logged-in desktop session"
        ));
    }
    Ok(grant(response))
}

/// The hidden-action dialog's only way to allow is its Allow button, which
/// [`grant`] reads as `Full`.
fn hidden_action_answer(status: i32, response: CFOptionFlags) -> PortResult<bool> {
    if status != 0 {
        return Err(format!(
            "cannot show the dialog asking the user to allow acting on the parts of this app they \
             hide (error {status}), so nothing was done"
        ));
    }
    Ok(grant(response) == Grant::Full)
}

/// Only a click on one of the Allow buttons approves; a timeout comes back as
/// the Cancel response.
fn grant(response: CFOptionFlags) -> Grant {
    // The low two bits name the button; the others carry checkbox states.
    let button = response & 0b11;
    if button == kCFUserNotificationAlternateResponse {
        Grant::Full
    } else if button == kCFUserNotificationOtherResponse {
        Grant::ContentOnly
    } else {
        Grant::Declined
    }
}

/// The dialog's header and message. Always shows the bundle id itself, since
/// that is what the allowlist stores.
fn dialog_text(bundle_id: &str, app_name: Option<&str>) -> (String, String) {
    let effect = "AI agents using look-at-this will be able to see its windows and click and type in it. \
                  “Allow, content only” hides the window title, tabs and address bar from them.";
    match app_name {
        Some(name) => (
            format!("Allow AI agents to control “{name}”?"),
            format!("{effect}\n\nBundle id: {bundle_id}"),
        ),
        None => (
            "Allow AI agents to control an app that is not installed?".to_string(),
            format!("No installed app with this bundle id was found.\n\n{effect}\n\nBundle id: {bundle_id}"),
        ),
    }
}

/// The hidden-action dialog's header and message; the menus are named only
/// when allowing would open them. Always shows the bundle id, since the app
/// name alone could be anyone's.
fn hidden_action_text(app_name: &str, bundle_id: &str, menus: bool) -> (String, String) {
    let (hidden, effect) = match menus {
        true => (
            "You hide parts of this app from AI agents using look-at-this, such as its title bar, \
             tabs and address bar, or strips of its windows.",
            "If you allow it, agents can click, scroll and drag in those parts and use the app's menus \
             without seeing them, and the menus can show them window and page titles.",
        ),
        false => (
            "You hide strips of this app's windows from AI agents using look-at-this.",
            "If you allow it, agents can click, scroll and drag in those strips without seeing them.",
        ),
    };
    (
        format!("Allow AI agents to act on the hidden parts of “{app_name}”?"),
        format!(
            "{hidden}\n\n{effect}\n\nYour choice lasts until look-at-this restarts or you change \
             what you hide of this app.\n\nBundle id: {bundle_id}"
        ),
    )
}

/// The name Finder shows for the installed app with this bundle id.
fn installed_app_name(bundle_id: &str) -> Option<String> {
    let url = NSWorkspace::sharedWorkspace().URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))?;
    let path = url.path()?;
    Some(NSFileManager::defaultManager().displayNameAtPath(&path).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_allow_approves() {
        assert_eq!(answer(0, 1), Ok(Grant::Full));
        assert_eq!(answer(0, 2), Ok(Grant::ContentOnly));
        // A checkbox bit set still leaves the button in the low bits.
        assert_eq!(answer(0, 1 | 1 << 8), Ok(Grant::Full));
        assert_eq!(answer(0, 2 | 1 << 9), Ok(Grant::ContentOnly));
        // Don't Allow (the default button) and the timeout's Cancel.
        assert_eq!(answer(0, 0), Ok(Grant::Declined));
        assert_eq!(answer(0, 3), Ok(Grant::Declined));
        assert!(answer(-1, 1).is_err());
        assert!(answer(-1, 2).is_err());
    }

    #[test]
    fn the_dialog_always_shows_the_bundle_id() {
        let (header, message) = dialog_text("com.apple.TextEdit", Some("TextEdit"));
        assert!(header.contains("TextEdit"));
        assert!(message.contains("Bundle id: com.apple.TextEdit"));
        assert!(message.contains("“Allow, content only” hides the window title"));
        let (_, message) = dialog_text("local.unknown", None);
        assert!(message.contains("No installed app"));
        assert!(message.contains("Bundle id: local.unknown"));
    }

    #[test]
    fn the_hidden_action_dialog_names_the_app_and_shows_the_bundle_id() {
        for menus in [true, false] {
            let (header, message) = hidden_action_text("Safari", "com.apple.Safari", menus);
            assert_eq!(header, "Allow AI agents to act on the hidden parts of “Safari”?");
            assert!(message.ends_with("\n\nBundle id: com.apple.Safari"), "{message}");
            assert!(message.contains("until look-at-this restarts"), "{message}");
            assert_eq!(message.contains("menus"), menus, "menus are named only when allowing opens them: {message}");
        }
    }

    #[test]
    fn only_allow_approves_acting_on_hidden_parts() {
        assert_eq!(hidden_action_answer(0, 1), Ok(true));
        assert_eq!(hidden_action_answer(0, 1 | 1 << 8), Ok(true));
        // Don't Allow (the default button), the timeout's Cancel, and the
        // other button, which this dialog does not have.
        assert_eq!(hidden_action_answer(0, 0), Ok(false));
        assert_eq!(hidden_action_answer(0, 3), Ok(false));
        assert_eq!(hidden_action_answer(0, 2), Ok(false));
        assert!(hidden_action_answer(-1, 1).is_err());
    }
}
