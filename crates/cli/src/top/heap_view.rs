//! The `H` overlay in `top`: one session's context, entry by entry.

use std::time::Instant;

use agent_gc_core::heap::{Entry, Heap, Kind};
use ratatui::crossterm::event::{KeyCode, KeyEvent};

/// Entries at least this big are what `n`/`N` jump between.
pub const BIG: u32 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    List,
    Jumps,
    Config,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HeapKey {
    Stay,
    Close,
    Refresh,
}

// Read by the renderer and the worker (next commit).
#[allow(dead_code)]
pub struct HeapView {
    pub name: String,
    /// Index of the session in the screen when opened.
    pub row: usize,
    /// Session key, to match a result from the worker.
    pub key: String,
    /// `Ok(None)` while analyzing.
    pub state: Result<Option<Heap>, String>,
    pub since: Instant,
    pub tab: Tab,
    pub sel: usize,
    pub scroll: usize,
    pub filter: String,
    pub filtering: bool,
    pub kind: Option<Kind>,
    pub by_size: bool,
    /// (entry id, raw scroll) of the entry opened with enter.
    pub open: Option<(usize, usize)>,
}

#[allow(dead_code)]
impl HeapView {
    pub fn new(name: String, row: usize, key: String) -> HeapView {
        HeapView {
            name,
            row,
            key,
            state: Ok(None),
            since: Instant::now(),
            tab: Tab::List,
            sel: 0,
            scroll: 0,
            filter: String::new(),
            filtering: false,
            kind: None,
            by_size: false,
            open: None,
        }
    }

    /// The worker's result for this view.
    pub fn loaded(&mut self, r: Result<Heap, String>) {
        self.state = r.map(Some);
        let n = self.visible().len();
        self.sel = self.sel.min(n.saturating_sub(1));
    }

    pub fn heap(&self) -> Option<&Heap> {
        self.state.as_ref().ok().and_then(|h| h.as_ref())
    }

    /// Base then conversation, filtered by text and kind, maybe by size.
    pub fn visible(&self) -> Vec<&Entry> {
        let Some(h) = self.heap() else {
            return vec![];
        };
        let needle = self.filter.to_lowercase();
        let mut v: Vec<&Entry> = h
            .base
            .iter()
            .chain(&h.conversation)
            .filter(|e| self.kind.is_none_or(|k| e.kind == k))
            .filter(|e| needle.is_empty() || e.raw.to_lowercase().contains(&needle))
            .collect();
        if self.by_size {
            v.sort_by_key(|e| std::cmp::Reverse(e.size));
        }
        v
    }

    /// Kinds present, in their declared order.
    fn kinds(&self) -> Vec<Kind> {
        const ORDER: [Kind; 12] = [
            Kind::Unreadable,
            Kind::Instructions,
            Kind::Listing,
            Kind::McpServer,
            Kind::CompactSummary,
            Kind::User,
            Kind::Injected,
            Kind::Assistant,
            Kind::ToolCall,
            Kind::ToolResult,
            Kind::SubagentResult,
            Kind::Image,
        ];
        let Some(h) = self.heap() else {
            return vec![];
        };
        ORDER
            .into_iter()
            .filter(|k| h.base.iter().chain(&h.conversation).any(|e| e.kind == *k))
            .collect()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> HeapKey {
        if let Some((id, scroll)) = self.open {
            let scroll = match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                    self.open = None;
                    return HeapKey::Stay;
                }
                KeyCode::Down | KeyCode::Char('j') => scroll + 1,
                KeyCode::Up | KeyCode::Char('k') => scroll.saturating_sub(1),
                KeyCode::PageDown | KeyCode::Char(' ') => scroll + 20,
                KeyCode::PageUp => scroll.saturating_sub(20),
                KeyCode::Home | KeyCode::Char('g') => 0,
                _ => scroll,
            };
            self.open = Some((id, scroll));
            return HeapKey::Stay;
        }
        if self.filtering {
            match key.code {
                KeyCode::Esc => {
                    self.filter.clear();
                    self.filtering = false;
                }
                KeyCode::Enter => self.filtering = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char(c) => self.filter.push(c),
                _ => {}
            }
            self.sel = 0;
            return HeapKey::Stay;
        }
        let n = self.visible().len();
        let last = n.saturating_sub(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return HeapKey::Close,
            KeyCode::Char('r') => {
                self.state = Ok(None);
                self.since = Instant::now();
                return HeapKey::Refresh;
            }
            KeyCode::Tab => {
                self.tab = match self.tab {
                    Tab::List => Tab::Jumps,
                    Tab::Jumps => Tab::Config,
                    Tab::Config => Tab::List,
                };
            }
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(1),
            KeyCode::PageDown => self.sel = (self.sel + 20).min(last),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(20),
            KeyCode::Home | KeyCode::Char('g') => self.sel = 0,
            KeyCode::End | KeyCode::Char('G') => self.sel = last,
            KeyCode::Enter => {
                if let Some(e) = self.visible().get(self.sel) {
                    self.open = Some((e.id, 0));
                }
            }
            KeyCode::Char('/') => self.filtering = true,
            KeyCode::Char('s') => {
                self.by_size = !self.by_size;
                self.sel = 0;
            }
            KeyCode::Char('f') => {
                let kinds = self.kinds();
                self.kind = match self.kind.and_then(|k| kinds.iter().position(|x| *x == k)) {
                    None => kinds.first().copied(),
                    Some(i) => kinds.get(i + 1).copied(),
                };
                self.sel = 0;
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                let v = self.visible();
                let big = |i: &usize| v[*i].size >= BIG;
                let to = if key.code == KeyCode::Char('n') {
                    (self.sel + 1..v.len()).find(big)
                } else {
                    (0..self.sel).rev().find(big)
                };
                if let Some(i) = to {
                    self.sel = i;
                }
            }
            _ => {}
        }
        HeapKey::Stay
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::top::fixtures::key;

