//! `agent-gc` with no arguments: the token budget screen in the terminal.

use agent_gc_core::engine::Report;
use agent_gc_core::{Flag, Source};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use ratatui::Frame;

/// What the screen asks the engine to do after a key press.
#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    Rescan,
    Toggle {
        install_id: String,
        source_id: String,
        on: bool,
    },
    /// Clean what is safe; `confirm` is set when the user agreed to automatic cleaning.
    Clean {
        confirm: bool,
    },
    /// Put a graveyard entry back.
    Restore {
        id: String,
    },
    /// Switch auto mode (the background service) on or off.
    Auto {
        on: bool,
    },
    /// Allow automatic mode to switch off unused sources too.
    AllowSwitchOff,
    /// Switch off every unused source of one installation.
    SwitchOff {
        install_id: String,
        source_ids: Vec<String>,
    },
}

pub struct Screen {
    pub report: Report,
    pub install: usize,
    pub cursor: usize,
    /// Waiting for y/n before the first cleaning.
    pub asking: bool,
    pub status: String,
    /// Auto mode (the background service) is installed.
    pub auto: bool,
    /// Waiting for y/n before switching auto mode on.
    pub asking_auto: bool,
    /// Waiting for y/n before switching off every unused source.
    pub asking_off: bool,
    /// Waiting for y/n on automatic switch-off, asked of people who
    /// confirmed automatic mode before it could switch sources off.
    pub asking_consent: bool,
}

impl Screen {
    pub fn new(report: Report) -> Screen {
        Screen {
            install: 0,
            cursor: 0,
            asking: false,
            status: String::new(),
            auto: false,
            asking_auto: false,
            asking_off: false,
            asking_consent: needs_switch_off_consent(&report),
            report,
        }
    }

    /// Sources of the shown installation that `o` would switch off.
    pub fn idle(&self) -> Vec<&Source> {
        self.sources().iter().filter(|s| s.idle()).collect()
    }

    pub fn sources(&self) -> &[Source] {
        self.report
            .installs
            .get(self.install)
            .map(|i| i.sources.as_slice())
            .unwrap_or(&[])
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if self.asking_consent {
            self.asking_consent = false;
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Action::AllowSwitchOff,
                _ => {
                    self.status = "Sources are not switched off automatically".into();
                    Action::None
                }
            };
        }
        if self.asking_auto {
            self.asking_auto = false;
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    Action::Auto { on: true }
                }
                _ => {
                    self.status = "Auto mode stays off".into();
                    Action::None
                }
            };
        }
        if self.asking_off {
            self.asking_off = false;
            let install_id = self
                .report
                .installs
                .get(self.install)
                .map(|i| i.install.id.clone());
            return match (key.code, install_id) {
                (KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter, Some(install_id)) => {
                    Action::SwitchOff {
                        install_id,
                        source_ids: self.idle().iter().map(|s| s.id.clone()).collect(),
                    }
                }
                _ => {
                    self.status = "Nothing switched off".into();
                    Action::None
                }
            };
        }
        if self.asking {
            self.asking = false;
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    Action::Clean { confirm: true }
                }
                _ => {
                    self.status = "Nothing cleaned".into();
                    Action::None
                }
            };
        }
        let last = self.sources().len().saturating_sub(1);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => Action::Quit,
            KeyCode::Char('r') => Action::Rescan,
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = (self.cursor + 1).min(last);
                Action::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.cursor = self.cursor.saturating_sub(1);
                Action::None
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.cursor = 0;
                Action::None
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.cursor = last;
                Action::None
            }
            KeyCode::Tab | KeyCode::BackTab => {
                let n = self.report.installs.len().max(1);
                self.install = if key.code == KeyCode::Tab {
                    (self.install + 1) % n
                } else {
                    (self.install + n - 1) % n
                };
                self.cursor = 0;
                Action::None
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                let Some(inst) = self.report.installs.get(self.install) else {
                    return Action::None;
                };
                match inst.sources.get(self.cursor) {
                    Some(src) if src.toggleable => Action::Toggle {
                        install_id: inst.install.id.clone(),
                        source_id: src.id.clone(),
                        on: !src.enabled,
                    },
                    _ => Action::None,
                }
            }
            KeyCode::Char('a') if self.auto => Action::Auto { on: false },
            KeyCode::Char('a') => {
                self.asking_auto = true;
                Action::None
            }
            KeyCode::Char('o') => {
                if self.idle().is_empty() {
                    self.status = "Nothing unused to switch off".into();
                } else {
                    self.asking_off = true;
                }
                Action::None
            }
            KeyCode::Char('u') => match self.report.restorable.first() {
                Some(e) => Action::Restore { id: e.id.clone() },
                None => {
                    self.status = "Nothing to restore".into();
                    Action::None
                }
            },
            KeyCode::Char('c') => {
                if self.report.auto_clean_confirmed {
                    Action::Clean { confirm: false }
                } else {
                    self.asking = true;
                    Action::None
                }
            }
            _ => Action::None,
        }
    }

    /// Keep install and cursor in range after a rescan.
    pub fn replace(&mut self, report: Report) {
        self.report = report;
        self.install = self
            .install
            .min(self.report.installs.len().saturating_sub(1));
        self.cursor = self.cursor.min(self.sources().len().saturating_sub(1));
    }
}

