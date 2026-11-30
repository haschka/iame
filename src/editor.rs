//! A small multi-line text editor with Emacs key bindings.
//!
//! Used for the message composer as well as the minibuffer (M-x, prompts).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Result of feeding a key to the editor.
#[derive(Debug, PartialEq, Eq)]
pub enum EditResult {
    /// The key was consumed and the text may have changed.
    Handled,
    /// The key was not an editing key.
    Ignored,
    /// C-p / Up on the first line: caller may want to show older history.
    HistoryPrev,
    /// C-n / Down on the last line.
    HistoryNext,
}

#[derive(Default, Clone)]
pub struct KillRing {
    entries: Vec<String>,
}

impl KillRing {
    pub fn push(&mut self, s: String, append_to_last: bool, prepend: bool) {
        if s.is_empty() {
            return;
        }
        if append_to_last && let Some(last) = self.entries.last_mut() {
            if prepend {
                last.insert_str(0, &s);
            } else {
                last.push_str(&s);
            }
            return;
        }
        self.entries.push(s);
        if self.entries.len() > 60 {
            self.entries.remove(0);
        }
    }
    pub fn top(&self) -> Option<&String> {
        self.entries.last()
    }
    pub fn get(&self, back: usize) -> Option<&String> {
        if self.entries.is_empty() {
            return None;
        }
        let n = self.entries.len();
        Some(&self.entries[(n - 1) - (back % n)])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastCmd {
    Other,
    Kill,
    Yank,
    Insert,
}

#[derive(Clone)]
pub struct Editor {
    text: String,
    cursor: usize,
    mark: Option<usize>,
    undo: Vec<(String, usize)>,
    last: LastCmd,
    yank_span: Option<(usize, usize, usize)>, // start, end, ring index
    /// Preferred display column for vertical movement.
    goal_col: Option<usize>,
    /// Whether Enter inserts a newline (true) or is left to the caller.
    pub multiline: bool,
    /// Render the text as asterisks (password/key prompts).
    pub masked: bool,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Editor {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            mark: None,
            undo: Vec::new(),
            last: LastCmd::Other,
            yank_span: None,
            goal_col: None,
            multiline: true,
            masked: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set_text(&mut self, s: &str) {
        self.save_undo();
        self.text = s.to_string();
        self.cursor = self.text.len();
        self.mark = None;
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        if !self.text.is_empty() {
            self.save_undo();
        }
        self.text.clear();
        self.cursor = 0;
        self.mark = None;
    }

    pub fn take(&mut self) -> String {
        let t = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.mark = None;
        self.undo.clear();
        t
    }

    /// Mark the whole buffer (C-x h).
    pub fn select_all(&mut self) {
        self.mark = Some(0);
        self.cursor = self.text.len();
    }

    pub fn mark_active(&self) -> bool {
        self.mark.is_some()
    }

    pub fn region(&self) -> Option<(usize, usize)> {
        self.mark.map(|m| if m < self.cursor { (m, self.cursor) } else { (self.cursor, m) })
    }

    fn save_undo(&mut self) {
        if self.undo.last().map(|(t, _)| t != &self.text).unwrap_or(true) {
            self.undo.push((self.text.clone(), self.cursor));
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
        }
    }

    pub fn insert_str(&mut self, s: &str) {
        self.save_undo();
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    pub fn insert_char(&mut self, c: char) {
        // coalesce undo for runs of plain typing
        if self.last != LastCmd::Insert || c == ' ' || self.undo.is_empty() {
            self.save_undo();
        }
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn prev_boundary(&self, pos: usize) -> usize {
        self.text[..pos].grapheme_indices(true).next_back().map(|(i, _)| i).unwrap_or(0)
    }

    fn next_boundary(&self, pos: usize) -> usize {
        self.text[pos..].grapheme_indices(true).nth(1).map(|(i, _)| pos + i).unwrap_or(self.text.len())
    }

    fn word_forward(&self, pos: usize) -> usize {
        let mut it = self.text[pos..].char_indices().peekable();
        let mut p = pos;
        // skip non-word
        while let Some(&(i, c)) = it.peek() {
            if is_word_char(c) {
                break;
            }
            p = pos + i + c.len_utf8();
            it.next();
        }
        while let Some(&(i, c)) = it.peek() {
            if !is_word_char(c) {
                break;
            }
            p = pos + i + c.len_utf8();
            it.next();
        }
        p
    }

    fn word_backward(&self, pos: usize) -> usize {
        let mut p = pos;
        let mut it = self.text[..pos].char_indices().rev().peekable();
        while let Some(&(i, c)) = it.peek() {
            if is_word_char(c) {
                break;
            }
            p = i;
            it.next();
        }
        while let Some(&(i, c)) = it.peek() {
            if !is_word_char(c) {
                break;
            }
            p = i;
            it.next();
        }
        p
    }

    fn line_start(&self, pos: usize) -> usize {
        self.text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0)
    }

    fn line_end(&self, pos: usize) -> usize {
        self.text[pos..].find('\n').map(|i| pos + i).unwrap_or(self.text.len())
    }

    fn col_of(&self, pos: usize) -> usize {
        self.text[self.line_start(pos)..pos].width()
    }

    fn pos_at_col(&self, line_start: usize, col: usize) -> usize {
        let end = self.line_end(line_start);
        let mut w = 0;
        for (i, g) in self.text[line_start..end].grapheme_indices(true) {
            let gw = g.width();
            if w + gw > col {
                return line_start + i;
            }
            w += gw;
        }
        end
    }

    pub fn on_first_line(&self) -> bool {
        !self.text[..self.cursor].contains('\n')
    }

    pub fn on_last_line(&self) -> bool {
        !self.text[self.cursor..].contains('\n')
    }

    fn kill(&mut self, a: usize, b: usize, ring: &mut KillRing, backwards: bool) {
        if a >= b {
            return;
        }
        self.save_undo();
        let s: String = self.text[a..b].to_string();
        ring.push(s, self.last == LastCmd::Kill, backwards);
        self.text.replace_range(a..b, "");
        self.cursor = a;
        self.mark = None;
    }

    fn transform_word(&mut self, f: impl Fn(&str) -> String) {
        let start = self.cursor;
        let end = self.word_forward(start);
        if start == end {
            return;
        }
        self.save_undo();
        let seg = self.text[start..end].to_string();
        // find first word char
        let new = f(&seg);
        self.text.replace_range(start..end, &new);
        self.cursor = start + new.len();
    }

    /// Move the cursor to a display (col,row) position within the wrapped
    /// layout produced by [`Editor::layout`]. Used for mouse clicks.
    pub fn click(&mut self, width: usize, col: usize, row: usize) {
        let (lines, _) = self.layout(width);
        if lines.is_empty() {
            return;
        }
        let row = row.min(lines.len() - 1);
        let (start, end) = lines[row].1;
        let mut w = 0;
        let mut pos = end;
        for (i, g) in self.text[start..end].grapheme_indices(true) {
            let gw = g.width();
            if w + gw > col {
                pos = start + i;
                break;
            }
            w += gw;
        }
        self.cursor = pos;
        self.mark = None;
    }

    /// Handle a key press. `ring` is the shared kill ring.
    pub fn handle_key(&mut self, key: KeyEvent, ring: &mut KillRing) -> EditResult {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let mut this_cmd = LastCmd::Other;
        let mut keep_goal = false;
        let res = match key.code {
            // --- motion ---
            KeyCode::Char('f') if ctrl => {
                self.cursor = self.next_boundary(self.cursor);
                EditResult::Handled
            }
            KeyCode::Right if ctrl || alt => {
                self.cursor = self.word_forward(self.cursor);
                EditResult::Handled
            }
            KeyCode::Right => {
                self.cursor = self.next_boundary(self.cursor);
                EditResult::Handled
            }
            KeyCode::Char('b') if ctrl => {
                self.cursor = self.prev_boundary(self.cursor);
                EditResult::Handled
            }
            KeyCode::Left if ctrl || alt => {
                self.cursor = self.word_backward(self.cursor);
                EditResult::Handled
            }
            KeyCode::Left => {
                self.cursor = self.prev_boundary(self.cursor);
                EditResult::Handled
            }
            KeyCode::Char('f') if alt => {
                self.cursor = self.word_forward(self.cursor);
                EditResult::Handled
            }
            KeyCode::Char('b') if alt => {
                self.cursor = self.word_backward(self.cursor);
                EditResult::Handled
            }
            KeyCode::Char('a') if ctrl => {
                self.cursor = self.line_start(self.cursor);
                EditResult::Handled
            }
            KeyCode::Home => {
                self.cursor = self.line_start(self.cursor);
                EditResult::Handled
            }
            KeyCode::Char('e') if ctrl => {
                self.cursor = self.line_end(self.cursor);
                EditResult::Handled
            }
            KeyCode::End => {
                self.cursor = self.line_end(self.cursor);
                EditResult::Handled
            }
            KeyCode::Char('<') if alt => {
                self.cursor = 0;
                EditResult::Handled
            }
            KeyCode::Char('>') if alt => {
                self.cursor = self.text.len();
                EditResult::Handled
            }
            KeyCode::Char('p') if ctrl => self.vertical(-1, &mut keep_goal),
            KeyCode::Up if !alt && !ctrl => self.vertical(-1, &mut keep_goal),
            KeyCode::Char('n') if ctrl => self.vertical(1, &mut keep_goal),
            KeyCode::Down if !alt && !ctrl => self.vertical(1, &mut keep_goal),

            // --- mark & region ---
            KeyCode::Char(' ') if ctrl => {
                self.mark = Some(self.cursor);
                EditResult::Handled
            }
            KeyCode::Char('@') if ctrl => {
                self.mark = Some(self.cursor);
                EditResult::Handled
            }
            KeyCode::Char('g') if ctrl && self.mark.is_some() => {
                self.mark = None;
                EditResult::Handled
            }
            KeyCode::Char('x') if ctrl && alt => EditResult::Ignored,
            KeyCode::Char('w') if alt => {
                if let Some((a, b)) = self.region() {
                    ring.push(self.text[a..b].to_string(), false, false);
                    self.mark = None;
                }
                EditResult::Handled
            }

            // --- deletion / killing ---
            KeyCode::Char('d') if ctrl => {
                let n = self.next_boundary(self.cursor);
                if n > self.cursor {
                    self.save_undo();
                    self.text.replace_range(self.cursor..n, "");
                }
                EditResult::Handled
            }
            KeyCode::Delete => {
                let n = self.next_boundary(self.cursor);
                if n > self.cursor {
                    self.save_undo();
                    self.text.replace_range(self.cursor..n, "");
                }
                EditResult::Handled
            }
            KeyCode::Backspace if alt || ctrl => {
                let p = self.word_backward(self.cursor);
                self.kill(p, self.cursor, ring, true);
                this_cmd = LastCmd::Kill;
                EditResult::Handled
            }
            KeyCode::Char('h') if ctrl => {
                // C-h as backspace (some terminals send it for Backspace)
                let p = self.prev_boundary(self.cursor);
                if p < self.cursor {
                    self.save_undo();
                    self.text.replace_range(p..self.cursor, "");
                    self.cursor = p;
                }
                EditResult::Handled
            }
            KeyCode::Backspace => {
                let p = self.prev_boundary(self.cursor);
                if p < self.cursor {
                    self.save_undo();
                    self.text.replace_range(p..self.cursor, "");
                    self.cursor = p;
                }
                EditResult::Handled
            }
            KeyCode::Char('d') if alt => {
                let p = self.word_forward(self.cursor);
                self.kill(self.cursor, p, ring, false);
                this_cmd = LastCmd::Kill;
                EditResult::Handled
            }
            KeyCode::Char('w') if ctrl => {
                if let Some((a, b)) = self.region() {
                    self.kill(a, b, ring, false);
                } else {
                    let p = self.word_backward(self.cursor);
                    self.kill(p, self.cursor, ring, true);
                }
                this_cmd = LastCmd::Kill;
                EditResult::Handled
            }
            KeyCode::Char('k') if ctrl => {
                let end = self.line_end(self.cursor);
                let end = if end == self.cursor && end < self.text.len() { end + 1 } else { end };
                self.kill(self.cursor, end, ring, false);
                this_cmd = LastCmd::Kill;
                EditResult::Handled
            }
            KeyCode::Char('u') if ctrl => {
                let start = self.line_start(self.cursor);
                self.kill(start, self.cursor, ring, true);
                this_cmd = LastCmd::Kill;
                EditResult::Handled
            }
            KeyCode::Char('y') if ctrl => {
                if let Some(s) = ring.top().cloned() {
                    self.save_undo();
                    let start = self.cursor;
                    self.text.insert_str(self.cursor, &s);
                    self.cursor += s.len();
                    self.yank_span = Some((start, self.cursor, 0));
                    this_cmd = LastCmd::Yank;
                }
                EditResult::Handled
            }
            KeyCode::Char('y') if alt => {
                if self.last == LastCmd::Yank
                    && let Some((a, b, idx)) = self.yank_span
                    && let Some(s) = ring.get(idx + 1).cloned()
                {
                    self.text.replace_range(a..b, &s);
                    self.cursor = a + s.len();
                    self.yank_span = Some((a, self.cursor, idx + 1));
                    this_cmd = LastCmd::Yank;
                }
                EditResult::Handled
            }
            KeyCode::Char('t') if ctrl => {
                // transpose chars
                if self.cursor > 0 && self.text.len() > 1 {
                    self.save_undo();
                    let mut pos = self.cursor;
                    if pos == self.text.len() {
                        pos = self.prev_boundary(pos);
                    }
                    let a = self.prev_boundary(pos);
                    let b = self.next_boundary(pos);
                    let first = self.text[a..pos].to_string();
                    let second = self.text[pos..b].to_string();
                    self.text.replace_range(a..b, &(second + first.as_str()));
                    self.cursor = b;
                }
                EditResult::Handled
            }
            KeyCode::Char('u') if alt => {
                self.transform_word(|s| s.to_uppercase());
                EditResult::Handled
            }
            KeyCode::Char('l') if alt => {
                self.transform_word(|s| s.to_lowercase());
                EditResult::Handled
            }
            KeyCode::Char('c') if alt => {
                self.transform_word(|s| {
                    let mut out = String::new();
                    let mut done = false;
                    for c in s.chars() {
                        if !done && is_word_char(c) {
                            out.extend(c.to_uppercase());
                            done = true;
                        } else if done {
                            out.extend(c.to_lowercase());
                        } else {
                            out.push(c);
                        }
                    }
                    out
                });
                EditResult::Handled
            }
            KeyCode::Char('_') | KeyCode::Char('/') if ctrl => {
                self.do_undo();
                EditResult::Handled
            }
            KeyCode::Char('7') if ctrl => {
                // many terminals send C-_ as C-7
                self.do_undo();
                EditResult::Handled
            }
            KeyCode::Char('j') if ctrl && self.multiline => {
                self.insert_str("\n");
                EditResult::Handled
            }
            KeyCode::Enter if (alt || shift) && self.multiline => {
                self.insert_str("\n");
                EditResult::Handled
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c);
                this_cmd = LastCmd::Insert;
                EditResult::Handled
            }
            _ => EditResult::Ignored,
        };
        if res != EditResult::Ignored {
            self.last = this_cmd;
            if !keep_goal {
                self.goal_col = None;
            }
        }
        res
    }

    fn do_undo(&mut self) {
        if let Some((t, c)) = self.undo.pop() {
            self.text = t;
            self.cursor = c.min(self.text.len());
            self.mark = None;
        }
    }

    fn vertical(&mut self, dir: i32, keep_goal: &mut bool) -> EditResult {
        if dir < 0 && self.on_first_line() {
            return EditResult::HistoryPrev;
        }
        if dir > 0 && self.on_last_line() {
            return EditResult::HistoryNext;
        }
        let col = self.goal_col.unwrap_or_else(|| self.col_of(self.cursor));
        let ls = self.line_start(self.cursor);
        let target_ls = if dir < 0 { self.line_start(ls - 1) } else { self.line_end(self.cursor) + 1 };
        self.cursor = self.pos_at_col(target_ls, col);
        self.goal_col = Some(col);
        *keep_goal = true;
        EditResult::Handled
    }

    /// Wrap the text into display lines of at most `width` columns.
    ///
    /// Returns the display lines (text, (byte start, byte end)) and the
    /// cursor position (col, row).
    pub fn layout(&self, width: usize) -> (Vec<(String, (usize, usize))>, (usize, usize)) {
        let width = width.max(2);
        let mut out: Vec<(String, (usize, usize))> = Vec::new();
        let mut cursor_pos = (0, 0);
        let mut line_start = 0;
        for logical in self.text.split('\n') {
            let base = line_start;
            let mut cur = String::new();
            let mut cur_start = base;
            let mut cur_w = 0;
            for (i, g) in logical.grapheme_indices(true) {
                let gw = if self.masked { 1 } else { g.width() };
                if cur_w + gw > width {
                    out.push((cur, (cur_start, base + i)));
                    cur = String::new();
                    cur_start = base + i;
                    cur_w = 0;
                }
                if base + i == self.cursor {
                    cursor_pos = (cur_w, out.len());
                }
                if self.masked {
                    cur.push('•');
                } else {
                    cur.push_str(g);
                }
                cur_w += gw;
            }
            let end = base + logical.len();
            if self.cursor == end {
                if cur_w >= width {
                    out.push((cur, (cur_start, end)));
                    cur = String::new();
                    cur_start = end;
                    cur_w = 0;
                }
                cursor_pos = (cur_w, out.len());
            }
            out.push((cur, (cur_start, end)));
            line_start = end + 1;
        }
        (out, cursor_pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(c, m)
    }

    #[test]
    fn basic_editing() {
        let mut e = Editor::new();
        let mut ring = KillRing::default();
        for c in "hello world".chars() {
            e.handle_key(key(KeyCode::Char(c), KeyModifiers::NONE), &mut ring);
        }
        assert_eq!(e.text(), "hello world");
        e.handle_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut ring);
        assert_eq!(e.cursor(), 0);
        e.handle_key(key(KeyCode::Char('d'), KeyModifiers::ALT), &mut ring);
        assert_eq!(e.text(), " world");
        e.handle_key(key(KeyCode::Char('e'), KeyModifiers::CONTROL), &mut ring);
        e.handle_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL), &mut ring);
        assert_eq!(e.text(), " worldhello");
        e.handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL), &mut ring);
        assert_eq!(e.text(), " ");
        e.handle_key(key(KeyCode::Char('_'), KeyModifiers::CONTROL), &mut ring);
        assert_eq!(e.text(), " worldhello");
    }

    #[test]
    fn kill_line_and_multiline() {
        let mut e = Editor::new();
        let mut ring = KillRing::default();
        e.set_text("abc\ndef");
        e.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &mut ring);
        assert_eq!(e.cursor(), 3);
        e.handle_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut ring);
        e.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL), &mut ring);
        assert_eq!(e.text(), "\ndef");
        e.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL), &mut ring);
        assert_eq!(e.text(), "def");
        assert_eq!(ring.top().unwrap(), "abc\n");
    }

    #[test]
    fn layout_wraps() {
        let mut e = Editor::new();
        e.set_text("abcdef");
        let (lines, cur) = e.layout(4);
        assert_eq!(lines.len(), 2);
        assert_eq!(cur, (2, 1));
        e.set_text("abcd");
        let (lines, cur) = e.layout(4);
        assert_eq!(lines.len(), 2);
        assert_eq!(cur, (0, 1));
    }
}
