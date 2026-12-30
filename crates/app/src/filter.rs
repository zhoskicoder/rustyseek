//! Writes filters into the text, so that whoever uses the menu also learns how to type them.

use rustyseek_core::query::filters_in;

/// The text without the filters with this name, or without any.
fn without(text: &str, name: Option<&str>) -> String {
    let mut kept = String::new();
    let mut at = 0;
    for (place, found) in filters_in(text) {
        if name.is_none_or(|name| name == found) {
            kept.push_str(&text[at..place.start]);
            // One space is enough where the filter was.
            let rest = &text[place.end..];
            at = place.end + if kept.is_empty() || kept.ends_with(char::is_whitespace) { rest.len() - rest.trim_start().len() } else { 0 };
        }
    }
    kept.push_str(&text[at..]);
    kept
}

/// Adds a filter, or replaces the one with the same name. The user can go on typing behind it.
pub fn set(text: &str, name: &str, value: &str) -> String {
    let kept = without(text, Some(name));
    let kept = kept.trim_end();
    // Otherwise the filter would be part of what is in quotation marks.
    let kept = if kept.matches('"').count() % 2 == 1 { format!("{kept}\"") } else { kept.into() };
    let space = if kept.is_empty() { "" } else { " " };
    format!("{kept}{space}{name}:{value} ")
}

pub fn remove_all(text: &str) -> String {
    without(text, None).trim().into()
}

pub fn is_any(text: &str) -> bool {
    !filters_in(text).is_empty()
}

/// The value of a filter as it was typed.
pub fn value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let (place, _) = filters_in(text).into_iter().rfind(|(_, found)| *found == name)?;
    text[place].split_once(':').map(|(_, value)| value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_are_added_and_replaced() {
        assert_eq!(set("", "size", ">1mb"), "size:>1mb ");
        assert_eq!(set("annual report ", "size", ">1mb"), "annual report size:>1mb ");
        assert_eq!(set("annual size:>1mb report", "size", ">1gb"), "annual report size:>1gb ");
        assert_eq!(set("size:1 a  size:2", "size", "3"), "a size:3 ");
        assert_eq!(set("d: photo", "disk", "C"), "photo disk:C ");
        assert_eq!(set(r#""size:1" x"#, "size", "2"), r#""size:1" x size:2 "#);
        assert_eq!(set(r#"a "annual rep"#, "size", "2"), r#"a "annual rep" size:2 "#);
        assert_eq!(set(r#"a "annual rep" size:2 "#, "size", "3"), r#"a "annual rep" size:3 "#);
    }

    #[test]
    fn filters_are_removed() {
        assert_eq!(remove_all("a size:>1mb modified:today b"), "a b");
        assert_eq!(remove_all("size:>1mb"), "");
        assert_eq!(remove_all("größe  отчёт"), "größe  отчёт");
        assert!(is_any("x D:") && !is_any("x !size:1") && !is_any("x"));
        assert_eq!((value("size:>1 x Size:>2", "size"), value("x", "size"), value("modified:", "modified")), (Some(">2"), None, Some("")));
    }
}
