//! Drawing the `top` screen: header, columns, tree rows, status and help.

use super::screen::{key_of, running, Kind, Shown, TopScreen};
use std::path::Path;

use agent_gc_core::chrono::{DateTime, Utc};
use agent_gc_core::top::snapshot::Load;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use ratatui::Frame;

/// Narrowest the SESSION / AGENT column gets before columns are dropped.
const MIN_NAME: usize = 24;
/// Widest the SESSION / AGENT column gets, so stats stay near the names.
const MAX_NAME: usize = 60;
/// Context tokens per bar cell; the bar has 8 cells.
const PER_CELL: u64 = 64_000;

fn fit(s: &str, w: usize) -> String {
    let mut out: String = s.chars().take(w).collect();
    let n = out.chars().count();
    out.extend(std::iter::repeat_n(' ', w - n));
    out
}

pub(super) fn tilde(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(rest) if !home.as_os_str().is_empty() => format!("~/{}", rest.display()),
        _ => p.display().to_string(),
    }
}

fn bar(ctx: Option<u32>) -> String {
    const PART: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let eighths = (u64::from(ctx.unwrap_or(0)) * 8 / PER_CELL).min(64) as usize;
    fit(
        &format!("{}{}", "█".repeat(eighths / 8), PART[eighths % 8]),
        8,
    )
}

fn signed(n: i64) -> String {
    let t = crate::tokens(n.unsigned_abs().min(u64::from(u32::MAX)) as u32);
    if n < 0 {
        format!("-{t}")
    } else {
        format!("+{t}")
    }
}

fn ago(t: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(t) = t else { return "—".into() };
    let s = (now - t).num_seconds().max(0);
    match s {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// Which optional columns fit, and the width left for SESSION / AGENT.
struct Cols {
    growth: bool,
    cmp: bool,
    model: bool,
    name: usize,
}

impl Cols {
    // Widths with their leading space: CTX 15, +10m 7, STATE 8, CMP 4, MODEL 10, AGO 5.
    fn of(width: usize, want_name: usize) -> Cols {
        let mut c = Cols {
            growth: true,
            cmp: true,
            model: true,
            name: 0,
        };
        for drop in 0..=3 {
            match drop {
                1 => c.model = false,
                2 => c.cmp = false,
                3 => c.growth = false,
                _ => {}
            }
            let fixed = 15
                + 8
                + 5
                + [c.growth, c.cmp, c.model]
                    .iter()
                    .zip([7, 4, 10])
                    .map(|(on, w)| if *on { w } else { 0 })
                    .sum::<usize>();
            let room = width.saturating_sub(fixed);
            c.name = want_name.clamp(MIN_NAME, MAX_NAME).min(room);
            if room >= MIN_NAME {
                break;
            }
        }
        c
    }

    #[allow(clippy::too_many_arguments)]
    fn line<'a>(
        &self,
        name: String,
        ctx: String,
        bar: String,
        ctx_style: Style,
        growth: String,
        state: String,
        cmp: String,
        model: String,
        ago: String,
    ) -> Vec<Span<'a>> {
        let mut v = vec![
            Span::raw(fit(&name, self.name)),
            Span::styled(format!(" {ctx:>5} {bar}"), ctx_style),
        ];
        if self.growth {
            v.push(Span::raw(format!(" {growth:>6}")));
        }
        v.push(Span::raw(format!(" {}", fit(&state, 7))));
        if self.cmp {
            v.push(Span::raw(format!(" {cmp:>3}")));
        }
        if self.model {
            v.push(Span::raw(format!(" {}", fit(&model, 9))));
        }
        v.push(Span::raw(format!(" {ago:>4}")));
        v
    }
}

fn load_style(l: Load) -> Style {
    match l {
        Load::Normal => Style::new(),
        Load::Warn => Style::new().fg(Color::Yellow),
        Load::Alert => Style::new().fg(Color::Red),
    }
}

fn stat_cells(
    st: &agent_gc_core::top::snapshot::TranscriptStatsView,
    now: DateTime<Utc>,
) -> (String, String, String, String, String) {
    (
        st.ctx_tokens.map_or("—".into(), crate::tokens),
        bar(st.ctx_tokens),
        st.compactions.map_or("…".into(), |n| n.to_string()),
        st.model.as_deref().map_or("—".into(), |m| {
            m.trim_start_matches("claude-").to_string()
        }),
        ago(st.last_activity, now),
    )
}

