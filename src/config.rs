//! User configuration. The only module that reads the environment.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

use serde::{Deserialize, Serialize};

use crate::domain::visibility::{Insets, Level, Visibility};
use crate::ports::Pace;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Bundle ids of the apps the agent may see and control.
    #[serde(default)]
    pub allowed_apps: Vec<String>,
    /// Whether what an agent may see of a window glows while it looks at or
    /// controls it. On unless the user turns it off, so it is written only then.
    #[serde(default = "on", skip_serializing_if = "is_on")]
    pub activity_glow: bool,
    /// Whether real typing and pointer moves go at a person's speed. They do
    /// unless the user says otherwise, so it is written only then.
    #[serde(default, skip_serializing_if = "is_natural")]
    pub humanize: Pace,
    /// How much of an app the agent sees, by bundle id; unlisted apps get
    /// their default. An entry for an app that is not allowed does nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", with = "visibility_table")]
    pub visibility: BTreeMap<String, Visibility>,
}

impl Default for Config {
    fn default() -> Self {
        Self { allowed_apps: Vec::new(), activity_glow: on(), humanize: Pace::Natural, visibility: BTreeMap::new() }
    }
}

fn on() -> bool {
    true
}

fn is_on(value: &bool) -> bool {
    *value
}

fn is_natural(pace: &Pace) -> bool {
    *pace == Pace::Natural
}

/// The `[visibility."<bundle id>"]` tables: a flat entry per app. The level
/// is always written back, so a saved choice never depends on which apps the
/// code treats as browsers; insets only when set.
mod visibility_table {
    use super::*;
    use crate::domain::policy::normalize;
    use crate::domain::visibility;
    use serde::de::Error as _;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Entry {
        /// Missing means the app's default, not full.
        level: Option<Level>,
        #[serde(default, skip_serializing_if = "is_default")]
        left: f64,
        #[serde(default, skip_serializing_if = "is_default")]
        top: f64,
        #[serde(default, skip_serializing_if = "is_default")]
        right: f64,
        #[serde(default, skip_serializing_if = "is_default")]
        bottom: f64,
    }

    fn is_default<T: Default + PartialEq>(value: &T) -> bool {
        *value == T::default()
    }

    pub fn serialize<S: Serializer>(table: &BTreeMap<String, Visibility>, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let entries: BTreeMap<&String, Entry> = table
            .iter()
            .map(|(id, v)| {
                let Insets { left, top, right, bottom } = v.insets;
                (id, Entry { level: Some(v.level), left, top, right, bottom })
            })
            .collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<BTreeMap<String, Visibility>, D::Error> {
        // Entries are read one by one so that every error names the app.
        let entries = BTreeMap::<String, toml::Value>::deserialize(deserializer)?;
        let mut table = BTreeMap::new();
        for (id, entry) in entries {
            let Entry { level, left, top, right, bottom } =
                Entry::deserialize(entry).map_err(|e| D::Error::custom(format!("visibility of {id}: {}", e.message())))?;
            let insets = Insets { left, top, right, bottom };
            insets.validate().map_err(|e| D::Error::custom(format!("visibility of {id}: {e}")))?;
            // Ids match case-insensitively, so two spellings would be ambiguous.
            if let Some(known) = table.keys().find(|known: &&String| normalize(known) == normalize(&id)) {
                return Err(D::Error::custom(format!("visibility lists {known} and {id}, which are the same app")));
            }
            let level = level.unwrap_or_else(|| visibility::default_level(&id));
            table.insert(id, Visibility { level, insets });
        }
        Ok(table)
    }
}

pub fn default_path() -> Result<PathBuf> {
    let home = env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/look-at-this/config.toml"))
}

/// A missing file is an empty config; a malformed one is an error.
pub fn load(path: &Path) -> Result<Config> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(toml::from_str(&text)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error.into()),
    }
}