/// Confirmed automatic mode before it could switch sources off: ask again.
fn needs_switch_off_consent(r: &Report) -> bool {
    r.auto_clean_confirmed && !r.auto_switch_off_confirmed
}

pub fn draw(f: &mut Frame, s: &Screen) {
    let off = switched_off_lines(s, f.area().width.max(1) as usize);
    let off_rows = off.len() as u16;
    let [head, list, foot] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(4 + off_rows),
    ])
    .areas(f.area());
    let dim = Style::new().add_modifier(Modifier::DIM);

    let mut header = vec![];
    match s.report.installs.get(s.install) {
        Some(i) => {
            let mut title = vec![Span::styled(
                format!("{:?} · {}", i.install.agent, i.install.label),
                Style::new().add_modifier(Modifier::BOLD),
            )];
            if s.report.installs.len() > 1 {
                title.push(Span::styled(
                    format!("  ({}/{})", s.install + 1, s.report.installs.len()),
                    dim,
                ));
            }
            header.push(Line::from(title));
            header.push(match i.headline {
                Some(t) => Line::from(vec![
                    Span::styled(crate::tokens(t), Style::new().add_modifier(Modifier::BOLD)),
                    Span::raw(" tokens at session start"),
                ]),
                None => Line::styled("Start a Claude session to measure", dim),
            });
            if let Some(w) = i.week_ago {
                header.push(Line::styled(
                    format!("was {} a week ago", crate::tokens(w)),
                    dim,
                ));
            }
        }
        None => header.push(Line::raw("No coding agent found")),
    }
    f.render_widget(Paragraph::new(header), head);

    let items: Vec<ListItem> = s
        .sources()
        .iter()
        .map(|src| {
            let mark = if !src.toggleable {
                "   "
            } else if src.enabled {
                "[x]"
            } else {
                "[ ]"
            };
            let name = if src.id == "other" {
                "system & other"
            } else {
                src.name.as_str()
            };
            let notes = src
                .flags
                .iter()
                .map(flag_text)
                .collect::<Vec<_>>()
                .join(" · ");
            let style = if src.enabled { Style::new() } else { dim };
            let warn = src
                .flags
                .iter()
                .any(|f| !matches!(f, Flag::Unused { .. } | Flag::Remote));
            ListItem::new(Line::from(vec![
                Span::styled(format!("{mark} {name:<32.32} "), style),
                Span::styled(format!("{:>6}  ", token_cell(src)), dim),
                Span::styled(
                    notes,
                    if warn {
                        Style::new().fg(Color::Yellow)
                    } else {
                        dim
                    },
                ),
            ]))
        })
        .collect();
    let mut state =
        ListState::default().with_selected((!s.sources().is_empty()).then_some(s.cursor));
    f.render_stateful_widget(
        List::new(items)
            .highlight_symbol("> ")
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        list,
        &mut state,
    );

    let auto: Vec<_> = s.report.garbage.iter().filter(|g| g.auto).collect();
    let auto_bytes: u64 = auto.iter().map(|g| g.bytes).sum();
    let c = &s.report.cleaned_today;
    let line1 = if s.asking_consent {
        Line::styled(
            "Automatic mode can now also switch off plugins, skills and MCP servers unused for 30 days (undo: u). Allow? y/n",
            Style::new().fg(Color::Yellow),
        )
    } else if s.asking_off {
        let idle = s.idle();
        Line::styled(
            format!(
                "Switch off {} unused (≈{})? y/n",
                idle.len(),
                crate::tokens(idle.iter().map(|x| x.tokens).sum())
            ),
            Style::new().fg(Color::Yellow),
        )
    } else if s.asking_auto {
        Line::styled(
            "Clean, switch off unused sources in background, at login too? y/n",
            Style::new().fg(Color::Yellow),
        )
    } else if s.asking {
        Line::styled(
            "Clean and switch off unused sources automatically from now on? y/n",
            Style::new().fg(Color::Yellow),
        )
    } else if !s.status.is_empty() {
        Line::raw(s.status.clone())
    } else if let Some(first) = s.report.clean_errors.first() {
        Line::styled(
            format!("Could not clean {}: {first}", s.report.clean_errors.len()),
            Style::new().fg(Color::Yellow),
        )
    } else if !s.report.auto_clean_confirmed {
        Line::raw(format!(
            "Can clean {}, {} items",
            crate::bytes(auto_bytes),
            auto.len()
        ))
    } else if c.bytes > 0 || c.held > 0 || c.processes > 0 || c.worktrees > 0 || c.sources > 0 {
        let off = if c.sources > 0 {
            format!(
                ", switched off {} · ≈{}",
                c.sources,
                crate::tokens(c.tokens)
            )
        } else {
            String::new()
        };
        Line::raw(format!(
            "Cleaned today: {}, {} processes, {} worktrees{off}{}",
            crate::bytes(c.bytes + c.held),
            c.processes,
            c.worktrees,
            restorable(s)
        ))
    } else if !s.report.restorable.is_empty() {
        Line::raw(restorable(s).trim_start_matches(" · ").to_string())
    } else {
        Line::styled("Nothing to clean today", dim)
    };
    let help = Line::styled("↑↓ space on/off  o unused off  tab install", dim);
    let help2 = Line::styled(
        format!(
            "c clean  u undo  a auto:{}  r rescan  q quit",
            if s.auto { "on" } else { "off" }
        ),
        dim,
    );
    let mut lines = vec![Line::raw(""), line1];
    lines.extend(off.into_iter().map(Line::raw));
    lines.extend([help, help2]);
    f.render_widget(Paragraph::new(lines), foot);
}

