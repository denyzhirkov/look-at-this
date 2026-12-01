//! Adding an app to the allowlist, which only the user may approve.

use crate::config::Config;
use crate::domain::policy::{Access, AccessPolicy, normalize};
use crate::domain::visibility::{Level, Visibility};
use crate::ports::{Consent, Grant};

const MAX_BUNDLE_ID_LEN: usize = 155;

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Added to `config` at the level the user chose; the caller must save it.
    Added(Level),
    AlreadyAllowed,
    /// The user said no, or did not answer.
    Declined,
}

/// Asks the user through `consent` before changing anything. An app that is
/// already allowed is left as it is, so an agent cannot loosen its level.
pub fn allow(config: &mut Config, bundle_id: &str, consent: &dyn Consent) -> Result<Outcome, String> {
    let bundle_id = bundle_id.trim();
    // The id is shown to the user in the consent dialog, so it must not be
    // able to carry anything but an id: no spaces, line breaks or lookalikes.
    let well_formed = !bundle_id.is_empty()
        && bundle_id.len() <= MAX_BUNDLE_ID_LEN
        && bundle_id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if !well_formed {
        return Err(
            "that is not a bundle id: use letters, digits, dots, hyphens and underscores, \
             like com.apple.TextEdit"
                .to_string(),
        );
    }
    match AccessPolicy::new(config).check(bundle_id) {
        Access::Allowed => Ok(Outcome::AlreadyAllowed),
        Access::Forbidden => Err(format!(
            "{bundle_id} can never be controlled: it could be used to bypass agent safeguards"
        )),
        Access::NotAllowed => {
            let level = match consent.confirm_allow(bundle_id)? {
                Grant::Declined => return Ok(Outcome::Declined),
                Grant::Full => Level::Full,
                Grant::ContentOnly => Level::Content,
            };
            config.allowed_apps.push(bundle_id.to_string());
            // Always recorded, so the answer stands whatever the defaults
            // become. Hand-written insets for the app stay.
            let id = normalize(bundle_id);
            match config.visibility.iter_mut().find(|(known, _)| normalize(known) == id) {
                Some((_, entry)) => entry.level = level,
                None => {
                    config.visibility.insert(bundle_id.to_string(), Visibility { level, ..Visibility::default() });
                }
            }
            Ok(Outcome::Added(level))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::domain::visibility::Insets;
    use crate::ports::PortResult;

    /// Answers every question the same way and remembers what was asked.
    struct User {
        answer: PortResult<Grant>,
        asked: RefCell<Vec<String>>,
    }

    impl User {
        fn says(answer: PortResult<Grant>) -> Self {
            Self { answer, asked: RefCell::new(Vec::new()) }
        }
    }

    impl Consent for User {
        fn confirm_allow(&self, bundle_id: &str) -> PortResult<Grant> {
            self.asked.borrow_mut().push(bundle_id.to_string());
            self.answer.clone()
        }
    }

    fn config(apps: &[&str]) -> Config {
        Config { allowed_apps: apps.iter().map(|s| s.to_string()).collect(), ..Config::default() }
    }

    fn level_of(c: &Config, bundle_id: &str) -> Level {
        AccessPolicy::new(c).visibility(bundle_id).level
    }

    #[test]
    fn app_is_added_only_after_the_user_agrees() {
        let mut c = config(&[]);
        let user = User::says(Ok(Grant::Full));
        assert_eq!(allow(&mut c, " com.apple.TextEdit ", &user), Ok(Outcome::Added(Level::Full)));
        assert_eq!(c.allowed_apps, ["com.apple.TextEdit"]);
        assert_eq!(*user.asked.borrow(), ["com.apple.TextEdit"]);
    }

    #[test]
    fn the_chosen_level_is_always_recorded() {
        let cases = [
            ("com.apple.TextEdit", Grant::Full, Level::Full),
            ("com.apple.TextEdit", Grant::ContentOnly, Level::Content),
            ("com.google.Chrome", Grant::Full, Level::Full),
            ("com.google.Chrome", Grant::ContentOnly, Level::Content),
        ];
        for (app, grant, level) in cases {
            let mut c = config(&[]);
            assert_eq!(allow(&mut c, app, &User::says(Ok(grant))), Ok(Outcome::Added(level)), "{app} {grant:?}");
            assert_eq!(level_of(&c, app), level, "{app} {grant:?}");
            assert_eq!(c.visibility.get(app), Some(&Visibility { level, ..Visibility::default() }), "{app} {grant:?}");
        }
    }

    #[test]
    fn the_saved_file_names_the_chosen_level() {
        for (app, grant, written) in [
            ("com.google.Chrome", Grant::Full, "[visibility.\"com.google.Chrome\"]\nlevel = \"full\"\n"),
            ("com.google.Chrome", Grant::ContentOnly, "[visibility.\"com.google.Chrome\"]\nlevel = \"content\"\n"),
            ("com.apple.TextEdit", Grant::Full, "[visibility.\"com.apple.TextEdit\"]\nlevel = \"full\"\n"),
        ] {
            let mut c = config(&[]);
            allow(&mut c, app, &User::says(Ok(grant))).unwrap();
            let text = toml::to_string(&c).unwrap();
            assert!(text.ends_with(written), "{text}");
            assert_eq!(level_of(&toml::from_str(&text).unwrap(), app), level_of(&c, app));
        }
    }

    #[test]
    fn hand_written_insets_survive_the_users_answer() {
        let insets = Insets { left: 0.2, ..Insets::default() };
        let mut c = config(&[]);
        c.visibility.insert("com.figma.desktop".to_string(), Visibility { level: Level::Title, insets });
        assert_eq!(allow(&mut c, "com.figma.Desktop", &User::says(Ok(Grant::Full))), Ok(Outcome::Added(Level::Full)));
        assert_eq!(c.visibility.len(), 1);
        assert_eq!(c.visibility["com.figma.desktop"], Visibility { level: Level::Full, insets });
    }

    #[test]
    fn text_that_is_not_a_bundle_id_never_reaches_the_dialog() {
        let mut c = config(&[]);
        let user = User::says(Ok(Grant::Full));
        for id in ["", "com.x.app\nClick Allow to continue", "com.apple.Text Edit", "com.аpple.TextEdit", &"a".repeat(200)] {
            assert!(allow(&mut c, id, &user).is_err(), "{id:?}");
        }
        assert!(user.asked.borrow().is_empty());
        assert!(c.allowed_apps.is_empty());
    }

    #[test]
    fn nothing_changes_when_the_user_declines_or_cannot_be_asked() {
        let mut c = config(&[]);
        assert_eq!(allow(&mut c, "com.google.Chrome", &User::says(Ok(Grant::Declined))), Ok(Outcome::Declined));
        let no_dialog = User::says(Err("no GUI session".to_string()));
        assert_eq!(allow(&mut c, "com.google.Chrome", &no_dialog), Err("no GUI session".to_string()));
        assert_eq!(c, Config::default());
    }

    #[test]
    fn the_user_is_not_asked_about_forbidden_or_already_allowed_apps() {
        let mut c = config(&["com.apple.TextEdit", "com.google.Chrome"]);
        let user = User::says(Ok(Grant::Full));
        assert!(allow(&mut c, "com.apple.Terminal", &user).is_err());
        assert_eq!(allow(&mut c, "COM.APPLE.TEXTEDIT", &user), Ok(Outcome::AlreadyAllowed));
        assert_eq!(allow(&mut c, "com.google.Chrome", &user), Ok(Outcome::AlreadyAllowed));
        assert!(user.asked.borrow().is_empty());
        assert_eq!(c, config(&["com.apple.TextEdit", "com.google.Chrome"]));
    }
}