pub fn draw(f: &mut Frame, s: &TopScreen) {
    let [head, cols_area, list, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(3),
    ])
    .areas(f.area());
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let live: Vec<&Shown> = s
        .sessions
        .iter()
        .filter(|x| x.gone_since.is_none() && (s.show_service || !x.row.service))
        .collect();
    let agents: usize = live.iter().map(|x| running(&x.row.agents)).sum();
    let hidden = s.sessions.iter().filter(|x| x.row.service).count();
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let title = format!(
        "agent-gc top · {} · {} running",
        plural(live.len(), "session"),
        plural(agents, "agent")
    );
    let keys = if s.show_service || hidden == 0 {
        "h service  q quit".to_string()
    } else {
        format!("h service ({hidden})  q quit")
    };
    let gap = usize::from(head.width).saturating_sub(title.chars().count() + keys.chars().count());
    let mut header = vec![Span::styled(title, bold)];
    if gap >= 2 {
        header.push(Span::styled(format!("{}{keys}", " ".repeat(gap)), dim));
    }
    f.render_widget(Paragraph::new(Line::from(header)), head);

    if let Some((title, lines)) = &s.tail {
        let mut text = vec![Line::styled(format!("tail of {title} · esc closes"), bold)];
        text.extend(lines.iter().map(|l| Line::raw(l.clone())));
        f.render_widget(Paragraph::new(text), cols_area.union(list));
    } else {
        draw_tree(f, s, cols_area, list);
    }

    let status = match &s.input {
        Some(i) => Line::from(vec![
            Span::styled(
                format!(
                    "to {}: ",
                    s.sessions
                        .iter()
                        .find(|x| key_of(&x.row) == i.key)
                        .map_or("?", |x| x.row.name.as_str())
                ),
                dim,
            ),
            Span::raw(format!("{}▏", i.buf)),
        ]),
        None => Line::raw(s.status.clone()),
    };
    let help = if s.input.is_some() {
        "enter send · esc cancel"
    } else {
        "enter go to · s send · c /compact · ←/→ fold/unfold · ↑↓ move"
    };
    f.render_widget(
        Paragraph::new(vec![
            Line::styled("─".repeat(usize::from(foot.width)), dim),
            status,
            Line::styled(help, dim),
        ]),
        foot,
    );
}

const HEADER: &str = "SESSION / AGENT";

fn session_name(s: &TopScreen, shown: &Shown, arrow: &str) -> String {
    let row = &shown.row;
    let mark = if row.approximate { "≈" } else { "" };
    format!(
        "{arrow} {mark}{:<12} {}",
        row.name,
        tilde(&row.cwd, &s.home)
    )
}

fn agent_name(a: &agent_gc_core::top::snapshot::AgentRow, prefix: &str) -> String {
    let id: String = a.id.chars().take(8).collect();
    format!("{prefix}{id} {:<15} {}", a.agent_type, a.description)
}

fn done_name(n: usize) -> String {
    format!("    +{n} done")
}

