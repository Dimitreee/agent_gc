//! CLI argument parsing and terminal renderer for `agc` / `agc audit`.

use std::fmt::Write as _;
use std::io::IsTerminal as _;

use agent_gc_core::audit::{self, AgentKind, AuditOptions, AuditReport};

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let slice = if args.first().map(String::as_str) == Some("audit") {
        &args[1..]
    } else {
        args
    };

    let mut opts = AuditOptions::default();
    let mut json = false;
    let mut no_color = std::env::var_os("NO_COLOR").is_some()
        || !std::io::stdout().is_terminal();

    let mut i = 0;
    while i < slice.len() {
        match slice[i].as_str() {
            "--json" => json = true,
            "--no-color" => no_color = true,
            "--all" => opts.days = None,
            "--days" => {
                let Some(val) = slice.get(i + 1) else {
                    anyhow::bail!("--days requires a number");
                };
                let n: u32 = val
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --days value {val:?}"))?;
                opts.days = if n == 0 { None } else { Some(n) };
                i += 1;
            }
            "--agent" => {
                let Some(val) = slice.get(i + 1) else {
                    anyhow::bail!("--agent requires a comma-separated list (claude,agy,hermes)");
                };
                let mut parsed = Vec::new();
                for part in val.split(',') {
                    let Some(a) = AgentKind::parse(part) else {
                        anyhow::bail!(
                            "unknown agent {part:?} (expected claude, agy, or hermes)"
                        );
                    };
                    if !parsed.contains(&a) {
                        parsed.push(a);
                    }
                }
                if parsed.is_empty() {
                    anyhow::bail!("--agent requires at least one agent");
                }
                opts.agents = parsed;
                i += 1;
            }
            other => anyhow::bail!("unexpected argument {other:?} for `agc audit`"),
        }
        i += 1;
    }

    let report = audit::run(&opts);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render(&report, !no_color));
    }
    Ok(())
}

fn fmt_chars(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}k", n as f64 / 1_000.0)
    } else {
        format!("{n}")
    }
}

fn fmt_usd(v: f64) -> String {
    if v >= 100.0 {
        format!("~${v:.0}")
    } else if v >= 1.0 {
        format!("~${v:.2}")
    } else {
        format!("~${v:.3}")
    }
}

fn short_model(m: &str) -> String {
    let base = m.rsplit('/').next().unwrap_or(m);
    if base.contains("opus") {
        "Opus".into()
    } else if base.contains("sonnet") {
        "Sonnet".into()
    } else if base.contains("haiku") {
        "Haiku".into()
    } else {
        base.chars().take(18).collect()
    }
}