pub fn save(path: &Path, config: &Config) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, toml::to_string(config)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        env::temp_dir().join(format!("look-at-this-{}-{name}/config.toml", std::process::id()))
    }

    #[test]
    fn missing_file_is_empty_config() {
        assert_eq!(load(&temp_path("missing")).unwrap(), Config::default());
    }

    #[test]
    fn saved_config_loads_back() {
        let path = temp_path("roundtrip");
        let config = Config { allowed_apps: vec!["com.apple.TextEdit".to_string()], ..Config::default() };
        save(&path, &config).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "allowed_apps = [\"com.apple.TextEdit\"]\n");
        assert_eq!(load(&path).unwrap(), config);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_glow_is_on_unless_turned_off_and_written_only_then() {
        assert!(toml::from_str::<Config>("allowed_apps = []").unwrap().activity_glow);
        let off: Config = toml::from_str("activity_glow = false").unwrap();
        assert!(!off.activity_glow);
        assert_eq!(toml::to_string(&off).unwrap(), "allowed_apps = []\nactivity_glow = false\n");
        assert_eq!(toml::from_str::<Config>(&toml::to_string(&off).unwrap()).unwrap(), off);
    }

    #[test]
    fn humanize_is_natural_unless_set_and_written_only_then() {
        assert_eq!(toml::from_str::<Config>("allowed_apps = []").unwrap().humanize, Pace::Natural);
        for (text, pace) in [("off", Pace::Off), ("natural", Pace::Natural), ("slow", Pace::Slow)] {
            assert_eq!(toml::from_str::<Config>(&format!("humanize = \"{text}\"")).unwrap().humanize, pace);
        }
        assert!(toml::from_str::<Config>("humanize = \"fast\"").is_err());
        assert!(toml::from_str::<Config>("humanize = true").is_err());
        let slow = Config { humanize: Pace::Slow, ..Config::default() };
        assert_eq!(toml::to_string(&slow).unwrap(), "allowed_apps = []\nhumanize = \"slow\"\n");
        let off = Config { humanize: Pace::Off, ..Config::default() };
        assert_eq!(toml::to_string(&off).unwrap(), "allowed_apps = []\nhumanize = \"off\"\n");
        assert_eq!(toml::to_string(&Config::default()).unwrap(), "allowed_apps = []\n");
    }

    #[test]
    fn visibility_table_loads_back() {
        let path = temp_path("visibility");
        let figma = Visibility { level: Level::Title, insets: Insets { left: 0.2, ..Insets::default() } };
        let config = Config {
            allowed_apps: vec!["com.figma.Desktop".to_string(), "com.google.Chrome".to_string()],
            visibility: BTreeMap::from([
                ("com.figma.Desktop".to_string(), figma),
                ("com.google.Chrome".to_string(), Visibility::default()),
            ]),
            ..Config::default()
        };
        save(&path, &config).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "allowed_apps = [\"com.figma.Desktop\", \"com.google.Chrome\"]\n\n\
             [visibility.\"com.figma.Desktop\"]\nlevel = \"title\"\nleft = 0.2\n\n\
             [visibility.\"com.google.Chrome\"]\nlevel = \"full\"\n"
        );
        assert_eq!(load(&path).unwrap(), config);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_entry_without_a_level_keeps_the_apps_default() {
        let text = "[visibility.\"com.google.Chrome\"]\ntop = 0.05\n[visibility.\"com.figma.Desktop\"]\ntop = 0.05\n";
        let config = toml::from_str::<Config>(text).unwrap();
        assert_eq!(config.visibility["com.google.Chrome"].level, Level::Content);
        assert_eq!(config.visibility["com.figma.Desktop"].level, Level::Full);
        // Saving pins the level it resolved to.
        assert!(toml::to_string(&config).unwrap().contains("[visibility.\"com.google.Chrome\"]\nlevel = \"content\"\ntop = 0.05\n"));
    }

    #[test]
    fn malformed_or_unknown_keys_fail_loud() {
        let path = temp_path("malformed");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "alowed_apps = []").unwrap();
        assert!(load(&path).is_err());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn bad_visibility_entries_fail_loud_naming_the_app() {
        for entry in [
            "levle = \"title\"",
            "level = \"hidden\"",
            "left = 1.0",
            "top = -0.1",
            "right = nan",
            "left = 0.5\nright = 0.5",
            "top = 0.7\nbottom = 0.3",
        ] {
            let text = format!("allowed_apps = []\n[visibility.\"com.figma.Desktop\"]\n{entry}\n");
            let error = toml::from_str::<Config>(&text).unwrap_err().to_string();
            assert!(error.contains("com.figma.Desktop"), "{entry}: {error}");
        }
    }

    #[test]
    fn the_same_app_listed_twice_fails_loud() {
        let text = "[visibility.\"com.figma.Desktop\"]\n[visibility.\"COM.FIGMA.DESKTOP\"]\n";
        let error = toml::from_str::<Config>(text).unwrap_err().to_string();
        assert!(error.contains("COM.FIGMA.DESKTOP and com.figma.Desktop"), "{error}");
    }
}
