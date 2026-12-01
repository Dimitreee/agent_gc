# Measured Per-Source Context Cost Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Per-source token numbers in `agent-gc scan`/TUI/app come from what Claude Code actually put in context (transcript attachments), not from schema/SKILL.md estimates.

**Architecture:** A new attachment parser in `measure.rs` turns one transcript into per-source character counts (`ContextSeen`). `sources.rs` reads it for the recent sessions it already opens, takes each source's newest observation, converts with a calibrated ratio, and falls back to a labeled estimate only for sources never observed. Output shows `≈` only on estimates.

**Tech Stack:** Rust (crates/core, crates/cli), serde_json, existing test fixtures dir `crates/core/tests/fixtures/`.

**Spec:** `docs/superpowers/specs/2026-12-02-measured-source-cost-design.md`

## Global Constraints

- Chars → tokens for measured context: `chars / 2.05`, rounded up. Hook output and CLAUDE.md keep `estimate_tokens_n` (chars / 4) — spec: "Hooks, CLAUDE.md: unchanged".
- Calibration: meshy (`heavy` in fixtures) 2.5k ±20%; all-unused set 3.9k ±20%.
- Measured sources: `approx = false`. Estimates: `approx = true`.
- Sessions read: the existing `RECENT_SESSIONS = 5` newest main transcripts (`newest_sessions`), whole session, both `Depth::Full` and `Depth::Cheap`.
- Fixtures are anonymized (public repo): never add real transcript text.
- `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` clean at every commit.

## Review Focus

1. A server reconnecting in one session (`needsAuthRedials`, re-added in a later `mcp_instructions_delta`) must be counted once, not summed — last observation in a session wins. Test in Task 1.
2. Server names with dots/spaces/colons (`claude.ai Docs`, `plugin:mem:search`) must match their tool-line form (`claude_ai_Docs`, `plugin_mem_search`). Test in Task 1.
3. Transcripts from older Claude Code versions with no `skill_listing` attachment: skills keep estimates (`approx = true`), not 0. Test in Task 2.
4. A server that failed to connect (`Probe::Failed`) keeps 0 tokens and `NotConnecting`, even if an old session observed it. Test in Task 2.
5. A truncated last line in a transcript being written must not drop the whole session's observations. Test in Task 1.

---

### Task 1: Attachment parser and calibrated conversion

**Files:**
- Modify: `crates/core/src/claude/measure.rs` (new parser + tests)
- Modify: `crates/core/src/tokens.rs` (new conversion + test)
- Modify: `crates/core/src/claude/sources.rs` (make `tool_name_part` `pub(crate)` so measure.rs can use it)
- Fixtures (already committed): `crates/core/tests/fixtures/attachments/{baseline,all_unused_off,meshy_off}.jsonl`

**Interfaces:**
- Produces:
  - `pub fn measured_tokens(chars: usize) -> u32` in `tokens.rs` — `ceil(chars / 2.05)`.
  - In `measure.rs`:
    ```rust
    #[derive(Default, Debug, Clone, PartialEq)]
    pub struct ContextSeen {
        /// key: server in tool-name form (`tool_name_part(display name)`), value: chars
        /// of its instructions block + its deferred tool lines + its surfaced definitions.
        pub mcp: HashMap<String, usize>,
        /// key: skill name exactly as in `skill_listing.names`, value: chars of its line + 1.
        pub skills: HashMap<String, usize>,
        /// key: agent type as in `agent_listing_delta.addedTypes`, value: chars of its line + 1.
        pub agents: HashMap<String, usize>,
        /// a `skill_listing` attachment was present.
        pub listing_seen: bool,
    }
    pub fn context_seen(lines: impl BufRead) -> ContextSeen;
    ```
  - Attribution rules: instruction block chars = `addedBlocks[i].len()` (chars) keyed by `tool_name_part(addedNames[i])`; deferred line chars = `line.len() + 1` keyed by the `<server>` of `mcp__<server>__<tool>` (non-`mcp__` lines ignored); surfaced definition chars = `serde_json::to_string(&definition)` length, keyed the same way. Within one session, each attachment kind's contribution per key is replaced by the latest observation of that kind (not summed); the key's total is the sum across kinds. Skill line: the `content` line starting `- <name>` (with or without `: description`).

