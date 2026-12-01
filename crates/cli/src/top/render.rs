//! Drawing the `top` screen: header, columns, tree rows, status and help.

use super::screen::{key_of, running, Kind, Shown, TopScreen};
use std::path::Path;

use agent_gc_core::chrono::{DateTime, Local, Utc};
use agent_gc_core::top::limits::{AccountLimits, Share};
use agent_gc_core::top::snapshot::{Load, SessionRow};
use agent_gc_core::top::stall::short_duration;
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
/// Narrowest the WAITING ON column gets before it moves to the status line.
const MIN_WAIT: usize = 24;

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

/// Which optional columns fit, and the widths left for SESSION / AGENT and
/// WAITING ON.
struct Cols {
    growth: bool,
    cmp: bool,
    model: bool,
    /// WAITING ON is shown (some visible session is stalled and it fits).
    wait: bool,
    name: usize,
    wait_w: usize,
}

impl Cols {
    // Widths with their leading space: CTX 15, 5h 6, +10m 7, STATE 8, CMP 4,
    // MODEL 10, AGO 5, WAITING ON 1 + the rest.
    // With a stalled session WAITING ON replaces MODEL, then CMP; below that
    // it is dropped (the status line shows the selected row's diagnosis).
    fn of(width: usize, want_name: usize, stalled: bool) -> Cols {
        // (model, cmp, growth, wait)
        let steps: &[(bool, bool, bool, bool)] = if stalled {
            &[
                (true, true, true, true),
                (false, true, true, true),
                (false, false, true, true),
                (false, false, true, false),
                (false, false, false, false),
            ]
        } else {
            &[
                (true, true, true, false),
                (false, true, true, false),
                (false, false, true, false),
                (false, false, false, false),
            ]
        };
        let mut c = Cols {
            growth: true,
            cmp: true,
            model: true,
            wait: false,
            name: 0,
            wait_w: 0,
        };
        for (i, &(model, cmp, growth, wait)) in steps.iter().enumerate() {
            c = Cols {
                growth,
                cmp,
                model,
                wait,
                name: 0,
                wait_w: 0,
            };
            let fixed = 15
                + 6
                + 8
                + 5
                + [growth, cmp, model]
                    .iter()
                    .zip([7, 4, 10])
                    .map(|(on, w)| if *on { w } else { 0 })
                    .sum::<usize>();
            let room = width.saturating_sub(fixed);
            let waiting = if wait { 1 + MIN_WAIT } else { 0 };
            c.name = want_name
                .clamp(MIN_NAME, MAX_NAME)
                .min(room.saturating_sub(waiting));
            if wait {
                c.wait_w = room.saturating_sub(c.name + 1);
            }
            if room >= MIN_NAME + waiting || i + 1 == steps.len() {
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
        share: String,
        growth: String,
        state: String,
        cmp: String,
        model: String,
        ago: String,
        waiting: String,
    ) -> Vec<Span<'a>> {
        let mut v = vec![
            Span::raw(fit(&name, self.name)),
            Span::styled(format!(" {ctx:>5} {bar}"), ctx_style),
            Span::raw(format!(" {share:>5}")),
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
        if self.wait && !waiting.is_empty() {
            v.push(Span::raw(format!(" {}", fit(&waiting, self.wait_w))));
        }
        v
    }
}

/// `~12%` for an estimate of the plan window, `31%u` for a share of usage.
fn share_text(s: Option<&Share>) -> String {
    // Whole percent; anything that rounds to zero (or -0.0) prints as 0.
    let pct = |x: f64| {
        let r = x.round();
        if r == 0.0 {
            0.0
        } else {
            r
        }
    };
    match s {
        Some(Share::Estimated(x)) => format!("~{:.0}%", pct(*x)),
        Some(Share::Relative(x)) => format!("{:.0}%u", pct(*x)),
        None => "—".into(),
    }
}

/// A stalled session's diagnosis on one line: control characters (newlines
/// from tool input included) become spaces.
fn waiting_text(row: &SessionRow) -> String {
    row.stall.as_ref().map_or(String::new(), |st| {
        st.to_string()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    })
}

fn install_label<'a>(s: &'a TopScreen, id: &'a str) -> &'a str {
    s.labels
        .get(id)
        .map(String::as_str)
        .unwrap_or_else(|| id.strip_prefix("claude:").unwrap_or(id))
}

/// One header line per account: plan windows, or the hint to turn them on.
fn limits_line(s: &TopScreen, a: &AccountLimits) -> String {
    let labels: Vec<&str> = a.installs.iter().map(|i| install_label(s, i)).collect();
    let labels = labels.join(", ");
    if s.limits_loading {
        return format!("{labels}  limits: loading");
    }
    const LEGEND: &str = "%u = share of usage, last 5h";
    if !a.fresh {
        return match a.snapshot_at {
            Some(at) => format!(
                "{labels}  limits stale (last numbers {} old) · {LEGEND}",
                short_duration((s.now - at).num_seconds().max(0) as u64)
            ),
            None => format!("{labels}  limits unknown: run agent-gc limits on · {LEGEND}"),
        };
    }
    let local = |ts: i64, fmt: &str| {
        DateTime::<Utc>::from_timestamp(ts, 0).map_or("?".into(), |t| {
            t.with_timezone(&Local).format(fmt).to_string()
        })
    };
    let mut parts = Vec::new();
    if a.five_hour.is_none() {
        parts.push("5h not started".into());
    }
    if let Some(w) = &a.five_hour {
        parts.push(format!(
            "5h {}% resets {}",
            w.used_percentage.floor() as i64,
            local(w.resets_at, "%H:%M")
        ));
    }
    if let Some(w) = &a.seven_day {
        parts.push(format!(
            "7d {}% resets {}",
            w.used_percentage.floor() as i64,
            local(w.resets_at, "%a")
        ));
    }
    if let Some(o) = &a.other {
        parts.push(format!("other {}", share_text(Some(o))));
    }
    // Rows show a share of usage when there is no five-hour percentage to split.
    if a.five_hour.is_none() {
        parts.push(LEGEND.into());
    }
    format!("{labels}  {}", parts.join(" · "))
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
    let head_lines = 1 + s.limits.len() as u16;
    let [head, cols_area, list, foot] = Layout::vertical([
        Constraint::Length(head_lines),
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
    let mut head_text = vec![Line::from(header)];
    head_text.extend(s.limits.iter().map(|a| Line::raw(limits_line(s, a))));
    f.render_widget(Paragraph::new(head_text), head);

    // The selected session's diagnosis when WAITING ON does not fit.
    let mut diagnosis = None;
    if let Some((title, lines)) = &s.tail {
        let mut text = vec![Line::styled(format!("tail of {title} · esc closes"), bold)];
        text.extend(lines.iter().map(|l| Line::raw(l.clone())));
        f.render_widget(Paragraph::new(text), cols_area.union(list));
    } else {
        diagnosis = draw_tree(f, s, cols_area, list);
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
        None => match diagnosis {
            Some(d) if s.status.is_empty() => Line::raw(d),
            Some(d) => Line::raw(format!("{} · {d}", s.status)),
            None => Line::raw(s.status.clone()),
        },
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

/// Draws the column titles and the tree. Returns the selected session's
/// diagnosis when it is stalled and WAITING ON did not fit.
fn draw_tree(
    f: &mut Frame,
    s: &TopScreen,
    cols_area: ratatui::layout::Rect,
    list: ratatui::layout::Rect,
) -> Option<String> {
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
    let stalled_row = |si: usize| {
        let shown = &s.sessions[si];
        shown.gone_since.is_none() && shown.row.stall.is_some()
    };
    let stalled = rows
        .iter()
        .any(|r| matches!(r.kind, Kind::Session) && stalled_row(r.si));
    let c = Cols::of(usize::from(list.width), want_name, stalled);
    f.render_widget(
        Paragraph::new(Line::from(c.line(
            HEADER.into(),
            "CTX".into(),
            fit("", 8),
            Style::new(),
            "5h".into(),
            "+10m".into(),
            "STATE".into(),
            "CMP".into(),
            "MODEL".into(),
            "AGO".into(),
            "WAITING ON".into(),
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
                    let waiting = if shown.gone_since.is_some() {
                        String::new()
                    } else {
                        waiting_text(row)
                    };
                    Line::from(c.line(
                        name,
                        ctx,
                        bar,
                        load_style(row.load),
                        share_text(row.share_5h.as_ref()),
                        growth,
                        state,
                        cmp,
                        model,
                        ago,
                        waiting,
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
                        String::new(),
                        "—".into(),
                        state.into(),
                        cmp,
                        model,
                        ago,
                        String::new(),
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
    let cur = (!rows.is_empty()).then(|| s.cursor(&rows));
    let mut state = ListState::default().with_selected(cur);
    f.render_stateful_widget(
        List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        list,
        &mut state,
    );
    let r = rows.get(cur?)?;
    (!c.wait && matches!(r.kind, Kind::Session) && stalled_row(r.si)).then(|| {
        let row = &s.sessions[r.si].row;
        format!("{}: {}", row.name, waiting_text(row))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::fixtures::*;
    use crate::top::TopAction;
    use agent_gc_core::chrono::{Duration, Local};
    use agent_gc_core::top::limits::{AccountLimits, Share, Window};
    use agent_gc_core::top::stall::Stall;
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

    fn limits(fresh: bool) -> Vec<AccountLimits> {
        vec![
            AccountLimits {
                installs: vec!["claude:~/.claude".into()],
                five_hour: Some(Window {
                    used_percentage: 42.4,
                    resets_at: (t0() + Duration::hours(3)).timestamp(),
                }),
                seven_day: Some(Window {
                    used_percentage: 18.0,
                    resets_at: (t0() + Duration::days(2)).timestamp(),
                }),
                fresh,
                snapshot_at: Some(t0() - Duration::minutes(20)),
                other: Some(Share::Estimated(8.2)),
            },
            AccountLimits {
                installs: vec!["claude:~/.claude-personal".into()],
                five_hour: Some(Window {
                    used_percentage: 10.0,
                    resets_at: (t0() + Duration::hours(1)).timestamp(),
                }),
                seven_day: None,
                fresh: true,
                snapshot_at: Some(t0()),
                other: None,
            },
        ]
    }

    fn local(ts: i64, fmt: &str) -> String {
        DateTime::<Utc>::from_timestamp(ts, 0)
            .unwrap()
            .with_timezone(&Local)
            .format(fmt)
            .to_string()
    }

    #[test]
    fn header_shows_limits_per_account() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(true);
        let t = text(&s);
        let five = local((t0() + Duration::hours(3)).timestamp(), "%H:%M");
        let seven = local((t0() + Duration::days(2)).timestamp(), "%a");
        let want = format!("~/.claude  5h 42% resets {five} · 7d 18% resets {seven} · other ~8%");
        assert!(t.contains(&want), "missing {want:?} in\n{t}");
        let five = local((t0() + Duration::hours(1)).timestamp(), "%H:%M");
        let line = t
            .lines()
            .find(|l| l.contains("~/.claude-personal"))
            .expect(&t);
        assert!(
            line.trim_end() == format!("~/.claude-personal  5h 10% resets {five}"),
            "{line}"
        );
        // Header lines sit above the column titles.
        let head = t.lines().position(|l| l.contains("~/.claude-personal"));
        let cols = t.lines().position(|l| l.contains("SESSION / AGENT"));
        assert!(head < cols, "{t}");
    }

    #[test]
    fn header_when_five_hour_not_started() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(true);
        s.limits[0].five_hour = None;
        s.limits[0].other = None;
        s.limits[0].seven_day.as_mut().unwrap().used_percentage = 22.0;
        let t = text(&s);
        let seven = local((t0() + Duration::days(2)).timestamp(), "%a");
        let want = format!(
            "~/.claude  5h not started · 7d 22% resets {seven} · %u = share of usage, last 5h"
        );
        assert!(t.contains(&want), "missing {want:?} in\n{t}");
        assert!(!t.contains("limits stale"), "{t}");
    }

    #[test]
    fn header_percentages_floor() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(true);
        s.limits[0].five_hour.as_mut().unwrap().used_percentage = 99.6;
        s.limits[0].seven_day.as_mut().unwrap().used_percentage = 42.5;
        let t = text(&s);
        assert!(t.contains("5h 99% resets"), "{t}");
        assert!(t.contains("7d 42% resets"), "{t}");
        assert!(!t.contains("100%"), "{t}");
    }

    #[test]
    fn header_stale_numbers_say_how_old() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(false);
        let t = text(&s);
        assert!(
            t.contains("~/.claude  limits stale (last numbers 20m old)"),
            "{t}"
        );
        assert!(!t.contains("run agent-gc limits on"), "{t}");
        assert!(!t.contains("5h 42%"), "{t}");
    }

    #[test]
    fn header_hint_without_snapshot() {
        let mut s = TopScreen::new(two(), t0());
        s.limits = limits(false);
        s.limits[0].snapshot_at = None;
        let t = text(&s);
        assert!(
            t.contains("~/.claude  limits unknown: run agent-gc limits on"),
            "{t}"
        );
        assert!(!t.contains("5h 42%"), "{t}");
    }

    #[test]
    fn share_column_estimated_and_relative() {
        let mut rows = two();
        rows[0].share_5h = Some(Share::Estimated(12.4));
        rows[1].share_5h = Some(Share::Relative(31.0));
        let t = text(&TopScreen::new(rows, t0()));
        let cols = t.lines().find(|l| l.contains("SESSION / AGENT")).unwrap();
        assert!(cols.contains(" 5h "), "{cols}");
        assert!(
            col_of(&t, "emcd-18", "~12%") > col_of(&t, "emcd-18", "712k"),
            "{t}"
        );
        assert!(col_of(&t, "personal-46", "31%u") > col_of(&t, "personal-46", "180k"));
        assert_eq!(
            col_of(&t, "SESSION", " 5h") + 2,
            col_of(&t, "emcd-18", "~12%") + 3
        );
        // A subagent line has no share of its own.
        let agent = t.lines().find(|l| l.contains("ac9ed17e")).unwrap();
        assert!(!agent.contains('%'), "{agent}");
    }

    #[test]
    fn idle_row_share_has_no_negative_zero() {
        let mut rows = two();
        rows[0].share_5h = Some(Share::Relative(-0.0));
        rows[1].share_5h = Some(Share::Estimated(-0.0));
        let t = text(&TopScreen::new(rows, t0()));
        assert!(!t.contains("-0"), "{t}");
        let line = |n: &str| t.lines().find(|l| l.contains(n)).unwrap().to_string();
        assert!(line("emcd-18").contains(" 0%u"), "{t}");
        assert!(line("personal-46").contains(" ~0%"), "{t}");
    }

    #[test]
    fn waiting_on_shown_for_stalled_row_only() {
        let mut rows = two();
        rows[1].stall = Some(Stall::NoLocalActivity { secs: 360 });
        let t = text_at(&TopScreen::new(rows.clone(), t0()), 160);
        let cols = t.lines().find(|l| l.contains("SESSION / AGENT")).unwrap();
        assert!(cols.contains("WAITING ON"), "{cols}");
        assert!(cols.contains("MODEL"), "{cols}");
        let line = t.lines().find(|l| l.contains("personal-46")).unwrap();
        assert!(
            line.contains("waiting on model/API, no local activity (6m)"),
            "{line}"
        );
        let other = t.lines().find(|l| l.contains("emcd-18")).unwrap();
        assert!(!other.contains("waiting"), "{other}");
        // Newlines in a tool summary never break the line.
        rows[1].stall = Some(Stall::Tool {
            name: "Bash".into(),
            summary: "cargo\ntest\r--all".into(),
            secs: 480,
            child: None,
        });
        let t = text_at(&TopScreen::new(rows, t0()), 160);
        let line = t.lines().find(|l| l.contains("personal-46")).unwrap();
        assert!(line.contains("Bash: cargo test --all (8m)"), "{line}");
        // Without a stalled row there is no column.
        let t = text_at(&TopScreen::new(two(), t0()), 160);
        assert!(!t.contains("WAITING ON"), "{t}");
    }

    #[test]
    fn narrow_terminal_moves_diagnosis_to_status_line() {
        let mut rows = two();
        rows[1].stall = Some(Stall::NoLocalActivity { secs: 360 });
        let mut s = TopScreen::new(rows, t0());
        // Medium: WAITING ON takes MODEL's place.
        let t = text_at(&s, 100);
        assert!(t.contains("WAITING ON"), "{t}");
        assert!(!t.contains("MODEL"), "{t}");
        // Narrow: no column; the selected stalled row's diagnosis is in the
        // status line.
        let t = text_at(&s, 70);
        assert!(!t.contains("WAITING ON"), "{t}");
        assert!(!t.contains("model/API"), "{t}");
        s.on_key(key(KeyCode::End));
        let t = text_at(&s, 70);
        let status = t.lines().rev().nth(1).unwrap();
        assert!(
            status.starts_with("personal-46: waiting on model/API, no local activity"),
            "{t}"
        );
        // Wide enough again: not repeated in the status line.
        let t = text_at(&s, 160);
        assert_eq!(t.matches("model/API").count(), 1, "{t}");
    }
}