pub fn render(report: &AuditReport, color: bool) -> String {
    let (bold, dim, yellow, reset) = if color {
        ("\x1b[1m", "\x1b[2m", "\x1b[33m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };

    let window = match report.window_days {
        Some(d) => format!("last {d} days"),
        None => "all time".into(),
    };

    if report.agents.is_empty() {
        return format!(
            "{bold}agc audit{reset} — {window}\n\n\
             No agent sessions found in {window} (checked Claude Code, Antigravity, Hermes).\n\
             Try `agc audit --all` or `agc scan`.\n"
        );
    }

    let mut out = String::new();
    let names: Vec<&str> = report.agents.iter().map(|a| a.label.as_str()).collect();
    let _ = writeln!(
        out,
        "{bold}agc audit{reset} — {window} ({})\n",
        names.join(" · ")
    );

    let _ = writeln!(out, "{bold}Agents:{reset}");
    for a in &report.agents {
        let subs = if a.subagents > 0 {
            format!(" (+{} subagents)", a.subagents)
        } else {
            String::new()
        };
        let all_unpriced = a.cost_usd == 0.0 && !a.unpriced_models.is_empty();
        let cache_str = if all_unpriced {
            "n/a".to_string()
        } else {
            format!("{:>2.0}%", a.cost_shares.cache_read_pct)
        };
        let cost_str = if all_unpriced {
            "unpriced".to_string()
        } else if !a.unpriced_models.is_empty() {
            format!(
                "{} (+{} unpriced)",
                fmt_usd(a.cost_usd),
                a.unpriced_models.len()
            )
        } else {
            fmt_usd(a.cost_usd)
        };
        let _ = writeln!(
            out,
            "  {:<12} {:>4} sessions{:<18} · {:>6} turns · cache read {:>3} · {}",
            a.label, a.sessions, subs, a.turns, cache_str, cost_str
        );
    }

    // Spend & model mix
    let mut model_parts: Vec<String> = Vec::new();
    let mut grouped: Vec<(String, f64)> = Vec::new();
    for m in &report.models {
        if let Some(pct) = m.cost_share_pct {
            if pct >= 1.0 {
                let k = short_model(&m.model);
                if let Some(existing) = grouped.iter_mut().find(|(name, _)| *name == k) {
                    existing.1 += pct;
                } else {
                    grouped.push((k, pct));
                }
            }
        }
    }
    grouped.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    for (k, pct) in grouped.into_iter().take(4) {
        model_parts.push(format!("{k} {pct:.0}%"));
    }
    let unpriced = if report.unpriced_models.is_empty() {
        String::new()
    } else {
        format!(" (+{} unpriced)", report.unpriced_models.len())
    };
    let sub_part = if report.total_subagents > 0 {
        format!("  |  subagents {:.0}% of turns", report.subagent_turn_pct)
    } else {
        String::new()
    };
    let all_global_unpriced = report.total_cost_usd == 0.0 && !report.unpriced_models.is_empty();
    let spend_str = if all_global_unpriced {
        format!("unpriced ({} models)", report.unpriced_models.len())
    } else {
        format!("{}{unpriced}", fmt_usd(report.total_cost_usd))
    };
    let _ = writeln!(
        out,
        "\n{bold}Spend (API list-price equiv):{reset} {yellow}{spend_str}{reset}{}{sub_part}",
        if model_parts.is_empty() {
            String::new()
        } else {
            format!("  |  {}", model_parts.join(" · "))
        }
    );
    if all_global_unpriced {
        let _ = writeln!(out, "{bold}Cost share:{reset}  n/a (unpriced models)");
    } else {
        let _ = writeln!(
            out,
            "{bold}Cost share:{reset}  cache read {:.0}%  ·  cache write {:.0}%  ·  output {:.0}%  ·  input {:.0}%",
            report.cost_shares.cache_read_pct,
            report.cost_shares.cache_write_pct,
            report.cost_shares.output_pct,
            report.cost_shares.input_pct
        );
    }

    if !report.top_leaks.is_empty() {
        let _ = writeln!(
            out,
            "\n{bold}Top token leaks{reset} {dim}(tool output enters context once, re-read every later turn):{reset}"
        );
        for (idx, leak) in report.top_leaks.iter().enumerate() {
            if leak.total_chars > 0 {
                let _ = writeln!(
                    out,
                    "  {}. {:<22} {:>6} chars ({:>2.0}%) · {}",
                    idx + 1,
                    leak.title,
                    fmt_chars(leak.total_chars),
                    leak.share_pct,
                    leak.detail
                );
            } else {
                let _ = writeln!(out, "  {}. {:<22} {}", idx + 1, leak.title, leak.detail);
            }
        }
    }

    let _ = writeln!(out, "\n{bold}Next:{reset}");
    for act in &report.next_actions {
        let _ = writeln!(out, "  • {act}");
    }
    let _ = writeln!(
        out,
        "  • Run `agc audit --days 30`, `agc audit --json`, or `agc scan` for start sources"
    );

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_gc_core::audit::{
        aggregate, AgentAuditInput, AgentKind, RawSession, RawToolResult, RawTurn, ToolLeakKind,
    };

    #[test]
    fn render_empty_report_is_helpful() {
        let report = aggregate::build(vec![], Some(14));
        let out = render(&report, false);
        assert!(out.contains("No agent sessions found"));
    }

    #[test]
    fn render_populated_report_matches_spec_sections() {
        let claude = AgentAuditInput {
            agent: AgentKind::Claude,
            supports_peak_context: true,
            cross_window_cumulative: false,
            sessions: vec![RawSession {
                id: "c1".into(),
                is_subagent: false,
                turns: vec![RawTurn {
                    model: "claude-opus-5-5".into(),
                    turn_count: 1,
                    input_tokens: 100,
                    cache_write_tokens: 50_000,
                    cache_read_tokens: 500_000,
                    output_tokens: 10_000,
                    context_tokens: Some(150_000),
                    explicit_cost_usd: None,
                }],
                tool_results: vec![RawToolResult {
                    kind: ToolLeakKind::Mcp,
                    label: "mcp:atlassian".into(),
                    chars: 30_000,
                    file_path: None,
                }],
                peak_context: Some(150_000),
            }],
        };
        let hermes = AgentAuditInput {
            agent: AgentKind::Hermes,
            supports_peak_context: false,
            cross_window_cumulative: true,
            sessions: vec![RawSession {
                id: "h1".into(),
                is_subagent: false,
                turns: vec![RawTurn {
                    model: "claude-sonnet-4-6".into(),
                    turn_count: 1,
                    input_tokens: 1_000,
                    cache_write_tokens: 0,
                    cache_read_tokens: 5_000,
                    output_tokens: 500,
                    context_tokens: None,
                    explicit_cost_usd: Some(0.12),
                }],
                tool_results: vec![],
                peak_context: None,
            }],
        };
        let report = aggregate::build(vec![claude, hermes], Some(14));
        let out = render(&report, false);
        assert!(out.contains("Agents:"));
        assert!(out.contains("Spend (API list-price equiv):"));
        assert!(out.contains("Cost share:"));
        assert!(out.contains("Top token leaks"));
        assert!(out.contains("hermes n/a"));
        assert!(out.contains("Next:"));
    }

    #[test]
    fn render_unpriced_only_agent_shows_na_not_zero_usd() {
        let report = aggregate::build(
            vec![AgentAuditInput {
                agent: AgentKind::Hermes,
                supports_peak_context: false,
                cross_window_cumulative: true,
                sessions: vec![RawSession {
                    id: "u1".into(),
                    is_subagent: false,
                    turns: vec![RawTurn {
                        model: "custom-local-llm".into(),
                        turn_count: 5,
                        input_tokens: 10_000,
                        cache_write_tokens: 0,
                        cache_read_tokens: 20_000,
                        output_tokens: 1_000,
                        context_tokens: None,
                        explicit_cost_usd: None,
                    }],
                    tool_results: vec![],
                    peak_context: None,
                }],
            }],
            Some(14),
        );
        let out = render(&report, false);
        assert!(out.contains("unpriced"), "got:\n{out}");
        assert!(out.contains("n/a"), "got:\n{out}");
        assert!(!out.contains("~$0.000"), "got:\n{out}");
    }
}