/// Every context source Agent GC switched off, apart from files and
/// helpers (easy to miss otherwise), packed into lines of `width`.
fn switched_off_lines(s: &Screen, width: usize) -> Vec<String> {
    let names: Vec<String> = s
        .report
        .restorable
        .iter()
        .filter_map(|e| {
            let src = e.source.as_ref()?;
            let name = e.label.rsplit_once(" · ").map_or(e.label.as_str(), |l| l.0);
            Some(format!("{name} · {}", crate::tokens(src.tokens)))
        })
        .collect();
    let mut lines: Vec<String> = vec![];
    if names.is_empty() {
        return lines;
    }
    let mut cur = "Switched off automatically:".to_string();
    for (i, name) in names.iter().enumerate() {
        let piece = format!(" {name}{}", if i + 1 < names.len() { "," } else { "" });
        if cur.chars().count() + piece.chars().count() > width && !cur.trim().is_empty() {
            lines.push(std::mem::take(&mut cur));
            cur = format!(" {}", piece.trim_start());
        } else {
            cur.push_str(&piece);
        }
    }
    lines.push(cur);
    lines
}

fn restorable(s: &Screen) -> String {
    match s.report.restorable.first() {
        None => String::new(),
        Some(e) => format!(
            " · {} restorable, u puts back {}",
            s.report.restorable.len(),
            restorable_label(e)
        ),
    }
}

