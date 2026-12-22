//! 轻量零依赖国际化底座（线程安全、零分配、无锁读取）。
//!
//! 语言偏好支持 `"system"`（跟随 Windows 系统区域）、`"zh-CN"` 与 `"en-US"`。
//! 未明确指定时，`"system"` 下以 `"zh"` 开头的区域标签或空/`None` 回落简体中文，
//! 其余明确非中文区域落到英文。

use std::sync::atomic::{AtomicU8, Ordering};

const LOCALE_ZH_CN: u8 = 0;
const LOCALE_EN_US: u8 = 1;

static ACTIVE_LOCALE: AtomicU8 = AtomicU8::new(LOCALE_ZH_CN);

/// 当前生效的界面语言。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiLocale {
    ZhCn,
    EnUs,
}

impl UiLocale {
    fn from_u8(raw: u8) -> Self {
        match raw {
            LOCALE_EN_US => Self::EnUs,
            _ => Self::ZhCn,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::ZhCn => LOCALE_ZH_CN,
            Self::EnUs => LOCALE_EN_US,
        }
    }
}

/// 根据偏好值与可选系统区域标签（BCP 47）解析最终生效的界面语言。
pub fn resolve_locale(pref: &str, system_tag: Option<&str>) -> UiLocale {
    match pref.trim().to_ascii_lowercase().as_str() {
        "zh-cn" => UiLocale::ZhCn,
        "en-us" => UiLocale::EnUs,
        _ => {
            let Some(tag) = system_tag.map(str::trim).filter(|s| !s.is_empty()) else {
                return UiLocale::ZhCn;
            };
            if tag.to_ascii_lowercase().starts_with("zh") {
                UiLocale::ZhCn
            } else {
                UiLocale::EnUs
            }
        }
    }
}

/// 应用偏好语言设置（当偏好为 `"system"` 或非法值时自动探测系统区域）。
pub fn set_language_pref(pref: &str) {
    let sys_tag = kitemail_mail_core::system_locale_tag();
    let locale = resolve_locale(pref, sys_tag.as_deref());
    ACTIVE_LOCALE.store(locale.as_u8(), Ordering::Relaxed);
}

/// 返回当前生效的界面语言。
pub fn current_locale() -> UiLocale {
    UiLocale::from_u8(ACTIVE_LOCALE.load(Ordering::Relaxed))
}

/// 按当前生效语言返回对应的静态文案。
#[inline]
pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    match current_locale() {
        UiLocale::ZhCn => zh,
        UiLocale::EnUs => en,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_locale_handles_explicit_prefs_and_system_tags() {
        // 显式偏好优先于系统区域。
        assert_eq!(resolve_locale("zh-CN", Some("en-GB")), UiLocale::ZhCn);
        assert_eq!(resolve_locale(" zh-cn ", Some("ja-JP")), UiLocale::ZhCn);
        assert_eq!(resolve_locale("en-US", Some("zh-Hans-CN")), UiLocale::EnUs);
        assert_eq!(resolve_locale(" EN-US ", Some("zh-TW")), UiLocale::EnUs);

        // 跟随系统：中文变体保持简体中文。
        assert_eq!(resolve_locale("system", Some("zh-Hans-CN")), UiLocale::ZhCn);
        assert_eq!(resolve_locale("system", Some("zh-TW")), UiLocale::ZhCn);
        assert_eq!(resolve_locale("system", Some("  ZH-HK  ")), UiLocale::ZhCn);

        // 跟随系统：明确非中文区域落到英文。
        assert_eq!(resolve_locale("system", Some("en-GB")), UiLocale::EnUs);
        assert_eq!(resolve_locale("system", Some("ja-JP")), UiLocale::EnUs);

        // 空值 / None 默认回落简体中文（保护现有中文用户默认体验）。
        assert_eq!(resolve_locale("system", None), UiLocale::ZhCn);
        assert_eq!(resolve_locale("system", Some("")), UiLocale::ZhCn);
        assert_eq!(resolve_locale("system", Some("   ")), UiLocale::ZhCn);

        // 非法偏好回退到系统区域探测。
        assert_eq!(resolve_locale("invalid", Some("en-GB")), UiLocale::EnUs);
        assert_eq!(resolve_locale("invalid", None), UiLocale::ZhCn);
    }

    #[test]
    fn dynamic_switch_updates_current_locale_and_tr() {
        let prev = current_locale();

        set_language_pref("en-US");
        assert_eq!(current_locale(), UiLocale::EnUs);
        assert_eq!(tr("中文", "English"), "English");

        set_language_pref("zh-CN");
        assert_eq!(current_locale(), UiLocale::ZhCn);
        assert_eq!(tr("中文", "English"), "中文");

        // 恢复测试前状态，避免影响同进程其它测试。
        ACTIVE_LOCALE.store(prev.as_u8(), Ordering::Relaxed);
    }
}
