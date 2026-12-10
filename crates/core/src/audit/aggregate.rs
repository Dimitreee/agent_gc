//! Pure aggregation of multi-agent audit inputs into `AuditReport`.

use std::collections::{BTreeSet, HashMap};

use super::pricing;
use super::{
    AgentAuditInput, AgentSummary, AuditReport, BloatedSessionsSummary, CostShares, ModelSummary,
    RepeatedReadsSummary, ToolLeakKind, ToolOffender, TopLeak, BLOATED_CONTEXT_TOKENS,
    FAT_RESULT_CHARS, REPORT_VERSION,
};

#[derive(Default)]
struct BucketCosts {
    input: f64,
    cache_write: f64,
    cache_read: f64,
    output: f64,
}

impl BucketCosts {
    fn add(&mut self, i: f64, cw: f64, cr: f64, o: f64) {
        self.input += i;
        self.cache_write += cw;
        self.cache_read += cr;
        self.output += o;
    }

    fn shares(&self) -> CostShares {
        let total = self.input + self.cache_write + self.cache_read + self.output;
        if total <= 0.0 {
            return CostShares::default();
        }
        CostShares {
            input_pct: 100.0 * self.input / total,
            cache_write_pct: 100.0 * self.cache_write / total,
            cache_read_pct: 100.0 * self.cache_read / total,
            output_pct: 100.0 * self.output / total,
        }
    }
}

#[derive(Default)]
struct ModelAcc {
    turns: usize,
    input_tokens: u64,
    cache_write_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    cost_usd: Option<f64>,
}

#[derive(Default)]
struct OffenderAcc {
    chars: usize,
    calls: usize,
    fat_calls: usize,
}

fn percentile(sorted: &[u64], q: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted.get(idx.min(sorted.len() - 1)).copied()
}