/// A context source reads "switched off · meshy · 16k"; anything else
/// keeps its label.
fn restorable_label(e: &agent_gc_core::gc::graveyard::Entry) -> String {
    match &e.source {
        Some(src) => {
            let name = e.label.rsplit_once(" · ").map_or(e.label.as_str(), |l| l.0);
            format!("switched off · {name} · {}", crate::tokens(src.tokens))
        }
        None => e.label.clone(),
    }
}

/// Run the screen until the user quits. Scans happen on the calling thread;
/// the screen says so while they run.
pub fn run(engine: &agent_gc_core::engine::Engine) -> anyhow::Result<()> {
    use ratatui::crossterm::event::{self, Event, KeyEventKind};
    let mut terminal = ratatui::init();
    let result = (|| -> anyhow::Result<()> {
        terminal.draw(|f| f.render_widget(Paragraph::new("Scanning…"), f.area()))?;
        let mut screen = Screen::new(engine.scan());
        let setup = crate::service::setup(engine.store.root().to_path_buf())?;
        screen.auto = crate::service::status(&crate::service::System, &setup).installed;
        loop {
            terminal.draw(|f| draw(f, &screen))?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            let action = screen.on_key(key);
            let busy = |screen: &mut Screen,
                        msg: &str,
                        terminal: &mut ratatui::DefaultTerminal|
             -> anyhow::Result<()> {
                screen.status = msg.to_string();
                terminal.draw(|f| draw(f, screen))?;
                Ok(())
            };
            match action {
                Action::None => {}
                Action::Quit => return Ok(()),
                Action::Rescan => {
                    busy(&mut screen, "Scanning…", &mut terminal)?;
                    screen.replace(engine.scan());
                    screen.status.clear();
                }
                Action::Toggle {
                    install_id,
                    source_id,
                    on,
                } => {
                    busy(&mut screen, "Saving…", &mut terminal)?;
                    let msg = match engine.set_enabled(&install_id, &source_id, on) {
                        Ok(()) => format!(
                            "{} {} — takes effect in new sessions",
                            source_id,
                            if on { "on" } else { "off" }
                        ),
                        Err(e) => format!("Could not switch {source_id}: {e:#}"),
                    };
                    screen.replace(engine.scan());
                    screen.status = msg;
                }
                Action::Clean { confirm } => {
                    busy(&mut screen, "Cleaning…", &mut terminal)?;
                    let result = if confirm {
                        engine.confirm_auto_clean()
                    } else {
                        engine.clean_auto()
                    };
                    let msg = match result {
                        Ok(s) if s.errors.is_empty() => format!(
                            "Freed {}, kept {} to put back (u), {} processes, {} worktrees",
                            crate::bytes(s.bytes),
                            crate::bytes(s.held),
                            s.processes,
                            s.worktrees
                        ),
                        Ok(s) => format!(
                            "Cleaned {}; skipped {}: {}",
                            crate::bytes(s.bytes),
                            s.errors.len(),
                            s.errors[0]
                        ),
                        Err(e) => format!("Cleaning failed: {e:#}"),
                    };
                    screen.replace(engine.scan());
                    screen.status = msg;
                }
                Action::AllowSwitchOff => {
                    let msg = match engine.confirm_auto_switch_off() {
                        Ok(()) => "Unused sources will be switched off automatically".into(),
                        Err(e) => format!("Could not save: {e:#}"),
                    };
                    screen.replace(engine.scan());
                    screen.status = msg;
                }
                Action::SwitchOff {
                    install_id,
                    source_ids,
                } => {
                    busy(&mut screen, "Saving…", &mut terminal)?;
                    let r = engine.switch_off(&install_id, &source_ids);
                    let msg = match r.errors.first() {
                        None => format!(
                            "Switched off {}; space turns any back on — takes effect in new sessions",
                            r.done.len()
                        ),
                        Some(e) => format!(
                            "Switched off {}; could not {}: {e}",
                            r.done.len(),
                            r.errors.len()
                        ),
                    };
                    screen.replace(engine.scan());
                    screen.status = msg;
                }
                Action::Auto { on } => {
                    busy(&mut screen, "Switching auto mode…", &mut terminal)?;
                    let result = if on {
                        crate::service::find_exe(std::env::var("PATH").ok().as_deref())
                            .ok_or_else(|| {
                                anyhow::anyhow!("install agent-gc for good first (brew or npm -g)")
                            })
                            .and_then(|exe| {
                                crate::set_auto(engine, &crate::service::System, &setup, &exe)
                                    .map(|_| ())
                            })
                    } else {
                        crate::service::uninstall(&crate::service::System, &setup).map(|_| ())
                    };
                    let msg = match result {
                        Ok(()) if on => {
                            "Auto mode on: cleaning follows your agents in the background".into()
                        }
                        Ok(()) => "Auto mode off".into(),
                        Err(e) => format!("Could not switch auto mode: {e:#}"),
                    };
                    screen.auto = crate::service::status(&crate::service::System, &setup).installed;
                    screen.replace(engine.scan());
                    screen.status = msg;
                }
                Action::Restore { id } => {
                    busy(&mut screen, "Restoring…", &mut terminal)?;
                    let msg = match engine.restore(&id) {
                        Ok(e) => format!("Put back {}", e.original),
                        Err(e) => format!("Could not restore: {e:#}"),
                    };
                    screen.replace(engine.scan());
                    screen.status = msg;
                }
            }
        }
    })();
    ratatui::restore();
    result
}

