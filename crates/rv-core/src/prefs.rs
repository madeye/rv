use serde::{Deserialize, Serialize};

use crate::ScaleMode;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(default)]
    pub language: LanguagePref,
    #[serde(default)]
    pub theme: ThemePref,
    #[serde(default)]
    pub hide_screenshots: bool,
    #[serde(default = "default_menu_key")]
    pub menu_key: String,
    #[serde(default)]
    pub default_scale: ScaleMode,
    #[serde(default = "default_true")]
    pub pin_toolbar: bool,
}

fn default_menu_key() -> String {
    "f8".into()
}

fn default_true() -> bool {
    true
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            language: LanguagePref::System,
            theme: ThemePref::System,
            hide_screenshots: false,
            menu_key: default_menu_key(),
            default_scale: ScaleMode::Fit,
            pin_toolbar: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LanguagePref {
    #[default]
    System,
    English,
    Chinese,
}

impl LanguagePref {
    pub fn cycle(self) -> Self {
        match self {
            Self::System => Self::English,
            Self::English => Self::Chinese,
            Self::Chinese => Self::System,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_is_backward_compatible_and_persists() {
        let mut prefs: Preferences = serde_json::from_str(r#"{"theme":"Dark"}"#).unwrap();
        assert_eq!(prefs.language, LanguagePref::System);
        assert_eq!(prefs.theme, ThemePref::Dark);
        prefs.language = LanguagePref::Chinese;
        let saved: Preferences =
            serde_json::from_str(&serde_json::to_string(&prefs).unwrap()).unwrap();
        assert_eq!(saved.language, LanguagePref::Chinese);
    }
}
