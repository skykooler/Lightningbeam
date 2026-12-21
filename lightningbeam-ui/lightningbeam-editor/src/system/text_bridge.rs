//! Typing on Android's on-screen keyboard. It edits a copy of the text and only says what that has become,
//! while egui takes keys and typed text. So this gives each the other's changes.

use eframe::egui;

/// A field's text, and the selected characters in it
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Field {
    pub text: String,
    pub selection: std::ops::Range<usize>,
}

/// How to turn `old` into `new`: which characters to replace, and with what. When that could be in several
/// places, as when typing the same letter twice, it's the one just before `new`'s cursor.
pub fn difference(old: &str, new: &Field) -> (std::ops::Range<usize>, String) {
    let (old, text): (Vec<char>, Vec<char>) = (old.chars().collect(), new.text.chars().collect());
    let after_cursor = text.len() - new.selection.end.min(text.len());
    let same_end = old.iter().rev().zip(text.iter().rev()).take(after_cursor).take_while(|(a, b)| a == b).count();
    let most = old.len().min(text.len()) - same_end;
    let same_start = old.iter().zip(&text).take(most).take_while(|(a, b)| a == b).count();
    // The cursor needn't be where the change was
    let most = old.len().min(text.len()) - same_start;
    let same_end = old.iter().rev().zip(text.iter().rev()).take(most).take_while(|(a, b)| a == b).count();
    (same_start..old.len() - same_end, text[same_start..text.len() - same_end].iter().collect())
}

/// The events that replace the selected text with `text`
pub fn replace_selection(text: &str) -> Vec<egui::Event> {
    let key = |key| {
        [true, false].map(|pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        })
    };
    if text.is_empty() {
        return key(egui::Key::Backspace).into();
    }
    let mut events = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            events.extend(key(egui::Key::Enter));
        }
        if !line.is_empty() {
            events.push(egui::Event::Text(line.to_owned()));
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(old: &str, new: &str, cursor: usize, replaced: std::ops::Range<usize>, with: &str) {
        let new = Field { text: new.to_owned(), selection: cursor..cursor };
        assert_eq!(difference(old, &new), (replaced, with.to_owned()), "{old:?} to {new:?}");
    }

    #[test]
    fn finds_what_the_keyboard_changed() {
        check("", "a", 1, 0..0, "a");
        check("cat", "cats", 4, 3..3, "s");
        check("cat", "ca", 2, 2..3, "");
        check("aaa", "aaaa", 1, 0..0, "a"); // typed at the start
        check("aaa", "aa", 1, 1..2, ""); // deleted the middle one
        check("teh end", "the end", 3, 1..3, "he"); // corrected
        check("héllo", "hello", 5, 1..2, "e");
        check("ab", "ab", 0, 0..0, "");
        check("abc", "xabc", 4, 0..0, "x"); // the cursor is elsewhere
        check("one two", "two", 0, 0..4, "");
        check("one two", "", 0, 0..7, "");
    }

    #[test]
    fn new_lines_are_the_enter_key() {
        let events = replace_selection("a\nb");
        assert_eq!(events[0], egui::Event::Text("a".into()));
        assert!(matches!(events[1], egui::Event::Key { key: egui::Key::Enter, pressed: true, .. }));
        assert_eq!(events[3], egui::Event::Text("b".into()));
        assert_eq!(events.len(), 4);
    }
}