pub fn flags_text(flags: &[Flag]) -> String {
    flags.iter().map(flag_text).collect::<Vec<_>>().join(", ")
}

pub fn flag_text(f: &Flag) -> String {
    match f {
        Flag::Duplicate => "duplicate".into(),
        Flag::NotConnecting => "not connecting".into(),
        Flag::Unused { days } => format!("unused {days} days"),
        Flag::LoadedWhileDisabled => "loaded while disabled".into(),
        Flag::Remote => "remote".into(),
    }
}

/// Token cost of a row; `≈` only when it is an estimate.
fn token_cell(src: &Source) -> String {
    if src.approx {
        format!("≈{}", crate::tokens(src.tokens))
    } else {
        crate::tokens(src.tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_gc_core::engine::{CleanedSummary, InstallReport};
    use agent_gc_core::{AgentKind, GarbageItem, GarbageKind, Installation, SourceKind};
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};

    #[test]
    fn flags_text_is_human_readable() {
        assert_eq!(flags_text(&[]), "");
        assert_eq!(
            flags_text(&[Flag::LoadedWhileDisabled, Flag::Duplicate]),
            "loaded while disabled, duplicate"
        );
        assert_eq!(flags_text(&[Flag::Unused { days: 30 }]), "unused 30 days");
    }

    #[test]
    fn tui_row_marks_only_estimates() {
        let mut s = src("meshy", 19_000, true, true);
        s.approx = false;
        assert!(!token_cell(&s).contains('≈'));
        s.approx = true;
        assert!(token_cell(&s).starts_with('≈'));
    }

    fn src(id: &str, tokens: u32, enabled: bool, toggleable: bool) -> Source {
        Source {
            id: id.into(),
            kind: SourceKind::Plugin,
            name: id.into(),
            tokens,
            approx: true,
            enabled,
            toggleable,
            flags: vec![],
            last_used: None,
            scope: Default::default(),
        }
    }

    fn inst(label: &str, sources: Vec<Source>) -> InstallReport {
        InstallReport {
            install: Installation {
                agent: AgentKind::Claude,
                id: format!("claude:{label}"),
                config_dir: label.into(),
                label: label.into(),
            },
            headline: Some(55000),
            week_ago: Some(61000),
            trend: vec![],
            sources,
        }
    }

    fn report(confirmed: bool) -> Report {
        Report {
            installs: vec![
                inst(
                    "~/.claude-personal",
                    vec![
                        src("meshy", 14000, true, true),
                        src("ccg", 10000, false, true),
                        src("other", 5000, true, false),
                    ],
                ),
                inst("~/.claude", vec![src("serena", 3000, true, true)]),
            ],
            garbage: vec![GarbageItem {
                kind: GarbageKind::TmpDir,
                id: "/tmp/x".into(),
                label: "x".into(),
                bytes: 6_700_000,
                auto: true,
            }],
            cleaned_today: CleanedSummary::default(),
            auto_clean_confirmed: confirmed,
            auto_switch_off_confirmed: confirmed,
            clean_errors: vec![],
            restorable: vec![],
            repo_budgets: vec![],
        }
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    #[test]
    fn space_toggles_the_selected_source() {
        let mut s = Screen::new(report(true));
        assert_eq!(
            s.on_key(key(KeyCode::Char(' '))),
            Action::Toggle {
                install_id: "claude:~/.claude-personal".into(),
                source_id: "meshy".into(),
                on: false
            }
        );
        s.on_key(key(KeyCode::Down));
        assert_eq!(
            s.on_key(key(KeyCode::Char(' '))),
            Action::Toggle {
                install_id: "claude:~/.claude-personal".into(),
                source_id: "ccg".into(),
                on: true
            }
        );
    }

    #[test]
    fn fixed_rows_cannot_be_toggled() {
        let mut s = Screen::new(report(true));
        s.on_key(key(KeyCode::End));
        assert_eq!(s.cursor, 2);
        assert_eq!(s.on_key(key(KeyCode::Char(' '))), Action::None);
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.cursor, 2, "cursor stays on the last row");
        s.on_key(key(KeyCode::Up));
        s.on_key(key(KeyCode::Char('k')));
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.cursor, 0);
    }

    #[test]
    fn tab_switches_install_and_resets_cursor() {
        let mut s = Screen::new(report(true));
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Tab));
        assert_eq!((s.install, s.cursor), (1, 0));
        assert_eq!(s.sources()[0].id, "serena");
        s.on_key(key(KeyCode::Tab));
        assert_eq!(s.install, 0);
    }

    #[test]
    fn first_clean_asks_before_acting() {
        let mut s = Screen::new(report(false));
        assert_eq!(s.on_key(key(KeyCode::Char('c'))), Action::None);
        assert!(s.asking);
        assert_eq!(s.on_key(key(KeyCode::Char('n'))), Action::None);
        assert!(!s.asking);
        s.on_key(key(KeyCode::Char('c')));
        assert_eq!(
            s.on_key(key(KeyCode::Char('y'))),
            Action::Clean { confirm: true }
        );

        let mut s = Screen::new(report(true));
        assert_eq!(
            s.on_key(key(KeyCode::Char('c'))),
            Action::Clean { confirm: false }
        );
    }

    #[test]
    fn quit_and_rescan_keys() {
        let mut s = Screen::new(report(true));
        assert_eq!(s.on_key(key(KeyCode::Char('r'))), Action::Rescan);
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), Action::Quit);
        assert_eq!(s.on_key(key(KeyCode::Esc)), Action::Quit);
    }

    #[test]
    fn replace_keeps_cursor_in_range() {
        let mut s = Screen::new(report(true));
        s.on_key(key(KeyCode::End));
        let mut smaller = report(true);
        smaller.installs[0].sources.truncate(1);
        s.replace(smaller);
        assert_eq!(s.cursor, 0);
    }

    fn screen_text(s: &Screen) -> String {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(72, 16)).unwrap();
        term.draw(|f| draw(f, s)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    #[test]
    fn render_shows_headline_rows_and_help() {
        let text = screen_text(&Screen::new(report(false)));
        for want in [
            "Claude · ~/.claude-personal",
            "55k tokens at session start",
            "was 61k a week ago",
            "[x] meshy",
            "[ ] ccg",
            "≈14k",
            "Can clean 6.7 MB, 1 items",
            "q quit",
            "tab install",
            "o unused off",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
    }

    #[test]
    fn render_shows_confirmation_question() {
        let mut s = Screen::new(report(false));
        s.on_key(key(KeyCode::Char('c')));
        assert!(
            screen_text(&s).contains("switch off unused sources automatically from now on? y/n")
        );
    }

    #[test]
    fn u_restores_newest() {
        let mut s = Screen::new(report(true));
        assert_eq!(s.on_key(key(KeyCode::Char('u'))), Action::None);
        assert_eq!(s.status, "Nothing to restore");
        let entry = |id: &str| agent_gc_core::gc::graveyard::Entry {
            id: id.into(),
            kind: GarbageKind::TmpDir,
            original: format!("/tmp/{id}"),
            label: format!("temp files · {id}"),
            bytes: 1,
            at: agent_gc_core::chrono::Utc::now(),
            expires: agent_gc_core::chrono::Utc::now(),
            locks: vec![],
            spared: false,
            pid: None,
            sessions: vec![],
            source: None,
        };
        s.report.restorable = vec![entry("new"), entry("old")];
        s.status.clear();
        assert_eq!(
            s.on_key(key(KeyCode::Char('u'))),
            Action::Restore { id: "new".into() }
        );
        assert!(
            screen_text(&s).contains("2 restorable"),
            "{}",
            screen_text(&s)
        );
    }

    #[test]
    fn context_source_restorable_row_reads_switched_off() {
        let mut s = Screen::new(report(true));
        s.report.restorable = vec![agent_gc_core::gc::graveyard::Entry {
            id: "src1".into(),
            kind: GarbageKind::ContextSource,
            original: "source:claude:~/.claude-personal#meshy".into(),
            label: "meshy · 16k tokens".into(),
            bytes: 0,
            at: agent_gc_core::chrono::Utc::now(),
            expires: agent_gc_core::chrono::Utc::now(),
            locks: vec![],
            spared: false,
            pid: None,
            sessions: vec![],
            source: Some(agent_gc_core::gc::graveyard::SourceRef {
                install: "claude:~/.claude-personal".into(),
                id: "meshy".into(),
                tokens: 16000,
            }),
        }];
        assert!(
            screen_text(&s).contains("switched off · meshy · 16k"),
            "{}",
            screen_text(&s)
        );
    }

    #[test]
    fn every_switched_off_source_is_listed_apart_from_files() {
        let mut s = Screen::new(report(true));
        let entry = |id: &str, tokens: Option<u32>| agent_gc_core::gc::graveyard::Entry {
            id: id.into(),
            kind: if tokens.is_some() {
                GarbageKind::ContextSource
            } else {
                GarbageKind::TmpDir
            },
            original: format!("/x/{id}"),
            label: match tokens {
                Some(t) => format!("{id} · {}k tokens", t / 1000),
                None => format!("temp files · {id}"),
            },
            bytes: 1,
            at: agent_gc_core::chrono::Utc::now(),
            expires: agent_gc_core::chrono::Utc::now(),
            locks: vec![],
            spared: false,
            pid: None,
            sessions: vec![],
            source: tokens.map(|t| agent_gc_core::gc::graveyard::SourceRef {
                install: "claude:~/.claude".into(),
                id: format!("plugin:{id}"),
                tokens: t,
            }),
        };
        s.report.restorable = vec![
            entry("tmp1", None),
            entry("meshy", Some(16000)),
            entry("serena", Some(4000)),
            entry("figma", Some(9000)),
        ];
        let text = screen_text(&s);
        assert!(
            text.contains("Switched off automatically: meshy · 16k, serena · 4k, figma · 9k"),
            "{text}"
        );
    }

    #[test]
    fn cleaned_today_counts_switched_off_sources() {
        let mut s = Screen::new(report(true));
        s.report.cleaned_today.sources = 2;
        s.report.cleaned_today.tokens = 20000;
        assert!(
            screen_text(&s).contains("switched off 2 · ≈20k"),
            "{}",
            screen_text(&s)
        );
    }

    #[test]
    fn a_toggles_auto() {
        let mut s = Screen::new(report(true));
        assert_eq!(s.on_key(key(KeyCode::Char('a'))), Action::None);
        assert!(screen_text(&s).contains("switch off unused sources in background"));
        assert!(screen_text(&s).contains("at login too? y/n"));
        assert_eq!(s.on_key(key(KeyCode::Char('n'))), Action::None);
        assert!(screen_text(&s).contains("a auto:off"));
        s.on_key(key(KeyCode::Char('a')));
        assert_eq!(s.on_key(key(KeyCode::Char('y'))), Action::Auto { on: true });
        s.auto = true;
        assert_eq!(
            s.on_key(key(KeyCode::Char('a'))),
            Action::Auto { on: false }
        );
    }

    #[test]
    fn o_switches_off_every_unused_source_after_asking() {
        let mut s = Screen::new(report(true));
        assert_eq!(s.on_key(key(KeyCode::Char('o'))), Action::None);
        assert_eq!(s.status, "Nothing unused to switch off");
        let unused = vec![Flag::Unused { days: 30 }];
        s.report.installs[0].sources[0].flags = unused.clone(); // meshy, on
        s.report.installs[0].sources[1].flags = unused.clone(); // ccg, already off
        s.report.installs[0].sources[2].flags = unused; // fixed row
        s.status.clear();
        assert_eq!(s.on_key(key(KeyCode::Char('o'))), Action::None);
        assert!(
            screen_text(&s).contains("Switch off 1 unused (≈14k)? y/n"),
            "{}",
            screen_text(&s)
        );
        assert_eq!(s.on_key(key(KeyCode::Char('n'))), Action::None);
        assert_eq!(s.status, "Nothing switched off");
        s.on_key(key(KeyCode::Char('o')));
        assert_eq!(
            s.on_key(key(KeyCode::Char('y'))),
            Action::SwitchOff {
                install_id: "claude:~/.claude-personal".into(),
                source_ids: vec!["meshy".into()],
            }
        );
    }

    #[test]
    fn switch_off_consent_is_asked_only_of_old_confirmations() {
        let ask = |clean: bool, off: bool| {
            let mut r = report(clean);
            r.auto_switch_off_confirmed = off;
            Screen::new(r).asking_consent
        };
        assert!(ask(true, false));
        assert!(!ask(true, true));
        assert!(!ask(false, false));
        let mut r = report(true);
        r.auto_switch_off_confirmed = false;
        let mut s = Screen::new(r.clone());
        assert_eq!(s.on_key(key(KeyCode::Char('y'))), Action::AllowSwitchOff);
        assert!(!s.asking_consent);
        let mut s = Screen::new(r);
        assert_eq!(s.on_key(key(KeyCode::Char('n'))), Action::None);
        assert!(!s.asking_consent);
    }

    #[test]
    fn empty_report_does_not_panic() {
        let mut s = Screen::new(Report {
            installs: vec![],
            garbage: vec![],
            cleaned_today: CleanedSummary::default(),
            auto_clean_confirmed: false,
            auto_switch_off_confirmed: false,
            clean_errors: vec![],
            restorable: vec![],
            repo_budgets: vec![],
        });
        assert!(s.sources().is_empty());
        assert_eq!(s.on_key(key(KeyCode::Char(' '))), Action::None);
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Tab));
    }
}
