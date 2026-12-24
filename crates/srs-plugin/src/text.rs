//! What a plugin says to users, in their language.
//!
//! [`text!`](crate::text!) is the one way to pick: the text is written where it is said, in as
//! many languages as the plugin has, and which of them is taken when the user's language is not
//! among them is decided here, for all. The language is that of srs, [`Srs::language`].
//!
//! ```ignore
//! let lang = srs.language().unwrap_or_default();
//! ctx.log(text!(&lang, en = "{name} is ready", zh = "{name} 已就绪", ja = "{name} の準備ができました"));
//! ```
//!
//! Not everything that is logged is for users: what tells those who look for a fault how the
//! plugins and devices are connected stays in English, so that it is found when searched for.
//!
//! [`Srs::language`]: crate::srs::Srs::language

/// The text of `texts` for `lang`: the one in that language, else the English one, else the
/// first. `texts` are pairs of a language, such as `en`, and a text in it.
pub fn pick<T>(lang: &str, texts: impl IntoIterator<Item = (&'static str, T)>) -> T {
    let mut texts: Vec<(&str, T)> = texts.into_iter().collect();
    let wanted = lang.trim();
    let at = |lang: &str| texts.iter().position(|(have, _)| have.eq_ignore_ascii_case(lang));
    let at = at(wanted).or_else(|| at("en")).unwrap_or(0);
    texts.swap_remove(at).1
}

/// A text in the language `lang`, of those given: `text!(lang, en = "...", zh = "...")`. Each is
/// a format string as `format!` takes it, with the names of what is in scope in braces. See
/// [`pick`] for which one is taken when the language is not among them.
#[macro_export]
macro_rules! text {
    ($lang:expr, $($l:ident = $text:literal),+ $(,)?) => {
        $crate::text::pick($lang, [$((stringify!($l), format!($text))),+])
    };
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_text_is_that_of_the_language_or_else_the_english_one() {
        let name = "x";
        let said = |lang: &str| text!(lang, zh = "{name} 好", en = "{name} is fine");
        assert_eq!(said("zh"), "x 好");
        assert_eq!(said("ZH "), "x 好");
        assert_eq!(said("ja"), "x is fine");
        assert_eq!(said(""), "x is fine");
        // Without an English one, the first.
        assert_eq!(text!("en", ja = "はい", zh = "好"), "はい");
    }
}
