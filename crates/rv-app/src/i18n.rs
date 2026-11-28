use gpui::{App, Global, SharedString};
use rv_core::{
    EncryptionMode, LanguagePref, QualityPreset, ScaleMode, ServerAddressError, ThemePref,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    English,
    Chinese,
}

impl Global for Language {}

impl Language {
    pub fn resolve(pref: LanguagePref) -> Self {
        match pref {
            LanguagePref::English => Self::English,
            LanguagePref::Chinese => Self::Chinese,
            LanguagePref::System => sys_locale::get_locale()
                .as_deref()
                .map_or(Self::English, Self::from_locale),
        }
    }

    fn from_locale(locale: &str) -> Self {
        match locale.split(['-', '_']).next() {
            Some(language) if language.eq_ignore_ascii_case("zh") => Self::Chinese,
            _ => Self::English,
        }
    }

    pub fn current(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }

    pub fn apply(self, cx: &mut App) {
        gpui_component::set_locale(self.text("en", "zh-CN"));
        cx.set_global(self);
    }

    pub fn text<T>(self, en: T, zh: T) -> T {
        match self {
            Self::English => en,
            Self::Chinese => zh,
        }
    }

    pub fn placeholders(self) -> [&'static str; 5] {
        [
            self.text("Search connections…", "搜索连接…"),
            self.text("Office Mac", "办公室的 Mac"),
            self.text("Mac login name (optional)", "Mac 登录用户名（可选）"),
            self.text("Password (optional)", "密码（可选）"),
            self.text("work, lab, home", "工作, 实验室, 家庭"),
        ]
    }

    pub fn server_error(error: ServerAddressError) -> Message {
        let zh = match error {
            ServerAddressError::MissingHost => "请输入 VNC 服务器主机名",
            ServerAddressError::InvalidIpv6 => "IPv6 地址无效",
            ServerAddressError::InvalidPort => {
                "端口必须是 0 到 65535 的数字（或小于 100 的显示编号）"
            }
        };
        Message::new(error.to_string(), zh)
    }

    pub fn preference(self, pref: LanguagePref) -> &'static str {
        match pref {
            LanguagePref::System => self.text("System", "跟随系统"),
            LanguagePref::English => "English",
            LanguagePref::Chinese => "简体中文",
        }
    }

    pub fn theme(self, theme: ThemePref) -> &'static str {
        match theme {
            ThemePref::System => self.text(theme.label(), "跟随系统"),
            ThemePref::Light => self.text(theme.label(), "浅色"),
            ThemePref::Dark => self.text(theme.label(), "深色"),
        }
    }

    pub fn scale(self, scale: ScaleMode) -> &'static str {
        match scale {
            ScaleMode::Fit => self.text(scale.label(), "适应窗口"),
            ScaleMode::Actual => scale.label(),
            ScaleMode::Stretch => self.text(scale.label(), "拉伸"),
        }
    }

    pub fn encryption(self, mode: EncryptionMode) -> &'static str {
        match mode {
            EncryptionMode::LetServerChoose => self.text(mode.label(), "由服务器决定"),
            EncryptionMode::PreferOn => self.text(mode.label(), "优先启用"),
            EncryptionMode::Always => self.text(mode.label(), "始终启用"),
            EncryptionMode::Off => self.text(mode.label(), "关闭"),
        }
    }

    pub fn quality(self, quality: QualityPreset) -> &'static str {
        match quality {
            QualityPreset::Auto => self.text(quality.label(), "自动"),
            QualityPreset::Best => self.text(quality.label(), "最佳画质"),
            QualityPreset::Fast => self.text(quality.label(), "快速"),
        }
    }
}

/// Retains both strings for status messages that survive a language change.
pub struct Message {
    en: SharedString,
    zh: SharedString,
}

impl Message {
    pub fn new(en: impl Into<SharedString>, zh: impl Into<SharedString>) -> Self {
        Self {
            en: en.into(),
            zh: zh.into(),
        }
    }

    pub fn neutral(text: impl Into<SharedString>) -> Self {
        let text = text.into();
        Self::new(text.clone(), text)
    }

    pub fn get(&self, lang: Language) -> SharedString {
        lang.text(&self.en, &self.zh).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::Language;

    #[test]
    fn resolves_chinese_locales_and_falls_back_to_english() {
        assert_eq!(Language::from_locale("zh-CN"), Language::Chinese);
        assert_eq!(Language::from_locale("zh_Hant_TW"), Language::Chinese);
        assert_eq!(Language::from_locale("en-US"), Language::English);
        assert_eq!(Language::from_locale("fr-FR"), Language::English);
    }
}