- [ ] **Step 1: Write failing tests** in `measure.rs` tests module:
  - `measured_tokens_uses_calibrated_ratio`: `measured_tokens(0)==0`, `measured_tokens(205)==100`, `measured_tokens(206)==101`.
  - `context_seen_attributes_mcp_by_tool_name_form`: inline jsonl with one `mcp_instructions_delta` (`addedNames: ["claude.ai Docs","plugin:mem:search"]`, blocks of 100 and 50 chars) and one `deferred_tools_delta` (`addedLines: ["mcp__claude_ai_Docs__a", "mcp__plugin_mem_search__bb", "CronCreate"]`) → `mcp["claude_ai_Docs"] == 100 + 23`, `mcp["plugin_mem_search"] == 50 + 27`, no key for `CronCreate`.
  - `context_seen_counts_reconnected_server_once`: same instructions block for `heavy` (200 chars) added in two attachments → `mcp["heavy"] == 200`.
  - `context_seen_skill_lines`: `skill_listing` content `"- a: hello\n- b"`, names `["a","b"]` → `skills["a"]==11`, `skills["b"]==4`, `listing_seen`.
  - `context_seen_survives_truncated_last_line`: valid instructions line followed by `{"type":"attach` → `mcp` still has the server.
  - `calibration_matches_ab_measurement`: parse the three fixtures; `cost(f) = measured_tokens(sum of all mcp+skills chars)`; assert `cost(baseline) - cost(meshy_off)` within 2000..=3000 and `cost(baseline) - cost(all_unused_off)` within 3120..=4680; and `measured_tokens(baseline.mcp["heavy"])` within 2000..=3000.

- [ ] **Step 2: Run** `cargo test -p agent-gc-core context_seen measured_tokens calibration` — Expected: FAIL (items not defined).

- [ ] **Step 3: Implement** `measured_tokens` and `context_seen` per the Interfaces rules. Skip lines that fail to parse (pattern of `start_cost`).

- [ ] **Step 4: Run** the same tests — Expected: PASS. Then `cargo test --workspace`, fmt, clippy.

- [ ] **Step 5: Commit** `feat(measure): read per-source context from transcript attachments`

---

### Task 2: Use observations in sources

**Files:**
- Modify: `crates/core/src/claude/sources.rs` (`RecentSession`, `newest_sessions`, `Plugin.mcp`, plugin/skill/MCP sizing, tests)

**Interfaces:**
- Consumes: `context_seen`, `ContextSeen`, `measured_tokens` (Task 1).
- Produces:
  - `RecentSession { outputs, commands, seen: ContextSeen }`.
  - `fn newest_seen(recent: &[RecentSession]) -> ContextSeen` — per key, the value from the newest session that has it (`recent` is newest first); `listing_seen` if any session had a listing.
  - `Plugin.mcp: Vec<(String, Value)>` — server name kept from `.mcp.json`. Plugin server key: `format!("plugin_{}_{}", tool_name_part(&p.short), tool_name_part(name))`.
  - Sizing rules (all set `approx` explicitly via `source(...)` then `s.approx = …`):
    - User-scope MCP server: `Probe::Failed`/`Remote` → unchanged (0, flag). Else if `seen.mcp` has `tool_name_part(name)` → `measured_tokens(chars)`, `approx=false`. Else `Probe::Tools { count, .. }` → `measured_tokens(count * ("mcp__".len() + part.len() + 2 + 20))`, `approx=true`; unknown probe → 0, `approx=true`.
    - Plugin: hook output part unchanged (`estimate_tokens_n(..)/n_sessions`) + for each enabled server the same MCP rule with the plugin key + `measured_tokens` of `seen.agents` entries whose key starts with `"{short}:"`. `approx=false` only if every enabled server of the plugin was observed.
    - Skill (plugin key `short:name`, user `name`): `on` and `seen.skills` has it → `measured_tokens(chars)`, `approx=false`; `on`, `listing_seen`, not present → 0, `approx=false`; no listing → current `estimate_tokens_n(chars)`, `approx=true`; off → 0.

