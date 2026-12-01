//! How much of an allowed app's windows the agent may see.

use serde::{Deserialize, Serialize};

use crate::domain::policy::normalize;

/// Browsers show what the user is doing elsewhere in their titles, tabs and
/// address bars, so unless the user says otherwise the agent sees only the
/// page content.
const KNOWN_BROWSERS: &[&str] = &[
    "com.apple.safari",
    "com.apple.safaritechnologypreview",
    "com.google.chrome",
    "com.google.chrome.beta",
    "com.google.chrome.dev",
    "com.google.chrome.canary",
    "com.google.chrome.for.testing",
    "org.chromium.chromium",
    "org.mozilla.firefox",
    "org.mozilla.firefoxdeveloperedition",
    "org.mozilla.nightly",
    "com.microsoft.edgemac",
    "com.microsoft.edgemac.beta",
    "com.microsoft.edgemac.dev",
    "com.microsoft.edgemac.canary",
    "com.brave.browser",
    "com.brave.browser.beta",
    "com.brave.browser.nightly",
    "company.thebrowser.browser", // Arc
    "company.thebrowser.dia",
    "com.operasoftware.opera",
    "com.operasoftware.operagx",
    "com.vivaldi.vivaldi",
    "com.kagi.kagimacos",
    "app.zen-browser.zen",
    "com.duckduckgo.macos.browser",
];

/// What is hidden from the agent, ordered from least to most strict.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Everything the app shows.
    #[default]
    Full,
    /// Everything but the window title.
    Title,
    /// Only the content: no window title, tabs or address bar.
    Content,
}

impl Level {
    /// The name the config file uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Full => "full",
            Level::Title => "title",
            Level::Content => "content",
        }
    }
}

/// Fractions of the window frame hidden from each edge, for app chrome no
/// level knows about.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Insets {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

impl Insets {
    /// Something of the window must stay visible on both axes.
    pub fn validate(&self) -> Result<(), String> {
        for (edge, value) in [("left", self.left), ("top", self.top), ("right", self.right), ("bottom", self.bottom)] {
            if !(0.0..1.0).contains(&value) {
                return Err(format!("{edge} must be a fraction from 0 up to but not including 1, not {value}"));
            }
        }
        if self.left + self.right >= 1.0 {
            return Err("left + right must be less than 1".to_string());
        }
        if self.top + self.bottom >= 1.0 {
            return Err("top + bottom must be less than 1".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Visibility {
    pub level: Level,
    pub insets: Insets,
}

/// The level of an app the user has said nothing about.
pub fn default_level(bundle_id: &str) -> Level {
    if KNOWN_BROWSERS.contains(&normalize(bundle_id).as_str()) {
        Level::Content
    } else {
        Level::Full
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insets(left: f64, top: f64, right: f64, bottom: f64) -> Insets {
        Insets { left, top, right, bottom }
    }

    #[test]
    fn insets_leave_part_of_the_window_visible() {
        assert!(insets(0.0, 0.0, 0.0, 0.0).validate().is_ok());
        assert!(insets(0.2, 0.1, 0.79, 0.89).validate().is_ok());
        for bad in [
            insets(-0.1, 0.0, 0.0, 0.0),
            insets(0.0, 1.0, 0.0, 0.0),
            insets(0.0, 0.0, f64::NAN, 0.0),
            insets(0.0, 0.0, 0.0, f64::INFINITY),
            insets(0.5, 0.0, 0.5, 0.0),
            insets(0.0, 0.6, 0.0, 0.4),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn browsers_default_to_content_regardless_of_case() {
        assert_eq!(default_level("com.google.Chrome"), Level::Content);
        assert_eq!(default_level(" COM.APPLE.SAFARI "), Level::Content);
        assert_eq!(default_level("com.apple.TextEdit"), Level::Full);
    }

    #[test]
    fn levels_are_ordered_by_strictness() {
        assert!(Level::Full < Level::Title && Level::Title < Level::Content);
    }
}
