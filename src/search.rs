//! Emacs-style incremental search (C-s / C-r) over the messages of the
//! current room. Encrypted rooms can't be searched on the server, so this
//! searches the timeline locally and loads older history on demand.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use matrix_sdk::ruma::OwnedEventId;
use matrix_sdk_ui::timeline::TimelineUniqueId;

use crate::app::{App, Focus, item_body};
use crate::editor::Editor;

pub struct ISearch {
    pub editor: Editor,
    pub backward: bool,
    pub failing: bool,
    /// Waiting for older history to continue a failing backward search.
    pub loading: bool,
    /// Reached the very beginning of the room while failing.
    pub at_beginning: bool,
    /// The match is in the thread of the selected message: this reply.
    pub thread_hit: Option<OwnedEventId>,
    prev_selected: Option<TimelineUniqueId>,
    prev_scroll: usize,
    prev_focus: Focus,
}

impl ISearch {
    pub fn query(&self) -> &str {
        self.editor.text()
    }

    pub fn label(&self) -> String {
        let mut s = String::new();
        if self.failing {
            s.push_str("Failing ");
        }
        s.push_str("I-search");
        if self.backward {
            s.push_str(" backward");
        }
        s.push_str(": ");
        s
    }
}

/// Smart case: case-insensitive unless the query contains upper case.
pub fn matches(text: &str, query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    if query.chars().any(|c| c.is_uppercase()) {
        text.contains(query)
    } else {
        text.to_lowercase().contains(&query.to_lowercase())
    }
}

/// Byte ranges of all matches of `query` in `text` (smart case).
pub fn match_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
    if query.is_empty() {
        return Vec::new();
    }
    let case_sensitive = query.chars().any(|c| c.is_uppercase());
    let fold = |c: char| if case_sensitive { c } else { c.to_lowercase().next().unwrap_or(c) };
    let q: Vec<char> = query.chars().map(fold).collect();
    let t: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + q.len() <= t.len() {
        if (0..q.len()).all(|k| fold(t[i + k].1) == q[k]) {
            let start = t[i].0;
            let end = if i + q.len() < t.len() { t[i + q.len()].0 } else { text.len() };
            out.push((start, end));
            i += q.len();
        } else {
            i += 1;
        }
    }
    out
}

impl App {
    pub fn start_isearch(&mut self, backward: bool) {
        if self.view().is_none() {
            self.error("No room to search in");
            return;
        }
        self.pending_select = None;
        let (prev_selected, prev_scroll) = self.view().map(|v| (v.selected.clone(), v.scroll)).unwrap_or((None, 0));
        let mut editor = Editor::new();
        editor.multiline = false;
        self.isearch = Some(ISearch {
            editor,
            backward,
            failing: false,
            loading: false,
            at_beginning: false,
            thread_hit: None,
            prev_selected,
            prev_scroll,
            prev_focus: self.focus,
        });
        self.request_thread_texts();
    }

    /// A room's main timeline leaves thread replies out: fetch the text of
    /// the threads whose roots are loaded (again, when a thread has grown),
    /// so that the search finds what was said in them.
    pub fn request_thread_texts(&mut self) {
        if self.thread.is_some() || self.pinned_view {
            return;
        }
        let Some(room) = self.current.as_ref().and_then(|r| self.client.get_room(r)) else { return };
        let Some(v) = self.view() else { return };
        let roots: Vec<(OwnedEventId, u32)> = v
            .items
            .iter()
            .filter_map(|i| i.as_event())
            .filter_map(|e| Some((e.event_id()?.to_owned(), e.content().thread_summary()?.num_replies)))
            .filter(|(id, n)| {
                !self.thread_texts_pending.contains(id) && self.thread_texts.get(id).map(|t| t.0) != Some(*n)
            })
            .collect();
        if roots.is_empty() {
            return;
        }
        self.thread_texts_pending.extend(roots.iter().map(|r| r.0.clone()));
        crate::matrix::load_thread_texts(room, roots, self.tx.clone());
    }