- [ ] **Step 1: Write failing tests** in `sources.rs` tests, building on the existing fixture helpers (`fixture::Fixture`) and writing a session transcript into `projects/<p>/s.jsonl`:
  - `observed_mcp_server_is_measured_not_probed`: a global server `heavy` with a cached `Probe::Tools { schema_chars: 80_000, count: 30 }` and a transcript whose instructions block for `heavy` is 4118 chars + one 867-char tool line set → its source `tokens == measured_tokens(4985)` and `!approx`.
  - `unobserved_mcp_server_estimates_names_only`: same probe, no attachment for it → `approx` and `tokens == measured_tokens(30 * (5 + 5 + 2 + 20))`.
  - `skill_missing_from_listing_costs_zero`: listing present without skill `x` → skill `x` has `tokens == 0`, `!approx`.
  - `no_listing_keeps_skill_estimate`: transcript without `skill_listing` → skill tokens equal current estimate, `approx`.
  - `failed_server_stays_zero_even_if_seen`: `Probe::Failed`, transcript observed it → `tokens == 0`, flag `NotConnecting`.
  - `newest_session_wins`: two sessions observe `heavy` with 1000 and 3000 chars; the newer (mtime) has 3000 → `measured_tokens(3000)`.
  - `plugin_server_and_agents_measured`: plugin `mem` with `.mcp.json` server `search` and agent line `mem:helper` (40 chars) observed → plugin tokens include `measured_tokens(server chars) + measured_tokens(41)`.

- [ ] **Step 2: Run** `cargo test -p agent-gc-core sources::` — Expected: new tests FAIL.

- [ ] **Step 3: Implement** the Interfaces. `newest_sessions` reads `seen` from the same file (third `open()`).

- [ ] **Step 4: Run** `cargo test --workspace`, fmt, clippy — Expected: PASS (update existing tests that assert `all(|s| s.approx)` to the new rule, stating why in the test).

- [ ] **Step 5: Commit** `feat(sources): size sources from observed context, estimate only the unseen`

---

### Task 3: Show `≈` only on estimates

**Files:**
- Modify: `crates/cli/src/main.rs:86-93` (scan rows), `crates/cli/src/tui.rs:~308` (TUI rows)
- Test: existing test modules in those files

**Interfaces:**
- Consumes: `Source.approx` (Task 2).

- [ ] **Step 1: Write failing tests:** extract the scan row format into `fn scan_row(s: &Source) -> String` in `main.rs`; test `scan_row_marks_only_estimates`: measured source → row contains `"[on ]  19k"`-style with no `≈`; approx source → contains `"≈"`. TUI: the row-building helper used at `tui.rs:308` gets the same test `tui_row_marks_only_estimates`.

- [ ] **Step 2: Run** `cargo test -p agent-gc` — Expected: FAIL.

- [ ] **Step 3: Implement**: prefix `≈` iff `s.approx`; keep column width (pad measured numbers with a space where `≈` would be). The "switched off · ≈Nk" summary lines stay as they are.

- [ ] **Step 4: Run** `cargo test --workspace`, fmt, clippy — Expected: PASS. Then run `cargo run -p agent-gc -- scan` against the real config and paste the first rows into the task report (meshy should be ~2–3k, not 19k).

- [ ] **Step 5: Commit** `feat(cli): mark only estimated sources with ≈`
