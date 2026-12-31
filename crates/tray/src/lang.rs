//! The language of the tray. The texts are in `strings/*.ftl`, and the i18n of elwindui reads them.
//!
//! In a `view!`, `t!("key")` is that of elwindui. Everywhere else it is `msg!("key", name: value)`.
use server::config::Language;
use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
};

const JA: &str = include_str!("../strings/ja.ftl");
const EN: &str = include_str!("../strings/en.ftl");

static ENGLISH: AtomicBool = AtomicBool::new(false);
thread_local! {
    /// The i18n of elwindui has its texts per thread.
    static READY: Cell<bool> = const { Cell::new(false) };
}

/// Has to come before the first `t!`, on the thread of the screen.
pub fn start(language: Language) {
    let english = match language {
        Language::Ja => false,
        Language::En => true,
        Language::Auto => !sys_locale::get_locale().is_some_and(|l| l.to_lowercase().starts_with("ja")),
    };
    ENGLISH.store(english, Ordering::Relaxed);
    load(english);
}
fn load(english: bool) {
    let (text, name) = if english { (EN, "en") } else { (JA, "ja") };
    elwindui::i18n::init(text, name);
    READY.set(true);
}

/// The text for `msg!`.
pub fn text(key: &str, args: &[(&str, String)]) -> String {
    if !READY.get() {
        load(ENGLISH.load(Ordering::Relaxed));
    }
    let args: Vec<_> = args.iter().map(|(n, v)| (*n, elwindui::i18n::FluentValue::from(v.as_str()))).collect();
    // Fluent puts marks for the direction of the text around values. Menus of the system may show them.
    elwindui::i18n::t(key, &args).replace(['\u{2068}', '\u{2069}'], "")
}

macro_rules! msg {
    ($key:literal $(, $name:ident: $value:expr)* $(,)?) => {
        $crate::lang::text($key, &[$((stringify!($name), $value.to_string())),*])
    };
}
pub(crate) use msg;

/// The help: a title after `# `, and its text up to the next one.
pub fn help() -> Vec<(String, String)> {
    let all = if ENGLISH.load(Ordering::Relaxed) { include_str!("../strings/help.en.md") } else { include_str!("../strings/help.ja.md") };
    parts(all)
}
fn parts(all: &str) -> Vec<(String, String)> {
    all.split("# ").filter_map(|p| p.split_once('\n')).map(|(title, text)| (title.trim().to_string(), text.trim().to_string())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    /// The keys, and the names of the values in each.
    fn messages(ftl: &str) -> BTreeMap<&str, BTreeSet<&str>> {
        ftl.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once(" = ")).map(|(k, v)| (k, v.split("{ $").skip(1).filter_map(|p| p.split_once(" }")).map(|p| p.0).collect())).collect()
    }

    #[test]
    fn every_text_is_there_in_both_languages() {
        let (ja, en) = (messages(JA), messages(EN));
        assert!(ja.keys().eq(en.keys()), "{:?}", ja.keys().collect::<BTreeSet<_>>().symmetric_difference(&en.keys().collect()).collect::<Vec<_>>());
        for (key, names) in &ja {
            // English names the month.
            assert!(*key == "day" || *names == en[key], "{key}");
        }
        let mut used = BTreeSet::new();
        for source in [include_str!("main.rs"), include_str!("phone.rs"), include_str!("service.rs")] {
            for start in ["t!(\"", "msg!(\""] {
                used.extend(source.split(start).skip(1).filter_map(|p| p.split_once('"')).map(|p| p.0).filter(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')));
            }
        }
        // Whatever is missing would end the program when it is shown.
        assert_eq!(used, ja.keys().copied().collect());
    }

    #[test]
    fn values_go_into_the_text_of_the_language() {
        assert_eq!(msg!("connected-list", count: 2, sites: "a"), "接続中: 2件 (a)");
        load(true);
        assert_eq!(msg!("connected-list", count: 2, sites: "a"), "Connected: 2 (a)");
        let titles = |all| parts(all).len();
        assert!(titles(include_str!("../strings/help.ja.md")) == titles(include_str!("../strings/help.en.md")) && titles(include_str!("../strings/help.ja.md")) > 4);
    }
}
