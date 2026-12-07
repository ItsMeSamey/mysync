//! Literal substring search for installed Apps. Matching never changes a row's identity.

use std::borrow::Cow;

/// One raw search string prepared for a single pass over the current registry.
pub struct InstalledAppQuery<'a>(Cow<'a, str>);

impl<'a> InstalledAppQuery<'a> {
    pub fn new(search: &'a str) -> Self {
        Self(lowercase(search))
    }

    pub fn matches(&self, id: &str, display_name: &str) -> bool {
        let needle = self.0.as_ref();
        needle.is_empty()
            || lowercase(id).contains(needle)
            || lowercase(display_name).contains(needle)
    }
}

fn lowercase(text: &str) -> Cow<'_, str> {
    if text.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
        Cow::Borrowed(text)
    } else {
        // str (not char) lowering handles expansions and contextual final sigma.
        Cow::Owned(text.to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_whitespace_are_literal() {
        assert!(InstalledAppQuery::new("").matches("", ""));
        assert!(InstalledAppQuery::new(" ").matches("org.notes", "My Notes"));
        assert!(!InstalledAppQuery::new("  ").matches("org.notes", "My Notes"));
        assert!(!InstalledAppQuery::new(" notes ").matches("org.notes", "My Notes"));
        assert!(!InstalledAppQuery::new("g.n").matches("org", ".notes"));
    }

    #[test]
    fn unicode_uses_whole_string_lowercase() {
        assert!(InstalledAppQuery::new("ος").matches("ΟΣ", ""));
        assert!(!InstalledAppQuery::new("οσ").matches("", "ΟΣ"));
        assert!(InstalledAppQuery::new("k").matches("", "K"));
        assert!(InstalledAppQuery::new("i\u{307}").matches("İ", ""));
        assert!(!InstalledAppQuery::new("İ").matches("i", ""));
        assert!(!InstalledAppQuery::new("STRASSE").matches("", "Straße"));
        assert!(!InstalledAppQuery::new("é").matches("", "e\u{301}"));
    }

    #[test]
    fn matches_original_id_or_name_predicate() {
        let rows = [
            ("Org.NOTES", "First"), ("Org.NOTES", "Second"), ("org.notes", ""),
            ("Σ", "ΟΣ"), ("a𐐀", "İzmir"), ("a\0b", "two  spaces"), ("", "e\u{301}"),
        ];
        for raw in ["", "notes", "SEC", "ς", "σ", "ΟΣ", "𐐨", "İ", "i", "\0", "  ", "é", "q"] {
            let query = InstalledAppQuery::new(raw);
            let old = raw.to_lowercase();
            for (id, name) in rows {
                assert_eq!(query.matches(id, name),
                    old.is_empty() || id.to_lowercase().contains(&old) || name.to_lowercase().contains(&old),
                    "query={raw:?}, id={id:?}, name={name:?}");
            }
        }
    }

    #[test]
    fn unchanged_ascii_borrows_its_input() {
        for raw in ["", "12345", "org.example-42", " /\t"] {
            assert!(matches!(lowercase(raw), Cow::Borrowed(s) if std::ptr::eq(s, raw)));
        }
        assert_eq!(lowercase("Org.42"), "org.42");
    }
}