pub fn build(inputs: Vec<AgentAuditInput>, window_days: Option<u32>) -> AuditReport {
    let mut total_sessions = 0usize;
    let mut total_subagents = 0usize;
    let mut total_turns = 0usize;
    let mut subagent_turns = 0usize;
    let mut total_cost_usd = 0.0f64;
    let mut global_buckets = BucketCosts::default();
    let mut global_unpriced: BTreeSet<String> = BTreeSet::new();
    let mut models_acc: HashMap<String, ModelAcc> = HashMap::new();
    let mut mcp_acc: HashMap<(String, String), OffenderAcc> = HashMap::new();
    let mut shell_acc: HashMap<(String, String), OffenderAcc> = HashMap::new();
    let mut total_tool_chars = 0usize;
    let mut total_read_chars = 0usize;
    let mut reads_by_ctx: HashMap<(String, String), (usize, usize)> = HashMap::new();
    let mut main_peaks: Vec<u64> = Vec::new();
    let mut covered_agents: Vec<String> = Vec::new();
    let mut unavailable_agents: Vec<String> = Vec::new();
    let mut agents: Vec<AgentSummary> = Vec::new();

    for input in inputs {
        let agent_key = input.agent.as_str().to_string();
        let has_sessions = !input.sessions.is_empty();
        if has_sessions {
            if input.supports_peak_context {
                covered_agents.push(agent_key.clone());
            } else {
                unavailable_agents.push(agent_key.clone());
            }
        }

        let mut a_sessions = 0usize;
        let mut a_subagents = 0usize;
        let mut a_turns = 0usize;
        let mut a_in = 0u64;
        let mut a_cw = 0u64;
        let mut a_cr = 0u64;
        let mut a_out = 0u64;
        let mut a_cost = 0.0f64;
        let mut a_buckets = BucketCosts::default();
        let mut a_unpriced: BTreeSet<String> = BTreeSet::new();

        for sess in input.sessions {
            let sess_turn_sum: usize = sess.turns.iter().map(|t| t.turn_count.max(1)).sum();
            if sess.is_subagent {
                a_subagents += 1;
                subagent_turns += sess_turn_sum;
            } else {
                a_sessions += 1;
                if input.supports_peak_context {
                    if let Some(peak) = sess.peak_context {
                        main_peaks.push(peak);
                    }
                }
            }

            for t in sess.turns {
                let tc = t.turn_count.max(1);
                a_turns += tc;
                a_in += t.input_tokens;
                a_cw += t.cache_write_tokens;
                a_cr += t.cache_read_tokens;
                a_out += t.output_tokens;

                let price = pricing::lookup(&t.model);
                let priced_turn = price.map(|p| {
                    p.turn_cost(
                        t.input_tokens,
                        t.cache_write_tokens,
                        t.cache_read_tokens,
                        t.output_tokens,
                    )
                });
                if let Some((ci, ccw, ccr, co)) = priced_turn {
                    a_buckets.add(ci, ccw, ccr, co);
                    global_buckets.add(ci, ccw, ccr, co);
                }

                let turn_usd = match (t.explicit_cost_usd, priced_turn) {
                    (Some(c), _) => Some(c),
                    (None, Some((ci, ccw, ccr, co))) => Some(ci + ccw + ccr + co),
                    (None, None) => {
                        if !t.model.is_empty() && t.model != "<synthetic>" {
                            a_unpriced.insert(t.model.clone());
                            global_unpriced.insert(t.model.clone());
                        }
                        None
                    }
                };
                if let Some(c) = turn_usd {
                    a_cost += c;
                }

                let m = models_acc.entry(t.model).or_default();
                m.turns += tc;
                m.input_tokens += t.input_tokens;
                m.cache_write_tokens += t.cache_write_tokens;
                m.cache_read_tokens += t.cache_read_tokens;
                m.output_tokens += t.output_tokens;
                if let Some(c) = turn_usd {
                    *m.cost_usd.get_or_insert(0.0) += c;
                }
            }

            for tr in sess.tool_results {
                total_tool_chars += tr.chars;
                let fat = usize::from(tr.chars > FAT_RESULT_CHARS);
                match tr.kind {
                    ToolLeakKind::Mcp => {
                        let e = mcp_acc
                            .entry((tr.label, agent_key.clone()))
                            .or_default();
                        e.chars += tr.chars;
                        e.calls += 1;
                        e.fat_calls += fat;
                    }
                    ToolLeakKind::Shell => {
                        let e = shell_acc
                            .entry((tr.label, agent_key.clone()))
                            .or_default();
                        e.chars += tr.chars;
                        e.calls += 1;
                        e.fat_calls += fat;
                    }
                    ToolLeakKind::Read => {
                        total_read_chars += tr.chars;
                        if let Some(fp) = tr.file_path {
                            let e = reads_by_ctx
                                .entry((format!("{}:{}", agent_key, sess.id), fp))
                                .or_insert((0, 0));
                            e.0 += 1;
                            e.1 += tr.chars;
                        }
                    }
                    ToolLeakKind::Other => {}
                }
            }
        }

        if a_sessions > 0 || a_subagents > 0 {
            total_sessions += a_sessions;
            total_subagents += a_subagents;
            total_turns += a_turns;
            total_cost_usd += a_cost;
            agents.push(AgentSummary {
                agent: agent_key,
                label: input.agent.label().to_string(),
                sessions: a_sessions,
                subagents: a_subagents,
                turns: a_turns,
                input_tokens: a_in,
                cache_write_tokens: a_cw,
                cache_read_tokens: a_cr,
                output_tokens: a_out,
                cost_usd: a_cost,
                cost_shares: a_buckets.shares(),
                unpriced_models: a_unpriced.into_iter().collect(),
                cross_window_cumulative: input.cross_window_cumulative,
            });
        }
    }

    let mut models: Vec<ModelSummary> = models_acc
        .into_iter()
        .map(|(model, acc)| {
            let cost_share_pct = acc.cost_usd.and_then(|c| {
                if total_cost_usd > 0.0 {
                    Some(100.0 * c / total_cost_usd)
                } else {
                    None
                }
            });
            ModelSummary {
                model,
                turns: acc.turns,
                input_tokens: acc.input_tokens,
                cache_write_tokens: acc.cache_write_tokens,
                cache_read_tokens: acc.cache_read_tokens,
                output_tokens: acc.output_tokens,
                cost_usd: acc.cost_usd,
                cost_share_pct,
            }
        })
        .collect();
    models.sort_by(|a, b| {
        b.cost_usd
            .unwrap_or(-1.0)
            .partial_cmp(&a.cost_usd.unwrap_or(-1.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.turns.cmp(&a.turns))
            .then_with(|| a.model.cmp(&b.model))
    });

    let to_offenders = |map: HashMap<(String, String), OffenderAcc>| -> Vec<ToolOffender> {
        let mut out: Vec<ToolOffender> = map
            .into_iter()
            .map(|((name, agent), acc)| ToolOffender {
                name,
                agent,
                chars: acc.chars,
                share_pct: if total_tool_chars > 0 {
                    100.0 * acc.chars as f64 / total_tool_chars as f64
                } else {
                    0.0
                },
                calls: acc.calls,
                fat_calls: acc.fat_calls,
            })
            .collect();
        out.sort_by(|a, b| b.chars.cmp(&a.chars).then_with(|| a.name.cmp(&b.name)));
        out
    };
    let mcp_servers = to_offenders(mcp_acc);
    let shell_commands = to_offenders(shell_acc);

    let mut reread_files = 0usize;
    let mut wasted_read_chars = 0usize;
    for (_, (count, chars)) in reads_by_ctx {
        if count > 1 {
            reread_files += 1;
            wasted_read_chars += chars * (count - 1) / count;
        }
    }
    let repeated_reads = RepeatedReadsSummary {
        files: reread_files,
        wasted_chars: wasted_read_chars,
        total_read_chars,
        pct_of_reads: if total_read_chars > 0 {
            100.0 * wasted_read_chars as f64 / total_read_chars as f64
        } else {
            0.0
        },
    };

    main_peaks.sort_unstable();
    let over_100k = main_peaks
        .iter()
        .filter(|&&p| p > BLOATED_CONTEXT_TOKENS)
        .count();
    let bloated_sessions = BloatedSessionsSummary {
        p90_context: percentile(&main_peaks, 0.9),
        median_context: percentile(&main_peaks, 0.5),
        over_100k,
        total_main_sessions: main_peaks.len(),
        covered_agents,
        unavailable_agents,
    };

    // Build dynamically ranked tool-output leak rows, then append structural row.
    let mut tool_leaks: Vec<TopLeak> = Vec::new();
    let shell_chars: usize = shell_commands.iter().map(|c| c.chars).sum();
    if shell_chars > 0 {
        let fat: usize = shell_commands.iter().map(|c| c.fat_calls).sum();
        let top = shell_commands.first().map(|c| c.name.clone());
        let share = 100.0 * shell_chars as f64 / total_tool_chars.max(1) as f64;
        tool_leaks.push(TopLeak {
            category: "shell".into(),
            title: "Verbose shell output".into(),
            total_chars: shell_chars,
            share_pct: share,
            fat_calls: fat,
            top_offender: top.clone(),
            detail: format!(
                "top: {} · {} calls >20k",
                top.as_deref().unwrap_or("shell"),
                fat
            ),
        });
    }
    let mcp_chars: usize = mcp_servers.iter().map(|c| c.chars).sum();
    if mcp_chars > 0 {
        let fat: usize = mcp_servers.iter().map(|c| c.fat_calls).sum();
        let top = mcp_servers.first().map(|c| c.name.clone());
        let share = 100.0 * mcp_chars as f64 / total_tool_chars.max(1) as f64;
        tool_leaks.push(TopLeak {
            category: "mcp".into(),
            title: "Fat MCP responses".into(),
            total_chars: mcp_chars,
            share_pct: share,
            fat_calls: fat,
            top_offender: top.clone(),
            detail: format!(
                "top: {} · {} calls >20k",
                top.as_deref().unwrap_or("mcp"),
                fat
            ),
        });
    }
    if repeated_reads.wasted_chars > 0 {
        let share = 100.0 * repeated_reads.wasted_chars as f64 / total_tool_chars.max(1) as f64;
        tool_leaks.push(TopLeak {
            category: "repeated_reads".into(),
            title: "Repeated file reads".into(),
            total_chars: repeated_reads.wasted_chars,
            share_pct: share,
            fat_calls: 0,
            top_offender: None,
            detail: format!(
                "{} files read 2+× ({:.0}% of Read)",
                repeated_reads.files, repeated_reads.pct_of_reads
            ),
        });
    }
    tool_leaks.sort_by(|a, b| b.total_chars.cmp(&a.total_chars));

    if bloated_sessions.over_100k > 0 {
        let unavail = if bloated_sessions.unavailable_agents.is_empty() {
            String::new()
        } else {
            format!(" ({} n/a)", bloated_sessions.unavailable_agents.join(", "))
        };
        let p90_k = bloated_sessions.p90_context.unwrap_or(0) / 1000;
        tool_leaks.push(TopLeak {
            category: "bloated_sessions".into(),
            title: "Bloated sessions".into(),
            total_chars: 0,
            share_pct: 0.0,
            fat_calls: bloated_sessions.over_100k,
            top_offender: None,
            detail: format!(
                "p90 max {}k ctx · {} sessions >100k{}",
                p90_k, bloated_sessions.over_100k, unavail
            ),
        });
    }

    // Pick single largest actionable offender across MCP, shell, and repeated reads.
    let fmt_c = |n: usize| -> String {
        if n >= 1_000_000 {
            format!("{:.1}M", n as f64 / 1_000_000.0)
        } else if n >= 1_000 {
            format!("{:.0}k", n as f64 / 1_000.0)
        } else {
            format!("{n}")
        }
    };
    let mut next_actions: Vec<String> = Vec::new();
    let mut candidates: Vec<(usize, String)> = Vec::new();
    if let Some(m) = mcp_servers.first() {
        candidates.push((
            m.chars,
            format!(
                "Biggest win: trim {} responses ({} chars, {:.0}% of tool output)",
                m.name,
                fmt_c(m.chars),
                m.share_pct
            ),
        ));
    }
    if let Some(s) = shell_commands.first() {
        candidates.push((
            s.chars,
            format!(
                "Biggest win: trim `{}` shell output ({} chars, {:.0}% of tool output)",
                s.name,
                fmt_c(s.chars),
                s.share_pct
            ),
        ));
    }
    if repeated_reads.wasted_chars > 0 {
        candidates.push((
            repeated_reads.wasted_chars,
            format!(
                "Biggest win: avoid re-reading {} files ({} chars, {:.0}% of Read output)",
                repeated_reads.files,
                fmt_c(repeated_reads.wasted_chars),
                repeated_reads.pct_of_reads
            ),
        ));
    }
    if let Some((_, msg)) = candidates.into_iter().max_by_key(|(chars, _)| *chars) {
        next_actions.push(msg);
    }

    let subagent_turn_pct = if total_turns > 0 {
        100.0 * subagent_turns as f64 / total_turns as f64
    } else {
        0.0
    };

    AuditReport {
        version: REPORT_VERSION,
        window_days,
        total_sessions,
        total_subagents,
        total_turns,
        total_cost_usd,
        cost_shares: global_buckets.shares(),
        unpriced_models: global_unpriced.into_iter().collect(),
        subagent_turn_pct,
        total_tool_chars,
        agents,
        models,
        mcp_servers,
        shell_commands,
        repeated_reads,
        bloated_sessions,
        top_leaks: tool_leaks,
        next_actions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::{AgentKind, RawSession, RawToolResult, RawTurn, ToolLeakKind};

    fn turn(model: &str, input: u64, cw: u64, cr: u64, out: u64) -> RawTurn {
        RawTurn {
            model: model.to_string(),
            turn_count: 1,
            input_tokens: input,
            cache_write_tokens: cw,
            cache_read_tokens: cr,
            output_tokens: out,
            context_tokens: Some(input + cw + cr),
            explicit_cost_usd: None,
        }
    }

    #[test]
    fn empty_inputs_produce_zero_report_without_nan() {
        let report = build(vec![], Some(14));
        assert_eq!(report.version, 1);
        assert_eq!(report.total_cost_usd, 0.0);
        assert!(!report.total_cost_usd.is_nan());
        assert!(report.agents.is_empty());
        assert!(report.top_leaks.is_empty());
    }

    #[test]
    fn cost_weighted_shares_and_unpriced_models() {
        let input = AgentAuditInput {
            agent: AgentKind::Claude,
            supports_peak_context: true,
            cross_window_cumulative: false,
            sessions: vec![RawSession {
                id: "s1".into(),
                is_subagent: false,
                turns: vec![
                    turn("claude-opus-5-5", 0, 100_000, 1_000_000, 20_000),
                    turn("custom-llm", 50_000, 0, 0, 10_000),
                ],
                tool_results: vec![],
                peak_context: Some(50_000),
            }],
        };
        let report = build(vec![input], Some(14));
        assert_eq!(report.unpriced_models, vec!["custom-llm"]);
        assert_eq!(report.models.len(), 2);
        assert!(report
            .models
            .iter()
            .any(|m| m.model == "custom-llm" && m.input_tokens == 50_000));
        assert!(report.cost_shares.cache_read_pct < 60.0);
        assert!(report.cost_shares.output_pct > 15.0);
    }

    #[test]
    fn subagents_excluded_from_bloated_p90_and_cross_context_rereads() {
        let main = RawSession {
            id: "main".into(),
            is_subagent: false,
            turns: vec![turn("claude-opus-5-5", 0, 10_000, 140_000, 1_000)],
            tool_results: vec![
                RawToolResult {
                    kind: ToolLeakKind::Read,
                    label: "Read".into(),
                    chars: 10_000,
                    file_path: Some("/a.rs".into()),
                },
                RawToolResult {
                    kind: ToolLeakKind::Read,
                    label: "Read".into(),
                    chars: 10_000,
                    file_path: Some("/a.rs".into()),
                },
            ],
            peak_context: Some(150_000),
        };
        let sub = |id: &str| RawSession {
            id: id.into(),
            is_subagent: true,
            turns: vec![turn("claude-haiku-4-5", 0, 1_000, 4_000, 200)],
            tool_results: vec![RawToolResult {
                kind: ToolLeakKind::Read,
                label: "Read".into(),
                chars: 10_000,
                file_path: Some("/a.rs".into()),
            }],
            peak_context: Some(5_000),
        };
        let report = build(
            vec![AgentAuditInput {
                agent: AgentKind::Claude,
                supports_peak_context: true,
                cross_window_cumulative: false,
                sessions: vec![main, sub("sub1"), sub("sub2"), sub("sub3")],
            }],
            Some(14),
        );
        assert_eq!(report.bloated_sessions.p90_context, Some(150_000));
        assert_eq!(report.bloated_sessions.over_100k, 1);
        assert_eq!(report.repeated_reads.files, 1);
        assert!(report.subagent_turn_pct > 0.0);
    }

    #[test]
    fn ranks_tool_leaks_and_picks_biggest_win() {
        let mut results = Vec::new();
        for _ in 0..9 {
            results.push(RawToolResult {
                kind: ToolLeakKind::Shell,
                label: "git".into(),
                chars: 500_000,
                file_path: None,
            });
        }
        for _ in 0..50 {
            results.push(RawToolResult {
                kind: ToolLeakKind::Mcp,
                label: "mcp:atlassian".into(),
                chars: 64_000,
                file_path: None,
            });
        }
        for _ in 0..7 {
            results.push(RawToolResult {
                kind: ToolLeakKind::Mcp,
                label: "mcp:gitlab".into(),
                chars: 85_714,
                file_path: None,
            });
        }
        let report = build(
            vec![AgentAuditInput {
                agent: AgentKind::Claude,
                supports_peak_context: true,
                cross_window_cumulative: false,
                sessions: vec![RawSession {
                    id: "s1".into(),
                    is_subagent: false,
                    turns: vec![turn("claude-opus-5-5", 0, 10_000, 10_000, 1_000)],
                    tool_results: results,
                    peak_context: Some(20_000),
                }],
            }],
            Some(14),
        );
        assert_eq!(report.top_leaks[0].category, "shell");
        assert_eq!(report.top_leaks[0].total_chars, 4_500_000);
        assert_eq!(report.top_leaks[1].category, "mcp");
        assert_eq!(
            report.top_leaks[1].top_offender.as_deref(),
            Some("mcp:atlassian")
        );
        assert!(!report.next_actions.is_empty());
        assert!(
            report.next_actions[0].contains("git")
                || report.next_actions[0].contains("mcp:atlassian")
        );
    }

    #[test]
    fn hermes_unavailable_for_bloated_sessions() {
        let report = build(
            vec![AgentAuditInput {
                agent: AgentKind::Hermes,
                supports_peak_context: false,
                cross_window_cumulative: true,
                sessions: vec![RawSession {
                    id: "h1".into(),
                    is_subagent: false,
                    turns: vec![turn("claude-sonnet-4-6", 1_000, 0, 5_000, 500)],
                    tool_results: vec![],
                    peak_context: None,
                }],
            }],
            Some(14),
        );
        assert_eq!(report.bloated_sessions.unavailable_agents, vec!["hermes"]);
        assert!(report.bloated_sessions.covered_agents.is_empty());
    }

    #[test]
    fn biggest_win_picks_repeated_reads_when_largest_and_formats_k_chars() {
        let report = build(
            vec![AgentAuditInput {
                agent: AgentKind::Claude,
                supports_peak_context: true,
                cross_window_cumulative: false,
                sessions: vec![RawSession {
                    id: "s1".into(),
                    is_subagent: false,
                    turns: vec![turn("claude-opus-5-5", 0, 1_000, 1_000, 100)],
                    tool_results: vec![
                        RawToolResult {
                            kind: ToolLeakKind::Shell,
                            label: "ls".into(),
                            chars: 50,
                            file_path: None,
                        },
                        RawToolResult {
                            kind: ToolLeakKind::Read,
                            label: "Read".into(),
                            chars: 40_000,
                            file_path: Some("/big.rs".into()),
                        },
                        RawToolResult {
                            kind: ToolLeakKind::Read,
                            label: "Read".into(),
                            chars: 40_000,
                            file_path: Some("/big.rs".into()),
                        },
                    ],
                    peak_context: Some(2_000),
                }],
            }],
            Some(14),
        );
        assert!(!report.next_actions.is_empty());
        assert!(
            report.next_actions[0].contains("re-reading"),
            "got: {}",
            report.next_actions[0]
        );
        assert!(!report.next_actions[0].contains("0.0M"));
    }
}
