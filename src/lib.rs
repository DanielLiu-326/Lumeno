#![feature(normalize_lexically)]
#![recursion_limit = "256"]

rust_i18n::i18n!("locales", fallback = "en");

pub mod backend;
pub mod cancel;
pub mod executor;
pub mod grade;
