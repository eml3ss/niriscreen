//! Two-language UI (Russian / English).
//!
//! Strings live next to their use as `tr!("рус", "eng")` pairs, so there is no key table to
//! keep in sync. `trf!` is the `format!` flavour. The language comes from `language` in
//! config.toml (`auto` follows `LC_ALL` / `LC_MESSAGES` / `LANG`) and can be switched at
//! runtime, so the resident tray follows a change made in the settings window.

use std::sync::atomic::{AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Auto,
    Ru,
    En,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Ru,
    En,
}

/// 0 = not set yet, 1 = Ru, 2 = En.
static LANG: AtomicU8 = AtomicU8::new(0);

impl Language {
    pub fn resolve(self) -> Lang {
        match self {
            Language::Ru => Lang::Ru,
            Language::En => Lang::En,
            Language::Auto => {
                let env = ["LC_ALL", "LC_MESSAGES", "LANG"]
                    .iter()
                    .filter_map(|k| std::env::var(k).ok())
                    .find(|v| !v.is_empty())
                    .unwrap_or_default();
                if env.starts_with("ru") { Lang::Ru } else { Lang::En }
            }
        }
    }
}

/// Sets the process language.
pub fn init(setting: Language) {
    let v = match setting.resolve() {
        Lang::Ru => 1,
        Lang::En => 2,
    };
    LANG.store(v, Ordering::Relaxed);
}

pub fn lang() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        1 => Lang::Ru,
        2 => Lang::En,
        _ => {
            init(Language::Auto);
            lang()
        }
    }
}

#[macro_export]
macro_rules! tr {
    ($ru:expr, $en:expr $(,)?) => {
        match $crate::i18n::lang() {
            $crate::i18n::Lang::Ru => $ru,
            $crate::i18n::Lang::En => $en,
        }
    };
}

#[macro_export]
macro_rules! trf {
    ($ru:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        match $crate::i18n::lang() {
            $crate::i18n::Lang::Ru => format!($ru $(, $arg)*),
            $crate::i18n::Lang::En => format!($en $(, $arg)*),
        }
    };
}