fn draw_tree(
    f: &mut Frame,
    s: &TopScreen,
    cols_area: ratatui::layout::Rect,
    list: ratatui::layout::Rect,
) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let rows = s.rows();
    let want_name = rows
        .iter()
        .map(|r| match &r.kind {
            Kind::Session => {
                let shown = &s.sessions[r.si];
                let arrow = if s.folded.contains(&key_of(&shown.row)) {
                    "▶"
                } else {
                    "▼"
                };
                session_name(s, shown, arrow).chars().count()
            }
            Kind::Agent(a, prefix) => agent_name(a, prefix).chars().count(),
            Kind::Done(n) => done_name(*n).chars().count(),
        })
        .chain([HEADER.chars().count()])
        .max()
        .unwrap_or(0);
    let c = Cols::of(usize::from(list.width), want_name);
    f.render_widget(
        Paragraph::new(Line::from(c.line(
            HEADER.into(),
            "CTX".into(),
            fit("", 8),
            Style::new(),
            "+10m".into(),
            "STATE".into(),
            "CMP".into(),
            "MODEL".into(),
            "AGO".into(),
        )))
        .style(dim),
        cols_area,
    );
    let items: Vec<ListItem> = rows
        .iter()
        .map(|r| {
            let shown = &s.sessions[r.si];
            let line = match &r.kind {
                Kind::Session => {
                    let row = &shown.row;
                    let arrow = if s.folded.contains(&key_of(row)) {
                        "▶"
                    } else {
                        "▼"
                    };
                    let name = session_name(s, shown, arrow);
                    let state = if shown.gone_since.is_some() {
                        "gone".to_string()
                    } else {
                        row.status.clone().unwrap_or_else(|| "?".into())
                    };
                    let (ctx, bar, cmp, model, ago) = stat_cells(&row.stats, s.now);
                    let growth = row.growth_10m.map_or("—".into(), signed);
                    Line::from(c.line(
                        name,
                        ctx,
                        bar,
                        load_style(row.load),
                        growth,
                        state,
                        cmp,
                        model,
                        ago,
                    ))
                }
                Kind::Agent(a, prefix) => {
                    let name = agent_name(a, prefix);
                    let state = if a.finished { "done" } else { "running" };
                    let (ctx, bar, cmp, model, ago) = stat_cells(&a.stats, s.now);
                    Line::from(c.line(
                        name,
                        ctx,
                        bar,
                        load_style(a.load),
                        "—".into(),
                        state.into(),
                        cmp,
                        model,
                        ago,
                    ))
                }
                Kind::Done(n) => Line::styled(done_name(*n), dim),
            };
            if shown.gone_since.is_some() {
                ListItem::new(line).style(Style::new().fg(Color::DarkGray))
            } else {
                ListItem::new(line)
            }
        })
        .collect();
    let mut state = ListState::default().with_selected((!rows.is_empty()).then(|| s.cursor(&rows)));
    f.render_stateful_widget(
        List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        list,
        &mut state,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::fixtures::*;
    use crate::top::TopAction;
    use ratatui::crossterm::event::KeyCode;

    #[test]
    fn renders_tree_with_ctx_and_status() {
        let s = TopScreen::new(two(), t0());
        let t = text(&s);
        for want in [
            "emcd-18",
            "712k",
            "idle",
            "busy",
            "└ ac9ed17e",
            "Geo gap",
            "personal-46",
            "SESSION / AGENT",
            "CTX",
            "MODEL",
            "opus-5-5",
            "+40k",
            "3m",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
    }

    #[test]
    fn unknown_ctx_and_compactions_show_placeholders() {
        let mut rows = two();
        rows[1].stats.ctx_tokens = None;
        rows[1].stats.compactions = None;
        let t = text(&TopScreen::new(rows, t0()));
        let line = t.lines().find(|l| l.contains("personal-46")).unwrap();
        assert!(line.contains('—'), "{line}");
        assert!(line.contains('…'), "{line}");
    }

    #[test]
    fn narrow_terminal_drops_model_then_cmp() {
        let s = TopScreen::new(two(), t0());
        let t = text_at(&s, 70);
        assert!(!t.contains("MODEL"), "{t}");
        assert!(t.contains("CTX"), "{t}");
        let t = text_at(&s, 60);
        assert!(!t.contains("CMP"), "{t}");
    }

    fn col_of(t: &str, line_has: &str, val: &str) -> usize {
        let line = t.lines().find(|l| l.contains(line_has)).unwrap();
        let byte = line.find(val).unwrap_or_else(|| panic!("{val} in {line}"));
        line[..byte].chars().count()
    }

    #[test]
    fn stats_sit_next_to_names_on_wide_terminal() {
        let s = TopScreen::new(two(), t0());
        let t = text_at(&s, 200);
        assert!(col_of(&t, "emcd-18", "712k") < 90, "{t}");
    }

    #[test]
    fn long_names_capped_at_60() {
        let desc = "x".repeat(120);
        let rows = vec![session(
            "emcd-18",
            11,
            712_000,
            "idle",
            vec![agent("ac9ed17e", &desc, false)],
        )];
        let t = text_at(&TopScreen::new(rows, t0()), 200);
        assert!(col_of(&t, "ac9ed17e", "130k") <= 61 + 1, "{t}");
    }

    #[test]
    fn tail_view_shows_lines_and_esc_closes() {
        let mut s = TopScreen::new(two(), t0());
        s.tail = Some(("ac9ed17e".into(), vec!["assistant Bash ls -la".into()]));
        assert!(text(&s).contains("assistant Bash ls -la"));
        assert_eq!(s.on_key(key(KeyCode::Esc)), TopAction::None);
        assert!(s.tail.is_none());
        assert!(text(&s).contains("emcd-18"));
    }

    #[test]
    fn finished_agents_collapsed_into_done_line() {
        let s = TopScreen::new(many(), t0());
        let t = text(&s);
        assert!(t.contains("Running one"), "{t}");
        assert!(t.contains("+3 done"), "{t}");
        assert!(!t.contains("Old task"), "{t}");
    }
}
