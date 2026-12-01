//! Health report: is the server able to see and act, and on what.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use crate::config::Config;
use crate::domain::policy::{Access, AccessPolicy};
use crate::domain::visibility::{Level, Visibility};
use crate::ports::Permissions;

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub config_path: String,
    pub allowed_apps: Vec<String>,
    /// Allowed apps the agent sees only part of: the level, and the fraction
    /// of the window hidden from each edge.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub visibility: BTreeMap<String, String>,
    /// True while the user's emergency stop blocks all agent input.
    pub input_paused: bool,
    /// What the user has to fix, in plain words. Empty when ready.
    pub problems: Vec<String>,
}

pub fn report(
    permissions: &dyn Permissions,
    config_path: &Path,
    config: Result<Config, String>,
    input_paused: bool,
) -> DoctorReport {
    let screen_recording = permissions.screen_recording();
    let accessibility = permissions.accessibility();
    let mut problems = Vec::new();

    if !screen_recording {
        problems.push(permission_problem("Screen & System Audio Recording"));
    }
    if !accessibility {
        problems.push(permission_problem("Accessibility"));
    }

    if input_paused {
        problems.push(
            "The user has paused agent input with the emergency stop (ctrl+option+cmd+escape). \
             Clicks and typing are refused until the user presses it again."
                .to_string(),
        );
    }

    let mut allowed_apps = Vec::new();
    let mut visibility = BTreeMap::new();
    match config {
        Err(error) => problems.push(format!("Config is unreadable: {error}")),
        Ok(config) => {
            let policy = AccessPolicy::new(&config);
            for app in config.allowed_apps.iter() {
                match policy.check(app) {
                    Access::Forbidden => problems.push(format!(
                        "{app} is in the allowlist but can never be controlled; it is ignored."
                    )),
                    _ => {
                        if let Some(partial) = describe(policy.visibility(app)) {
                            visibility.insert(app.clone(), partial);
                        }
                        allowed_apps.push(app.clone());
                    }
                }
            }
            if allowed_apps.is_empty() {
                problems.push(
                    "No apps are allowed. The user must run `look-at-this allow <bundle-id>`."
                        .to_string(),
                );
            }
        }
    }

    DoctorReport {
        screen_recording,
        accessibility,
        config_path: config_path.display().to_string(),
        allowed_apps,
        visibility,
        input_paused,
        problems,
    }
}

/// Like `title, left 0.2`; nothing for an app the agent sees fully.
fn describe(visibility: Visibility) -> Option<String> {
    let insets = visibility.insets;
    let mut parts: Vec<String> = Vec::new();
    if visibility.level != Level::Full {
        parts.push(visibility.level.as_str().to_string());
    }
    for (edge, value) in [("left", insets.left), ("top", insets.top), ("right", insets.right), ("bottom", insets.bottom)] {
        if value != 0.0 {
            parts.push(format!("{edge} {value}"));
        }
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn permission_problem(pane: &str) -> String {
    format!(
        "{pane} permission is missing. macOS grants it to the app that launched this server \
         (the terminal or agent host): System Settings → Privacy & Security → {pane}, \
         then restart that app."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::visibility::Insets;

    struct Fake {
        screen_recording: bool,
        accessibility: bool,
    }

    impl Permissions for Fake {
        fn screen_recording(&self) -> bool {
            self.screen_recording
        }
        fn accessibility(&self) -> bool {
            self.accessibility
        }
    }

    fn config(apps: &[&str]) -> Result<Config, String> {
        Ok(Config {
            allowed_apps: apps.iter().map(|s| s.to_string()).collect(),
            ..Config::default()
        })
    }

    #[test]
    fn ready_setup_has_no_problems() {
        let perms = Fake { screen_recording: true, accessibility: true };
        let r = report(&perms, Path::new("/c.toml"), config(&["com.apple.TextEdit"]), false);
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        assert_eq!(r.allowed_apps, ["com.apple.TextEdit"]);
        assert!(r.visibility.is_empty());
    }

    #[test]
    fn apps_the_agent_sees_only_partly_are_listed() {
        let perms = Fake { screen_recording: true, accessibility: true };
        let mut c = config(&["com.google.Chrome", "com.figma.Desktop", "com.apple.TextEdit"]).unwrap();
        let insets = Insets { left: 0.2, ..Insets::default() };
        c.visibility.insert("com.figma.Desktop".to_string(), Visibility { level: Level::Full, insets });
        let r = report(&perms, Path::new("/c.toml"), Ok(c), false);
        assert_eq!(
            r.visibility,
            BTreeMap::from([
                ("com.google.Chrome".to_string(), "content".to_string()),
                ("com.figma.Desktop".to_string(), "left 0.2".to_string()),
            ])
        );
    }

    #[test]
    fn every_gap_is_reported() {
        let perms = Fake { screen_recording: false, accessibility: false };
        let r = report(&perms, Path::new("/c.toml"), config(&["com.apple.Terminal"]), false);
        // Two permissions, one forbidden entry, and nothing usable left.
        assert_eq!(r.problems.len(), 4, "{:?}", r.problems);
        assert!(r.allowed_apps.is_empty());
    }

    #[test]
    fn broken_config_is_a_problem_not_a_crash() {
        let perms = Fake { screen_recording: true, accessibility: true };
        let r = report(&perms, Path::new("/c.toml"), Err("bad toml".to_string()), true);
        // The unreadable config and the emergency stop.
        assert_eq!(r.problems.len(), 2);
        assert!(r.input_paused);
        assert!(r.problems.iter().any(|p| p.contains("bad toml")));
    }
}