    pub(crate) fn e(id: usize, kind: Kind, label: &str, raw: &str, size: u32) -> Entry {
        Entry {
            id,
            kind,
            label: label.into(),
            turn: Some(1),
            at: None,
            raw: raw.into(),
            size,
            size_exact: false,
            origin: None,
        }
    }

    pub(crate) fn heap() -> Heap {
        Heap {
            ctx_exact: Some(90_000),
            base: vec![e(1, Kind::Listing, "skills (3)", "- a\n- b", 700)],
            conversation: vec![
                e(2, Kind::User, "hi", "Hello there", 5),
                e(3, Kind::ToolCall, "Read /r/a.json", "{}", 20),
                e(4, Kind::ToolResult, "Read /r/a.json", "SCHEMA body", 60_000),
                e(5, Kind::Assistant, "ok", "ok", 30),
                e(6, Kind::ToolResult, "Bash ls", "schema.json\nb", 8_000),
            ],
            ..Heap::default()
        }
    }

    fn view() -> HeapView {
        let mut v = HeapView::new("blog-18".into(), 0, "k".into());
        v.loaded(Ok(heap()));
        v
    }

    fn ids(v: &HeapView) -> Vec<usize> {
        v.visible().iter().map(|e| e.id).collect()
    }

    fn typed(v: &mut HeapView, s: &str) {
        for c in s.chars() {
            v.on_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn filter_matches_raw_text_case_insensitive() {
        let mut v = view();
        assert_eq!(ids(&v), vec![1, 2, 3, 4, 5, 6]);
        v.on_key(key(KeyCode::Char('/')));
        typed(&mut v, "schema");
        assert_eq!(ids(&v), vec![4, 6]);
        v.on_key(key(KeyCode::Enter));
        assert!(!v.filtering);
        assert_eq!(ids(&v), vec![4, 6]);
        v.on_key(key(KeyCode::Char('/')));
        v.on_key(key(KeyCode::Esc));
        assert_eq!(ids(&v).len(), 6);
    }

    #[test]
    fn f_cycles_through_present_kinds_then_off() {
        let mut v = view();
        let mut seen = vec![];
        for _ in 0..6 {
            v.on_key(key(KeyCode::Char('f')));
            seen.push(v.kind);
        }
        assert_eq!(
            seen,
            vec![
                Some(Kind::Listing),
                Some(Kind::User),
                Some(Kind::Assistant),
                Some(Kind::ToolCall),
                Some(Kind::ToolResult),
                None
            ]
        );
        v.kind = Some(Kind::ToolResult);
        assert_eq!(ids(&v), vec![4, 6]);
    }

    #[test]
    fn by_size_sorts_descending() {
        let mut v = view();
        v.on_key(key(KeyCode::Char('s')));
        assert_eq!(ids(&v), vec![4, 6, 1, 5, 3, 2]);
        v.on_key(key(KeyCode::Char('s')));
        assert_eq!(ids(&v)[0], 1);
    }

    #[test]
    fn n_jumps_to_next_big_entry() {
        let mut v = view();
        v.on_key(key(KeyCode::Char('n')));
        assert_eq!(v.visible()[v.sel].id, 4);
        v.on_key(key(KeyCode::Char('n')));
        assert_eq!(v.visible()[v.sel].id, 6);
        v.on_key(key(KeyCode::Char('n')));
        assert_eq!(v.visible()[v.sel].id, 6, "no bigger one after it");
        v.on_key(key(KeyCode::Char('N')));
        assert_eq!(v.visible()[v.sel].id, 4);
    }

    #[test]
    fn enter_opens_and_esc_returns_to_list() {
        let mut v = view();
        v.on_key(key(KeyCode::Down));
        v.on_key(key(KeyCode::Down));
        assert_eq!(v.on_key(key(KeyCode::Enter)), HeapKey::Stay);
        assert_eq!(v.open, Some((3, 0)));
        v.on_key(key(KeyCode::Down));
        assert_eq!(v.open, Some((3, 1)));
        assert_eq!(v.on_key(key(KeyCode::Esc)), HeapKey::Stay);
        assert_eq!(v.open, None);
        assert_eq!(v.sel, 2);
    }

    #[test]
    fn esc_on_list_closes() {
        let mut v = view();
        assert_eq!(v.on_key(key(KeyCode::Esc)), HeapKey::Close);
        let mut v = view();
        assert_eq!(v.on_key(key(KeyCode::Char('q'))), HeapKey::Close);
    }

    #[test]
    fn r_refreshes() {
        let mut v = view();
        assert_eq!(v.on_key(key(KeyCode::Char('r'))), HeapKey::Refresh);
        assert_eq!(v.state, Ok(None));
    }

    #[test]
    fn tab_cycles_list_jumps_config() {
        let mut v = view();
        v.on_key(key(KeyCode::Tab));
        assert_eq!(v.tab, Tab::Jumps);
        v.on_key(key(KeyCode::Tab));
        assert_eq!(v.tab, Tab::Config);
        v.on_key(key(KeyCode::Tab));
        assert_eq!(v.tab, Tab::List);
    }
}
