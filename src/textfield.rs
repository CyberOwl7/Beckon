//! The editing model behind every Beckon text box: text, caret, selection,
//! and undo/redo. No Windows calls here (see `textbox` for keys, clipboard,
//! mouse and drawing), so it can be unit tested anywhere.

/// Byte offsets into `text`; always on char boundaries.
#[derive(Debug, Clone, Default)]
pub struct TextField {
    text: String,
    caret: usize,
    anchor: usize,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// What the last edit was, so a run of typed letters undoes as one word.
    last: EditKind,
    /// Where the box was last drawn, so a click can find its character.
    pub view: std::cell::Cell<View>,
}

/// The box's text area in DIPs (window coordinates), its font, and how far
/// the text is scrolled left to keep the caret in sight.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct View {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub scroll: f32,
    pub size: f32,
    pub weight: u32,
}

#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    text: String,
    caret: usize,
    anchor: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum EditKind {
    #[default]
    None,
    Typing,
    Deleting,
    Other,
}

const UNDO_LIMIT: usize = 200;

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl std::ops::Deref for TextField {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl TextField {
    pub fn new(text: &str) -> TextField {
        let mut f = TextField::default();
        f.text = text.to_string();
        f.caret = f.text.len();
        f.anchor = f.caret;
        f
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The selected range (start, end); empty when start == end.
    pub fn selection(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    pub fn has_selection(&self) -> bool {
        self.caret != self.anchor
    }

    pub fn selected_text(&self) -> &str {
        let (a, b) = self.selection();
        &self.text[a..b]
    }

    /// Replaces everything (not undoable: used when a box is reset or filled by code).
    pub fn set(&mut self, text: &str) {
        self.text = text.to_string();
        self.caret = self.text.len();
        self.anchor = self.caret;
        self.undo.clear();
        self.redo.clear();
        self.last = EditKind::None;
    }

    pub fn clear(&mut self) {
        self.set("");
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            caret: self.caret,
            anchor: self.anchor,
        }
    }

    fn restore(&mut self, s: Snapshot) {
        self.text = s.text;
        self.caret = s.caret.min(self.text.len());
        self.anchor = s.anchor.min(self.text.len());
    }

    /// Records the state before an edit of `kind`; runs of the same kind of
    /// small edit (typing a word, holding Backspace) share one undo step.
    fn checkpoint(&mut self, kind: EditKind) {
        let merge = kind == self.last && matches!(kind, EditKind::Typing | EditKind::Deleting);
        if !merge {
            self.undo.push(self.snapshot());
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.last = kind;
    }

    /// Ends the current undo run (the caret moved, for example).
    fn break_run(&mut self) {
        self.last = EditKind::None;
    }

    fn prev_boundary(&self, i: usize) -> usize {
        self.text[..i]
            .char_indices()
            .next_back()
            .map(|(j, _)| j)
            .unwrap_or(0)
    }

    fn next_boundary(&self, i: usize) -> usize {
        self.text[i..]
            .chars()
            .next()
            .map(|c| i + c.len_utf8())
            .unwrap_or(self.text.len())
    }

    /// Start of the word before `i` (Ctrl+Left): skips spaces, then word chars.
    pub fn word_left(&self, i: usize) -> usize {
        let mut j = i;
        while j > 0 {
            let p = self.prev_boundary(j);
            if !self.text[p..j].chars().all(char::is_whitespace) {
                break;
            }
            j = p;
        }
        if j == 0 {
            return 0;
        }
        let first = self.text[self.prev_boundary(j)..j]
            .chars()
            .next()
            .unwrap_or(' ');
        let word = is_word(first);
        while j > 0 {
            let p = self.prev_boundary(j);
            let c = self.text[p..j].chars().next().unwrap_or(' ');
            if c.is_whitespace() || is_word(c) != word {
                break;
            }
            j = p;
        }
        j
    }

    /// Start of the next word after `i` (Ctrl+Right): skips the current word, then spaces.
    pub fn word_right(&self, i: usize) -> usize {
        let n = self.text.len();
        let mut j = i;
        if let Some(c) = self.text[j..].chars().next() {
            if !c.is_whitespace() {
                let word = is_word(c);
                while j < n {
                    let c = self.text[j..].chars().next().unwrap_or(' ');
                    if c.is_whitespace() || is_word(c) != word {
                        break;
                    }
                    j = self.next_boundary(j);
                }
            }
        }
        while j < n {
            let c = self.text[j..].chars().next().unwrap_or(' ');
            if !c.is_whitespace() {
                break;
            }
            j = self.next_boundary(j);
        }
        j
    }

    /// The word (or run of spaces) around `i`, for double-click.
    pub fn word_at(&self, i: usize) -> (usize, usize) {
        let i = i.min(self.text.len());
        let Some(c) = self.text[i..]
            .chars()
            .next()
            .or_else(|| self.text[..i].chars().next_back())
        else {
            return (0, 0);
        };
        let at = if i == self.text.len() {
            self.prev_boundary(i)
        } else {
            i
        };
        let class = |c: char| (c.is_whitespace(), is_word(c));
        let k = class(c);
        let mut a = at;
        while a > 0 {
            let p = self.prev_boundary(a);
            if class(self.text[p..a].chars().next().unwrap_or(' ')) != k {
                break;
            }
            a = p;
        }
        let mut b = at;
        while b < self.text.len() {
            if class(self.text[b..].chars().next().unwrap_or(' ')) != k {
                break;
            }
            b = self.next_boundary(b);
        }
        (a, b)
    }

    /// Moves the caret to `i`; with `extend`, keeps the anchor so the selection grows.
    pub fn move_to(&mut self, i: usize, extend: bool) {
        let i = i.min(self.text.len());
        self.caret = i;
        if !extend {
            self.anchor = i;
        }
        self.break_run();
    }

    pub fn select(&mut self, a: usize, b: usize) {
        self.anchor = a.min(self.text.len());
        self.caret = b.min(self.text.len());
        self.break_run();
    }

    pub fn select_all(&mut self) {
        self.select(0, self.text.len());
    }

    pub fn left(&mut self, word: bool, extend: bool) {
        let i = if self.has_selection() && !extend && !word {
            self.selection().0
        } else if word {
            self.word_left(self.caret)
        } else {
            self.prev_boundary(self.caret)
        };
        self.move_to(i, extend);
    }

    pub fn right(&mut self, word: bool, extend: bool) {
        let i = if self.has_selection() && !extend && !word {
            self.selection().1
        } else if word {
            self.word_right(self.caret)
        } else {
            self.next_boundary(self.caret)
        };
        self.move_to(i, extend);
    }

    pub fn home(&mut self, extend: bool) {
        self.move_to(0, extend);
    }

    pub fn end(&mut self, extend: bool) {
        self.move_to(self.text.len(), extend);
    }

    fn replace_selection(&mut self, s: &str) {
        let (a, b) = self.selection();
        self.text.replace_range(a..b, s);
        self.caret = a + s.len();
        self.anchor = self.caret;
    }

    /// Types one character over the selection. Returns false for control characters.
    pub fn type_char(&mut self, c: char) -> bool {
        if c.is_control() {
            return false;
        }
        // A space ends a word, so the next word is its own undo step.
        let kind = if self.has_selection() {
            EditKind::Other
        } else {
            EditKind::Typing
        };
        self.checkpoint(kind);
        let mut buf = [0u8; 4];
        self.replace_selection(c.encode_utf8(&mut buf));
        // Typing over a selection and the letters after it undo together.
        self.last = EditKind::Typing;
        if c.is_whitespace() {
            self.break_run();
        }
        true
    }

    /// Inserts pasted text; line breaks and tabs become spaces.
    pub fn insert(&mut self, s: &str) -> bool {
        let clean: String = s
            .chars()
            .filter(|c| *c != '\r')
            .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
            .filter(|c| !c.is_control())
            .collect();
        if clean.is_empty() && !self.has_selection() {
            return false;
        }
        self.checkpoint(EditKind::Other);
        self.replace_selection(&clean);
        self.break_run();
        true
    }

    /// Removes the selection. Returns whether anything changed.
    pub fn delete_selection(&mut self) -> bool {
        if !self.has_selection() {
            return false;
        }
        self.checkpoint(EditKind::Other);
        self.replace_selection("");
        self.break_run();
        true
    }

    /// Backspace (Ctrl: the word before the caret).
    pub fn backspace(&mut self, word: bool) -> bool {
        if self.has_selection() {
            return self.delete_selection();
        }
        if self.caret == 0 {
            return false;
        }
        let from = if word {
            self.word_left(self.caret)
        } else {
            self.prev_boundary(self.caret)
        };
        self.checkpoint(if word {
            EditKind::Other
        } else {
            EditKind::Deleting
        });
        self.text.replace_range(from..self.caret, "");
        self.caret = from;
        self.anchor = from;
        if word {
            self.break_run();
        }
        true
    }

    /// Delete (Ctrl: to the start of the next word).
    pub fn delete(&mut self, word: bool) -> bool {
        if self.has_selection() {
            return self.delete_selection();
        }
        if self.caret >= self.text.len() {
            return false;
        }
        let to = if word {
            self.word_right(self.caret)
        } else {
            self.next_boundary(self.caret)
        };
        self.checkpoint(if word {
            EditKind::Other
        } else {
            EditKind::Deleting
        });
        self.text.replace_range(self.caret..to, "");
        self.anchor = self.caret;
        if word {
            self.break_run();
        }
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(s) = self.undo.pop() else {
            return false;
        };
        self.redo.push(self.snapshot());
        self.restore(s);
        self.break_run();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(s) = self.redo.pop() else {
            return false;
        };
        self.undo.push(self.snapshot());
        self.restore(s);
        self.break_run();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(s: &str) -> TextField {
        let mut f = TextField::default();
        for c in s.chars() {
            f.type_char(c);
        }
        f
    }

    #[test]
    fn typing_and_caret() {
        let mut f = typed("helo");
        f.left(false, false);
        f.type_char('l');
        assert_eq!(f.as_str(), "hello");
        assert_eq!(f.caret(), 4);
        f.end(false);
        assert_eq!(f.caret(), 5);
    }

    #[test]
    fn selection_replace_and_delete() {
        let mut f = typed("hello world");
        f.select_all();
        assert_eq!(f.selected_text(), "hello world");
        f.type_char('x');
        assert_eq!(f.as_str(), "x");
        let mut f = typed("hello world");
        f.home(false);
        f.right(true, true);
        assert_eq!(f.selected_text(), "hello ");
        f.delete(false);
        assert_eq!(f.as_str(), "world");
    }

    #[test]
    fn words() {
        let f = typed("foo bar.baz  qux");
        assert_eq!(f.word_left(f.len()), 13);
        assert_eq!(f.word_left(13), 8);
        assert_eq!(f.word_left(8), 7);
        assert_eq!(f.word_left(7), 4);
        assert_eq!(f.word_right(0), 4);
        assert_eq!(f.word_right(4), 7);
        assert_eq!(f.word_at(5), (4, 7));
        assert_eq!(f.word_at(16), (13, 16));
        let mut g = typed("one two");
        g.backspace(true);
        assert_eq!(g.as_str(), "one ");
        g.home(false);
        g.delete(true);
        assert_eq!(g.as_str(), "");
    }

    #[test]
    fn undo_redo_by_word() {
        let mut f = typed("hello world");
        assert!(f.undo());
        assert_eq!(f.as_str(), "hello ");
        assert!(f.undo());
        assert_eq!(f.as_str(), "");
        assert!(f.redo());
        assert_eq!(f.as_str(), "hello ");
        assert!(f.redo());
        assert_eq!(f.as_str(), "hello world");
        f.backspace(false);
        f.backspace(false);
        f.undo();
        assert_eq!(f.as_str(), "hello world");
        f.select_all();
        f.insert("a\r\nb\tc");
        assert_eq!(f.as_str(), "a b c");
        f.undo();
        assert_eq!(f.as_str(), "hello world");
    }

    #[test]
    fn typing_over_selection_undoes_at_once() {
        let mut f = typed("Settings");
        f.select_all();
        for c in "TestPin".chars() {
            f.type_char(c);
        }
        assert_eq!(f.as_str(), "TestPin");
        f.undo();
        assert_eq!(f.as_str(), "Settings");
    }

    #[test]
    fn unicode() {
        let mut f = typed("héllo ✓");
        f.left(false, false);
        f.backspace(false);
        assert_eq!(f.as_str(), "héllo✓");
        f.home(false);
        f.right(false, false);
        f.right(false, true);
        assert_eq!(f.selected_text(), "é");
    }
}
