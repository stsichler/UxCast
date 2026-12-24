//! The texts in the user's language: gettext files (`po/`), built into the
//! program. Messages of `uxcast` itself are in English.
//!
//! A new language: copy `po/uxcast-gui.pot`, translate it, add it to
//! [`LANGUAGES`] and to `data/io.github.stsichler.UxCast.desktop`.

use std::collections::HashMap;
use std::sync::OnceLock;

use gtk::glib;

macro_rules! languages {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../po/", $name, ".po")))),*]
    };
}

const LANGUAGES: &[(&str, &str)] = languages![
    "de", "es", "fr", "it", "ja", "nl", "pl", "pt_BR", "ru", "tr", "uk", "zh_CN",
];

type Texts = HashMap<String, String>;

/// `text` in the user's language; as it is if there is no translation.
pub fn tr(text: &'static str) -> &'static str {
    static TEXTS: OnceLock<Texts> = OnceLock::new();
    let texts = TEXTS.get_or_init(|| {
        let wanted = glib::language_names();
        let file = choose(wanted.iter().map(|name| name.as_str()));
        file.map(parse).unwrap_or_default()
    });
    texts.get(text).map_or(text, String::as_str)
}

/// Like [`tr`], with values for the `{names}` in the text.
pub fn tr_with(text: &'static str, values: &[(&str, &str)]) -> String {
    fill(tr(text), values)
}

fn fill(text: &str, values: &[(&str, &str)]) -> String {
    let mut parts = text.split('{');
    let mut result = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let (name, rest) = part.split_once('}').unwrap_or((part, ""));
        let value = values.iter().find(|(n, _)| *n == name);
        result += value.map_or(name, |(_, value)| value);
        result += rest;
    }
    result
}

/// The file for the first of the wanted languages that there is; English
/// needs none.
fn choose<'a>(wanted: impl Iterator<Item = &'a str>) -> Option<&'static str> {
    for name in wanted {
        let name = match name {
            "C" | "en" => return None,
            // Closer than English
            "pt" => "pt_BR",
            name => name,
        };
        if let Some((_, file)) = LANGUAGES.iter().find(|(l, _)| *l == name) {
            return Some(file);
        }
    }
    None
}

/// The translated texts of a gettext file. Knows what is used here: no
/// contexts, no plurals.
fn parse(file: &str) -> Texts {
    let mut texts = Texts::new();
    let (mut id, mut text) = (String::new(), String::new());
    let mut in_id = false;
    for line in file.lines().chain(["msgid \"\""]) {
        if line.starts_with("msgid ") {
            let done = (std::mem::take(&mut id), std::mem::take(&mut text));
            if !done.0.is_empty() && !done.1.is_empty() {
                texts.insert(done.0, done.1);
            }
            in_id = true;
        } else if line.starts_with("msgstr ") {
            in_id = false;
        } else if !line.starts_with('"') {
            continue;
        }
        let quoted = line.split_once('"').and_then(|(_, l)| l.rsplit_once('"'));
        let part = unescape(quoted.map_or("", |(part, _)| part));
        if in_id { &mut id } else { &mut text }.push_str(&part);
    }
    texts
}

fn unescape(text: &str) -> String {
    let mut chars = text.chars();
    let mut result = String::new();
    while let Some(c) = chars.next() {
        result.push(match c {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some(c) => c,
                None => break,
            },
            c => c,
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// The texts in the program: all that is passed to `tr` and `tr_with`.
    fn used() -> BTreeSet<String> {
        let sources = [
            include_str!("choices.rs"),
            include_str!("cli.rs"),
            include_str!("dialogs.rs"),
            include_str!("window.rs"),
        ];
        let mut used = BTreeSet::new();
        for source in sources {
            for call in ["tr(", "tr_with("] {
                for (at, _) in source.match_indices(call) {
                    let before = source[..at].chars().next_back();
                    if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    let rest = source[at + call.len()..].trim_start();
                    let text = rest.strip_prefix('"').and_then(|r| r.split_once('"'));
                    used.insert(text.expect("a text in quotes").0.to_owned());
                }
            }
        }
        used
    }

    fn placeholders(text: &str) -> BTreeSet<&str> {
        let parts = text.split('{').skip(1);
        parts.filter_map(|p| Some(p.split_once('}')?.0)).collect()
    }

    #[test]
    fn every_language_has_every_text() {
        let used = used();
        assert!(used.len() > 30, "{used:?}");
        for (name, file) in LANGUAGES {
            let texts = parse(file);
            let there: BTreeSet<_> = texts.keys().cloned().collect();
            assert_eq!(there, used, "{name}");
            for (id, text) in &texts {
                assert_eq!(placeholders(id), placeholders(text), "{name}: {text}");
            }
        }
        let template = include_str!("../po/uxcast-gui.pot");
        for text in &used {
            assert!(template.contains(&format!("msgid \"{text}\"\n")), "{text}");
        }
    }

    #[test]
    fn first_language_there_is() {
        let file = |name| LANGUAGES.iter().find(|(l, _)| *l == name).map(|l| l.1);
        let choose = |names: &[&str]| choose(names.iter().copied());
        assert_eq!(choose(&["de_AT.UTF-8", "de_AT", "de", "C"]), file("de"));
        assert_eq!(choose(&["pt_PT", "pt", "C"]), file("pt_BR"));
        assert_eq!(choose(&["sv", "fr", "C"]), file("fr"));
        assert_eq!(choose(&["en_GB", "en", "de", "C"]), None);
        assert_eq!(choose(&["zh_TW", "zh", "C"]), None);
    }

    #[test]
    fn reads_gettext_files() {
        let file = "msgid \"\"\nmsgstr \"\"\n\"Language: x\\n\"\n\n#: a.rs\nmsgid \"a\"\n\
                    msgstr \"\"\n\"b \\\"c\\\"\"\n\"\\nd\"\n\nmsgid \"missing\"\nmsgstr \"\"\n";
        let texts = parse(file);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts["a"], "b \"c\"\nd");
    }

    #[test]
    fn values_are_not_searched_for_names() {
        let values = [("name", "{size}"), ("size", "2")];
        assert_eq!(fill("“{name}” ({size})", &values), "“{size}” (2)");
    }
}