    /// Search from the selected message (or the end) in the current direction.
    /// `inclusive`: the current match itself may match again (typing more).
    pub fn isearch_step(&mut self, inclusive: bool) {
        let Some(is) = self.isearch.as_ref() else { return };
        let query = is.query().to_string();
        let backward = is.backward;
        if query.is_empty() {
            if let Some(s) = self.isearch.as_mut() {
                s.failing = false;
            }
            return;
        }
        let Some(v) = self.view() else { return };
        let n = v.items.len();
        let cur = v.selected_index();
        let order: Vec<usize> = if backward {
            let start = match cur {
                Some(c) if inclusive => c as isize,
                Some(c) => c as isize - 1,
                None => n as isize - 1,
            };
            (0..=start).rev().filter(|i| *i >= 0).map(|i| i as usize).collect()
        } else {
            let start = match cur {
                Some(c) if inclusive => c,
                Some(c) => c + 1,
                None => 0,
            };
            (start..n).collect()
        };
        // a message matches by its own text or, in the room's main
        // timeline, by a reply in its thread (the nearest one in the
        // direction of the search)
        let in_room = self.thread.is_none();
        let hit = |i: usize| -> Option<Option<OwnedEventId>> {
            let ev = v.items.get(i)?.as_event()?;
            if item_body(ev).map(|b| matches(&b, &query)).unwrap_or(false) {
                return Some(None);
            }
            if !in_room {
                return None;
            }
            let (_, replies) = self.thread_texts.get(ev.event_id()?)?;
            let mut it = replies.iter().filter(|(_, t)| matches(t, &query));
            let r = if backward { it.next_back() } else { it.next() };
            r.map(|(id, _)| Some(id.clone()))
        };
        let found = order.into_iter().find_map(|i| hit(i).map(|t| (i, t)));
        let thread_hit = found.as_ref().and_then(|f| f.1.clone());
        let found = found.map(|f| f.0);
        let at_start = v.at_start;
        if let Some(s) = self.isearch.as_mut() {
            s.thread_hit = thread_hit;
        }
        let rid = self.current_key();
        match found {
            Some(i) => {
                let v = self.view_mut().unwrap();
                v.selected = Some(v.items[i].unique_id().clone());
                v.ensure_visible = true;
                let s = self.isearch.as_mut().unwrap();
                s.failing = false;
                s.loading = false;
                s.at_beginning = false;
            }
            None => {
                let s = self.isearch.as_mut().unwrap();
                s.failing = true;
                if backward && !at_start {
                    // continue in older history
                    s.loading = true;
                    s.at_beginning = false;
                    self.want_paginate = rid;
                } else {
                    s.loading = false;
                    s.at_beginning = backward && at_start;
                }
            }
        }
    }

    /// New items arrived / pagination finished: continue a pending search.
    pub fn isearch_on_more(&mut self, at_start: bool) {
        if self.isearch.is_none() {
            return;
        }
        self.request_thread_texts();
        let Some(s) = self.isearch.as_mut() else { return };
        if !s.loading {
            return;
        }
        if at_start {
            s.loading = false;
        }
        self.isearch_step(false);
        if let Some(s) = self.isearch.as_mut()
            && s.failing
            && at_start
        {
            s.loading = false;
            s.at_beginning = true;
        }
    }

    fn isearch_exit(&mut self, restore: bool) {
        let Some(s) = self.isearch.take() else { return };
        let q = s.query().to_string();
        if !q.is_empty() {
            self.last_search = q;
        }
        if restore {
            let (sel, scroll, focus) = (s.prev_selected, s.prev_scroll, s.prev_focus);
            if let Some(v) = self.view_mut() {
                v.selected = sel;
                v.scroll = scroll;
            }
            self.focus = focus;
        } else if let Some(reply) = s.thread_hit {
            // the match is in a thread: open it there
            if let Some(root) = self.selected_event().and_then(|e| e.event_id().map(|e| e.to_owned())) {
                self.open_thread(root);
                self.pending_select = Some(reply);
                self.try_pending_select();
            }
        } else if self.view().and_then(|v| v.selected.as_ref()).is_some() {
            self.focus = Focus::Timeline;
        }
    }

    /// Returns true if the key was consumed by the search.
    pub fn isearch_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('s') | KeyCode::Char('r') if ctrl => {
                let backward = key.code == KeyCode::Char('r');
                let empty = self.isearch.as_ref().map(|s| s.query().is_empty()).unwrap_or(true);
                if empty && !self.last_search.is_empty() {
                    let last = self.last_search.clone();
                    if let Some(s) = self.isearch.as_mut() {
                        s.editor.set_text(&last);
                        s.backward = backward;
                    }
                    self.isearch_step(true);
                } else {
                    if let Some(s) = self.isearch.as_mut() {
                        s.backward = backward;
                    }
                    self.isearch_step(false);
                }
                true
            }
            KeyCode::Char('g') if ctrl => {
                // like Emacs: first C-g on a failing search drops the
                // unmatched input, otherwise abort
                let failing = self.isearch.as_ref().map(|s| s.failing && !s.query().is_empty()).unwrap_or(false);
                if failing {
                    if let Some(s) = self.isearch.as_mut() {
                        let mut q = s.query().to_string();
                        q.pop();
                        s.editor.set_text(&q);
                    }
                    self.isearch_step(true);
                } else {
                    self.isearch_exit(true);
                    self.info("Quit");
                }
                true
            }
            KeyCode::Esc => {
                self.isearch_exit(true);
                true
            }
            KeyCode::Enter => {
                self.isearch_exit(false);
                true
            }
            KeyCode::Backspace => {
                if let Some(s) = self.isearch.as_mut() {
                    let mut q = s.query().to_string();
                    q.pop();
                    s.editor.set_text(&q);
                }
                self.isearch_step(true);
                true
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                if let Some(s) = self.isearch.as_mut() {
                    let mut q = s.query().to_string();
                    q.push(c);
                    s.editor.set_text(&q);
                }
                self.isearch_step(true);
                true
            }
            _ => {
                // any other key ends the search at the match, then acts normally
                self.isearch_exit(false);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_case() {
        assert!(matches("Hello World", "world"));
        assert!(!matches("Hello world", "World"));
        assert!(matches("Hello World", "World"));
        assert_eq!(match_ranges("abc ABC abc", "abc"), vec![(0, 3), (4, 7), (8, 11)]);
        assert_eq!(match_ranges("Grüße grüße", "grü"), vec![(0, 4), (8, 12)]);
    }
}
