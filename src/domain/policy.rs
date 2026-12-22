//! Which applications the agent may see and control, how much of them, and
//! how the user wants that shown and paced.

use std::collections::HashMap;

use crate::config::Config;
use crate::domain::visibility::{self, Visibility};
use crate::ports::Pace;

/// Apps the agent must never control, even if the user allowlists them.
///
/// Terminals, editors with an integrated terminal and the agent's own host
/// would let the agent type commands that bypass its permission prompts.
/// System Settings would let it grant itself more access; password stores
/// hold secrets.
const FORBIDDEN_APPS: &[&str] = &[
    "com.apple.terminal",
    "com.googlecode.iterm2",
    "dev.warp.warp-stable",
    "com.mitchellh.ghostty",
    "net.kovidgoyal.kitty",
    "org.alacritty",
    "com.github.wez.wezterm",
    "co.zeit.hyper",
    "com.microsoft.vscode",
    "com.todesktop.230313mzl4w4u92", // Cursor
    "com.microsoft.vscodeinsiders",
    "com.exafunction.windsurf",
    "dev.zed.zed",
    "com.anthropic.claudefordesktop",
    "com.apple.scripteditor2",
    "com.apple.automator",
    "com.apple.shortcuts",
    "com.apple.systempreferences",
    "com.apple.securityagent",
    "com.apple.usernotificationcenter", // shows the dialog that approves `allow`
    "com.apple.keychainaccess",
    "com.apple.passwords",
    "com.1password.1password",
    "com.bitwarden.desktop",
];

/// Whole vendors whose apps all embed a terminal (JetBrains IDEs).
const FORBIDDEN_PREFIXES: &[&str] = &["com.jetbrains."];

#[derive(Debug, PartialEq, Eq)]
pub enum Access {
    Allowed,
    /// Not on the user's allowlist; the user can add it.
    NotAllowed,
    /// On the hard denylist; cannot be allowed.
    Forbidden,
}

pub struct AccessPolicy {
    allowed: Vec<String>,
    visibility: HashMap<String, Visibility>,
    activity_glow: bool,
    pace: Pace,
}

impl AccessPolicy {
    pub fn new(config: &Config) -> Self {
        Self {
            allowed: config.allowed_apps.iter().map(|id| normalize(id)).collect(),
            visibility: config.visibility.iter().map(|(id, v)| (normalize(id), *v)).collect(),
            activity_glow: config.activity_glow,
            pace: config.humanize,
        }
    }

    /// How fast the user wants real input delivered.
    pub fn pace(&self) -> Pace {
        self.pace
    }

    /// Whether the user wants what an agent may see of a window to glow
    /// while it is at work there.
    pub fn activity_glow(&self) -> bool {
        self.activity_glow
    }

    /// Bundle ids are compared case-insensitively, as macOS does.
    pub fn check(&self, bundle_id: &str) -> Access {
        let id = normalize(bundle_id);
        if FORBIDDEN_APPS.contains(&id.as_str()) || FORBIDDEN_PREFIXES.iter().any(|p| id.starts_with(p)) {
            Access::Forbidden
        } else if self.allowed.contains(&id) {
            Access::Allowed
        } else {
            Access::NotAllowed
        }
    }

    /// The user's entry for the app, else the default for its kind.
    pub fn visibility(&self, bundle_id: &str) -> Visibility {
        let id = normalize(bundle_id);
        self.visibility.get(&id).copied().unwrap_or(Visibility {
            level: visibility::default_level(&id),
            ..Visibility::default()
        })
    }
}

pub(crate) fn normalize(bundle_id: &str) -> String {
    bundle_id.trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::visibility::{Insets, Level};

    fn policy(ids: &[&str]) -> AccessPolicy {
        AccessPolicy::new(&Config { allowed_apps: ids.iter().map(|s| s.to_string()).collect(), ..Config::default() })
    }

    fn with_visibility(entries: &[(&str, Visibility)]) -> AccessPolicy {
        AccessPolicy::new(&Config {
            visibility: entries.iter().map(|(id, v)| (id.to_string(), *v)).collect(),
            ..Config::default()
        })
    }

    #[test]
    fn allowlisted_app_is_allowed_regardless_of_case() {
        let p = policy(&["com.apple.TextEdit"]);
        assert_eq!(p.check("com.apple.TextEdit"), Access::Allowed);
        assert_eq!(p.check("COM.APPLE.TEXTEDIT"), Access::Allowed);
    }

    #[test]
    fn unlisted_app_is_not_allowed() {
        let p = policy(&["com.apple.TextEdit"]);
        assert_eq!(p.check("com.apple.Notes"), Access::NotAllowed);
        assert_eq!(policy(&[]).check("com.apple.TextEdit"), Access::NotAllowed);
    }

    #[test]
    fn forbidden_app_stays_forbidden_even_when_allowlisted() {
        let p = policy(&["com.apple.Terminal", "com.apple.systempreferences"]);
        assert_eq!(p.check("com.apple.Terminal"), Access::Forbidden);
        assert_eq!(p.check("com.apple.SystemPreferences"), Access::Forbidden);
        assert_eq!(policy(&[]).check("com.googlecode.iterm2"), Access::Forbidden);
        assert_eq!(policy(&[]).check("com.jetbrains.intellij"), Access::Forbidden);
    }

    #[test]
    fn explicit_visibility_entry_wins_regardless_of_case() {
        let figma = Visibility { level: Level::Title, insets: Insets { top: 0.1, ..Insets::default() } };
        let p = with_visibility(&[("com.figma.Desktop", figma)]);
        assert_eq!(p.visibility("COM.FIGMA.DESKTOP "), figma);
    }

    #[test]
    fn browsers_show_only_content_unless_the_user_says_full() {
        assert_eq!(policy(&[]).visibility("com.google.Chrome").level, Level::Content);
        let p = with_visibility(&[("com.google.chrome", Visibility::default())]);
        assert_eq!(p.visibility("com.google.Chrome"), Visibility::default());
    }

    #[test]
    fn other_apps_are_fully_visible_by_default() {
        assert_eq!(policy(&["com.apple.TextEdit"]).visibility("com.apple.TextEdit"), Visibility::default());
    }
}
