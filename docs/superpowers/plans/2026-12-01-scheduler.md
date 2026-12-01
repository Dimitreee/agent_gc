# agent-gc sched Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `agent-gc sched` — квоты токенов и остановка «поплывших» агентов через хуки Claude Code.

**Architecture:** Хуки `PreToolUse` / `PostToolUse` / `UserPromptSubmit` вызывают `agent-gc sched --hook …`. `post` пишет журнал вызовов, `pre` сверяет новый вызов с журналом, транскриптом и файлом лимита подписки и выводит ничего / заметку / отказ. Обёртка `statusLine` сохраняет `rate_limits`. Логика — в `crates/core/src/sched/`, запуск и установка — в `crates/cli/src/sched.rs`.

**Tech Stack:** Rust 2021, serde_json, chrono, существующие `config_edit::edit_json` / `write_atomic`, assert_cmd для CLI-тестов.

**Spec:** `docs/superpowers/specs/2026-12-01-scheduler-design.md`

## Global Constraints

- Всё, что видят пользователь и агент, — на английском. Статусы — слова без иконок: `running`, `warned`, `stopped`, `resumed`.
- Формат текста агенту: `agent-gc: <status> — <reason>. <instruction>` (тексты — в спеке, раздел «Решение»).
- Пропуск вызова — **пустой stdout**. `permissionDecision:"allow"` не выводить никогда.
- Хук при любой ошибке: exit 0, пустой stdout. `writeln!` вместо `println!` (закрытый stdout).
- Хук не вызывает `Engine::system()` (сканирует установки — дорого); открывает только `Store`.
- Бюджет хука: p95 ≤ 30 мс на транскрипте 900k-сессии.
- В журнал и состояние — только хэши команд/ошибок/результатов, не тексты.
- Никаких сетевых вызовов, никаких сигналов процессам.
- Пороги по умолчанию: окно 80%; сессия 300 000; субагент 160 000 / 240 000 (заглушки до Task 10); same command 3/5 (с тем же результатом), same error 3/4, edit ping-pong 2/3.
- Не считаются для same command: `TaskOutput`, `BashOutput`, `Monitor`, `Read`, Bash-команды, начинающиеся с `sleep `.
- Read-only инструменты, пропускаемые у `stopped`: `Read`, `Grep`, `Glob`, `LS`.
- Журнал: последние 50 записей на агента. Ping-pong: окно 20 записей. Свежесть `rate_limits`: 10 минут.
- По умолчанию выключено. Десктопное приложение не меняется.

## Review Focus

1. **Параллельные вызовы инструментов одного агента** — два `post` пишут журнал одновременно: допустима потеря записи, недопустим битый файл. Тест в Task 4.
2. **`settings.json` без `hooks` / с чужими хуками на тех же событиях / с чужим `statusLine`** — `on`+`off` возвращают файл байт в байт. Тест в Task 9.
3. **Повтор команды, который даёт новый результат** (`cargo test` во время починки) — не должен останавливать. Тест в Task 5.
4. **Транскрипт обрезан/переписан (compaction, смещение > длины файла)** — счётчик не падает и не застревает: перечитать с хвоста. Тест в Task 6.
5. **Остановленная основная сессия** — следующее сообщение пользователя снимает остановку, иначе тупик. Тест в Task 8.

---

### Task 1: Проверить механику Claude Code на живой машине

Не код продукта. Результат — раздел «Проверено (2.1.326)» в конце спеки и константы для Task 8.

**Files:**
- Create: `scripts/sched-probe.sh` (временный хук-зонд: пишет stdin в `$PROBE_DIR/<event>-<ts>.json`, для `PreToolUse` печатает JSON из `$PROBE_OUT`, если задан)
- Modify: `docs/superpowers/specs/2026-12-01-scheduler-design.md` (добавить раздел «Проверено»)

**Interfaces:**
- Produces: `DENY_INEFFECTIVE_MODES: &[&str]` (значения `permission_mode`, где `deny` не действует; возможно пустой), вывод о том, как найти транскрипт субагента по `agent_id`, канал заметок (`pre` или `post`).

- [ ] **Step 1:** Настройки пользователя не трогаем: хуки зонда передаём через `claude -p --settings <tmp-file>` в пустой временной папке. Запустить `claude -p "run: echo hi; then spawn an Explore subagent that runs ls"` с зондом на `PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `statusLine`.
- [ ] **Step 2:** Проверить п. 2: `agent_id` из входа хука субагента == `<id>` в `<project>/<sessionId>/subagents/agent-<id>.jsonl`. Записать, есть ли `permission_mode` во входе.
- [ ] **Step 3:** Проверить п. 3: `PROBE_OUT='{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"probe"}}'` в режимах default, `acceptEdits`, `bypassPermissions` (`--permission-mode`), auto. Записать, где вызов не выполнился.
- [ ] **Step 4:** Проверить п. 4: `additionalContext` из `PreToolUse` — ищем текст в транскрипте как вложение, видимое модели.
- [ ] **Step 5:** Проверить п. 1: в живой интерактивной сессии (iTerm2) поменять `settings.json` — срабатывает ли новый хук без перезапуска. Записать.
- [ ] **Step 6:** Записать результаты и выбранные запасные варианты (они уже в спеке) в раздел «Проверено». Удалить зонд. Commit: `docs(sched): verified Claude Code hook mechanics`.

---

### Task 2: Общий код установки хуков

**Files:**
- Create: `crates/core/src/claude/hooks_install.rs`
- Modify: `crates/core/src/claude/mod.rs` (`pub mod hooks_install;`), `crates/cli/src/notice.rs` (использовать новый модуль, удалить `edit_settings`/`remove_ours`)

**Interfaces:**
- Produces:
  - `pub fn set_hook(settings: &mut Value, event: &str, matcher: Option<&str>, command: &str, on: bool, is_ours: &dyn Fn(&str) -> bool) -> anyhow::Result<()>` — поведение `notice.rs` (не дублирует, заменяет переехавший бинарник, `off` удаляет своё и пустые контейнеры), для любого события; `matcher` пишется в группу, если `Some`.
  - `pub fn command_for(exe: &Path, args: &str) -> String` — путь в кавычках при пробелах.
  - `pub fn is_agent_gc_command(command: &str, args: &str) -> bool`.

- [ ] **Step 1: тесты** в `hooks_install.rs`: `pre_tool_use_round_trip_keeps_foreign_hooks` (в `PreToolUse` есть чужая группа `{"matcher":"Bash","hooks":[{"type":"command","command":"/bin/x"}]}`; `on` → 2 группы, наша с `"matcher":"*"`; `off` → JSON равен исходному), `moved_binary_is_replaced_not_doubled`, `off_removes_empty_containers`.
- [ ] **Step 2:** `cargo test -p agent-gc-core hooks_install` — FAIL (нет модуля).
- [ ] **Step 3:** Реализовать, перенеся логику из `notice.rs`; `notice.rs` вызывает `set_hook(v, "SessionStart", None, &command_for(exe, "notice --hook"), on, &|c| is_agent_gc_command(c, "notice --hook"))`.
- [ ] **Step 4:** `cargo test --workspace` — PASS (включая старые тесты `notice.rs`).
- [ ] **Step 5:** Commit `refactor: shared Claude hook install code`.

---

### Task 3: Модель sched и настройки

**Files:**
- Create: `crates/core/src/sched/mod.rs`, `crates/core/src/sched/fp.rs`
- Modify: `crates/core/src/lib.rs` (`pub mod sched;`), `crates/core/src/store.rs` (`Settings.sched`), `crates/core/src/engine.rs` (вынести `pub fn data_dir(env: &HashMap<String,String>) -> Result<PathBuf>` из `Engine::system`)

**Interfaces:**
- Produces:
  - `#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)] #[serde(rename_all="lowercase")] pub enum Status { #[default] Running, Warned, Stopped, Resumed }` с `fn as_str(&self) -> &'static str`.
  - `pub struct Verdict { pub status: Status, pub reason: String }` (reason — английская фраза без точки, напр. `same error 4 times in a row`).
  - `pub struct SchedSettings { enabled: bool, window_warn_pct: u8 = 80, session_warn_tokens: u64 = 300_000, subagent_soft_tokens: u64 = 160_000, subagent_hard_tokens: u64 = 240_000, same_cmd: (u32,u32) = (3,5), same_err: (u32,u32) = (3,4), ping_pong: (u32,u32) = (2,3), prev_status_line: BTreeMap<String, Value> }` — все поля `#[serde(default)]` с этими значениями; `Settings.sched: SchedSettings` `#[serde(default)]`. `prev_status_line`: ключ — `config_dir` установки, значение — прежний `statusLine` или `Value::Null`, если его не было.
  - `pub fn sched_dir(store_root: &Path) -> PathBuf` = `<root>/sched`.
  - `fp.rs`: `pub fn fp(s: &str) -> u64` (FNV-1a 64 — стабилен между версиями бинарника), `pub fn norm_cmd(tool: &str, input: &Value) -> String` (Bash: `command` с обрезанными хвостовыми пробелами; иначе канонический JSON с сортированными ключами), `pub fn norm_text(s: &str) -> String` (цифровые последовательности → `#`, hex-последовательности ≥ 8 символов → `#h`, пути под `/tmp/`, `/var/folders/`, `/private/tmp/` → `<tmp>`).

- [ ] **Step 1: тесты:** `settings_without_sched_get_defaults` (старый `settings.json` без `sched` → `window_warn_pct == 80`, `same_err == (3,4)`), `fp_is_stable` (`fp("abc") == 0xe71fa2190541574b`), `norm_text_masks_numbers_hex_tmp` (`norm_text("error at line 42 in /tmp/x7/a.rs id deadbeef01")` == `"error at line # in <tmp> id #h"`), `norm_cmd_canonical_json_order` (`{"b":1,"a":2}` и `{"a":2,"b":1}` → одна строка).
- [ ] **Step 2:** запустить — FAIL.
- [ ] **Step 3:** реализовать.
- [ ] **Step 4:** `cargo test --workspace` — PASS.
- [ ] **Step 5:** Commit `feat(sched): model, settings, fingerprints`.

---

### Task 4: Журнал вызовов и хук `post`

**Files:**
- Create: `crates/core/src/sched/journal.rs`
- Modify: `crates/core/src/engine.rs` (вызов `prune_stale` в проходе уборки)

**Interfaces:**
- Consumes: `fp`, `norm_cmd`, `norm_text`, `sched_dir` (Task 3).
- Produces:
  - `#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)] pub struct Record { pub ts: DateTime<Utc>, pub tool: String, pub cmd_fp: u64, pub res_fp: u64, pub err: bool, pub err_fp: Option<u64>, pub edit: Option<EditRec> }`, `pub struct EditRec { pub file: String, pub old_fp: u64, pub new_fp: u64 }`.
  - `pub fn record_from_post(input: &Value, now: DateTime<Utc>) -> Option<Record>` — ошибка: `tool_response.is_error == true` или (Bash) `tool_response.exit_code/returncode != 0` или `interrupted`; `err_fp = fp(norm_text(текст ошибки))`; `res_fp = fp(norm_text(tool_response как строка))`; `edit` для `Edit`/`MultiEdit` (первая правка)/`Write` (`old_fp` = fp(""), для Write).
  - `pub fn agent_key(input: &Value) -> String` — `agent_id` или `"main"`.
  - `pub fn journal_path(dir: &Path, session: &str, agent: &str) -> PathBuf` = `<dir>/<session>/<agent>.jsonl`.
  - `pub fn append(path: &Path, rec: &Record) -> Result<()>` — дописать строку; если строк > 50 — переписать последними 50 через `write_atomic`. Запись строки — одним `write` в файл с `O_APPEND`.
  - `pub fn tail(path: &Path, n: usize) -> Vec<Record>` — битые строки пропускать.
  - `pub fn prune_stale(dir: &Path, live_sessions: &HashSet<String>, now: DateTime<Utc>) -> usize` — удалить папки сессий не из `live_sessions` с mtime старше 24 ч.

- [ ] **Step 1: тесты:** `bash_nonzero_exit_is_error`, `edit_record_has_old_and_new_fp`, `append_trims_to_50`, `tail_skips_broken_lines`, `concurrent_appends_never_corrupt` (8 потоков × 20 `append` → каждая строка файла парсится; строк ≤ 50), `prune_keeps_live_and_recent`.
- [ ] **Step 2:** FAIL.
- [ ] **Step 3:** реализовать; в `engine.rs` найти проход уборки (где вызываются коллекторы) и вызвать `prune_stale` с id живых сессий (из `<config_dir>/sessions/*.json` → `sessionId`; если файлов нет — пустое множество, тогда работает только правило 24 ч).
- [ ] **Step 4:** PASS `cargo test --workspace`.
- [ ] **Step 5:** Commit `feat(sched): tool call journal`.

---

### Task 5: Детектор «брейнлага»

**Files:**
- Create: `crates/core/src/sched/lag.rs`

**Interfaces:**
- Consumes: `Record`, `SchedSettings`, `Verdict`, `fp`/`norm_cmd` (Tasks 3–4).
- Produces:
  - `pub struct Call { pub tool: String, pub cmd_fp: u64, pub is_sleep: bool, pub edit: Option<EditRec> }`, `pub fn call_from_pre(input: &Value) -> Call`.
  - `pub fn detect(journal: &[Record], next: &Call, s: &SchedSettings) -> Option<Verdict>` — самый жёсткий из трёх правил.

Правила (N — число одинаковых подряд, **включая** `next`):
- same command: хвост журнала из записей с `cmd_fp == next.cmd_fp` подряд и одинаковым `res_fp` у всех них; N = длина хвоста + 1. Исключённые инструменты и `is_sleep` → правило не срабатывает. Reason: `same command {N} times in a row`.
- same error: хвост журнала подряд с `err == true` и одинаковым `err_fp`; N = длина хвоста (`next` не учитывается — ошибки ещё нет). Reason: `same error {N} times in a row`.
- edit ping-pong: среди последних 20 записей — правки того же `file`, где `new_fp` записи равен `old_fp` более ранней записи того же файла; N = число таких возвратов (+1, если `next.edit` тоже возвращает). Reason: `edit of {basename} undone {N} times`.
- `warned` при N ≥ первого порога, `stopped` при N ≥ второго.

- [ ] **Step 1: тесты:** `same_command_warns_at_3_stops_at_5`, `same_command_with_changing_result_never_triggers` (5 × `cargo test` с разными `res_fp` → `None`), `read_and_polling_are_ignored`, `same_error_warns_at_3_stops_at_4` (reason `"same error 4 times in a row"`), `different_errors_reset_the_count`, `ping_pong_warns_at_2_stops_at_3`, `worst_rule_wins`.
- [ ] **Step 2:** FAIL. **Step 3:** реализовать. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(sched): stuck-agent detector`.

---

### Task 6: Учёт токенов из транскриптов

**Files:**
- Create: `crates/core/src/sched/usage.rs`

**Interfaces:**
- Produces:
  - `#[derive(Serialize, Deserialize, Default, Clone)] pub struct Cursor { pub offset: u64, pub len_seen: u64 }`.
  - `pub fn main_context(path: &Path, cur: &mut Cursor) -> Option<u64>` — input + cache_read + cache_creation последнего ответа `assistant` с `usage`; первый вызов (offset 0) и файл > 256 КБ → читать с `len − 256 КБ`, пропустив первую неполную строку.
  - `pub fn subagent_new_tokens(path: &Path, cur: &mut Cursor, acc: &mut u64)` — прибавить к `acc` input + cache_creation + output каждого нового ответа; ответы с одинаковым `message.id` считать один раз (стрим пишет несколько строк на ответ — держать последний id в `Cursor`, добавив поле `last_msg_id: Option<String>`).
  - `pub fn subagent_transcript(transcript_path: &Path, session_id: &str, agent_id: &str) -> Option<PathBuf>` — `<dir(transcript_path)>/<session_id>/subagents/agent-<agent_id>.jsonl`; если нет — по выводам Task 1 (например, поиск в `subagents/*.meta.json`); не нашли — `None` (квота субагента выключена).
  - Если длина файла < `len_seen` (переписан) — сбросить `Cursor` и (для субагента) `acc`, читать заново.

- [ ] **Step 1: тесты:** `main_context_is_last_usage` (две строки usage → берётся вторая), `main_context_reads_only_appended_tail` (после первого вызова дописать строку → offset растёт, результат — новая строка), `big_file_starts_from_last_256k`, `subagent_sum_excludes_cache_read`, `subagent_counts_streamed_message_once`, `truncated_file_resets_cursor`.
- [ ] **Step 2:** FAIL. **Step 3:** реализовать. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(sched): incremental token accounting`.

---

### Task 7: Окно подписки и обёртка строки состояния

**Files:**
- Create: `crates/core/src/sched/window.rs`, `crates/cli/src/sched.rs` (пока только `run_statusline`)
- Modify: `crates/cli/src/main.rs` (ранний выход для `sched --statusline` до `Engine::system()`, как у `notice --hook`)

**Interfaces:**
- Produces:
  - `pub struct Window { pub five_hour_pct: f64, pub resets_at: Option<DateTime<Utc>>, pub captured_at: DateTime<Utc> }` (+ `seven_day_pct: Option<f64>`).
  - `pub fn capture(dir: &Path, statusline_input: &Value, now: DateTime<Utc>) -> Result<()>` — пишет `<sched_dir>/rate_limits.json`, если есть `rate_limits.five_hour.used_percentage`; `resets_at` — секунды Unix.
  - `pub fn current(dir: &Path, now: DateTime<Utc>) -> Option<Window>` — `None`, если файла нет или `captured_at` старше 10 минут.
  - CLI: `agent-gc sched --statusline --install <config_dir>` → читает stdin; `capture` (ошибки игнорируются); берёт `prev_status_line[config_dir]` из настроек; если это `{"type":"command","command":c}` — запускает `sh -c c`, передаёт тот же stdin, печатает его stdout (таймаут 5 с, при ошибке — пустая строка); иначе — пустая строка.

- [ ] **Step 1: тесты:** core: `capture_then_current`, `stale_window_is_none` (captured 11 минут назад), `no_rate_limits_writes_nothing`. CLI (`crates/cli/tests/cli.rs`): `statusline_passes_stdin_to_previous_command` (prev = `cat`; stdin `{"x":1,"rate_limits":{"five_hour":{"used_percentage":64,"resets_at":4102444800}}}` → stdout == stdin, `rate_limits.json` с 64), `statusline_without_previous_prints_empty_line`.
- [ ] **Step 2:** FAIL. **Step 3:** реализовать. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(sched): subscription window via status line wrapper`.

---

### Task 8: Решение и хуки `pre` / `post` / `prompt`

**Files:**
- Create: `crates/core/src/sched/decide.rs`
- Modify: `crates/cli/src/sched.rs` (`run_hook(kind)`), `crates/cli/src/main.rs` (ранний выход `sched --hook pre|post|prompt`)

**Interfaces:**
- Consumes: всё из Tasks 3–7; `DENY_INEFFECTIVE_MODES` из Task 1.
- Produces:
  - `#[derive(Serialize, Deserialize, Default)] pub struct AgentState { pub status: Status, pub reason: String, pub last_note: Option<String>, pub cursor: Cursor, pub sub_tokens: u64, pub resumed_calls: u8 }`, файл `<sched_dir>/<session>/<agent>.state.json` (терпим к неизвестным полям, битый → default).
  - `pub enum Output { Silent, Note(String), Deny(String) }`.
  - `pub fn decide(st: &mut AgentState, call: &Call, journal: &[Record], ctx_tokens: Option<u64>, window: Option<&Window>, is_subagent: bool, mode: Option<&str>, s: &SchedSettings) -> Output`.
  - `pub fn output_json(event: &str, o: &Output) -> Option<String>` — `Note` → `{"hookSpecificOutput":{"hookEventName":<event>,"additionalContext":t}}`; `Deny` → `{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":t}}`.
  - `pub fn on_prompt(st: &mut AgentState)` — основная сессия: `status = Resumed`, `resumed_calls = 1`; журнал основной сессии обрезается до нуля (счётчики сброшены).

Логика `decide` (по спеке, раздел «Решение»):
1. `st.status == Stopped`: если `call.tool` в read-only — `Silent`; иначе `Deny(тот же текст)`.
2. Кандидаты: `lag::detect`; квота (субагент: `sub_tokens ≥ hard` → stopped `subagent quota of {hard/1000}k tokens used`, `≥ soft` → warned `subagent used {k}k of its {hard/1000}k quota`; основная: `ctx ≥ session_warn` → warned `context is {k}k tokens`); окно (`pct ≥ window_warn_pct` → warned `{pct}% of the 5-hour subscription window used (resets HH:MM)` — время локальное).
3. Самый жёсткий → `st.status/reason`. `Resumed` держится один вызов, затем `Running`.
4. Текст = `agent-gc: {status} — {reason}. {instruction}`; инструкции — из спеки дословно.
5. `Stopped` и `mode ∈ DENY_INEFFECTIVE_MODES` → `Note`, а в `reason` дописать ` (stop unavailable in {mode})`.
6. `Warned` → `Note`, только если текст ≠ `last_note`; запомнить.

`run_hook(kind)`: прочитать stdin; открыть `Store::open(data_dir(env))` без `Engine`; если `!settings.sched.enabled` → тишина; `post` → `journal::append`; `pre` → загрузить состояние, журнал (`tail(50)`), токены (`main_context` или `subagent_new_tokens` по `subagent_transcript`), окно → `decide` → печать → сохранить состояние через `write_atomic`; `prompt` → `on_prompt` для `main`. Любой `Err`/паника (`catch_unwind`) → тишина, exit 0.

- [ ] **Step 1: тесты** (core `decide.rs`): `stopped_denies_writes_allows_reads`, `warn_note_not_repeated` (два одинаковых `warned` подряд → `Note`, затем `Silent`), `subagent_hard_quota_stops` (текст ровно `"agent-gc: stopped — subagent quota of 240k tokens used. Return what you have found to the parent."`), `main_session_never_stopped_by_tokens` (ctx 900k → максимум `Warned`), `ineffective_mode_turns_stop_into_note`, `prompt_resumes_stopped_main_session` (Review Focus 5: stopped → `on_prompt` → следующий `decide` с обычным вызовом → `Silent`, статус `Resumed`, ещё один → `Running`). CLI: `hook_never_prints_allow` (ни на одном выходе нет `"allow"`), `hook_is_silent_on_garbage_stdin` (stdin `not json` → exit 0, пустой stdout), `hook_is_silent_when_disabled`.
- [ ] **Step 2:** FAIL. **Step 3:** реализовать. **Step 4:** `cargo test --workspace` PASS.
- [ ] **Step 5:** Commit `feat(sched): hook decisions`.

---

### Task 9: `agent-gc sched on|off|status|release` и документация

**Files:**
- Modify: `crates/cli/src/sched.rs`, `crates/cli/src/main.rs` (ветка `Some("sched")`, `USAGE`), `README.md`, `docs/os-analogy.md` (если есть в ветке — строка «Планировщик»: «agent-gc sched (v1: квоты, остановка)»)

**Interfaces:**
- Consumes: `set_hook`, `command_for`, `is_agent_gc_command` (Task 2); `SchedSettings` (Task 3).
- Produces: CLI-команды.

Поведение:
- `on`: печатает список изменений по каждой установке Claude («adds PreToolUse, PostToolUse, UserPromptSubmit hooks and wraps statusLine in <config_dir>/settings.json»), спрашивает `y/N` на TTY; без TTY требует `--yes`. Затем для каждой установки: три хука (`matcher:"*"` у Pre/Post) и `statusLine` → `{"type":"command","command":"<exe> sched --statusline --install <config_dir>"}`; прежний `statusLine` (или `Null`) → `prev_status_line[config_dir]`, если там ещё не наш. `enabled = true`. Печатает: `sched is on in {n} installation(s); running sessions may need a restart` (последняя часть — только если Task 1 показал, что без перезапуска не подхватывается).
- `off`: снять хуки; если текущий `statusLine` — наш, вернуть `prev_status_line` (`Null` → удалить ключ); если пользователь его поменял — не трогать. `enabled = false`.
- `status`: включено ли, по установкам; окно (`five_hour {pct}% · resets HH:MM` или `window unknown`); строки агентов со статусом не `running`: `{session[..8]} {agent} {status} — {reason}`.
- `release <id>`: найти `state.json` по префиксу id сессии или агента; `status = Resumed`, журнал агента очистить.

- [ ] **Step 1: тесты** (`cli.rs`): `sched_on_off_restores_settings_byte_for_byte` (Review Focus 2: исходный `settings.json` с чужим `PreToolUse` хуком и `statusLine` `{"type":"command","command":"my-line"}` → `on --yes` → `off` → байты равны исходным), `sched_on_without_tty_needs_yes`, `sched_off_leaves_user_changed_statusline`, `sched_release_resumes_stopped_agent`, `sched_status_lists_stopped_with_reason`.
- [ ] **Step 2:** FAIL. **Step 3:** реализовать; README — раздел `agent-gc sched` (что делает, статусы, как снять остановку, `off`). **Step 4:** PASS, `tests/e2e.sh` PASS.
- [ ] **Step 5:** Commit `feat(sched): on/off/status/release`.

---

### Task 10: Пороги по данным и замер скорости

**Files:**
- Create: `crates/cli/examples/sched_calibrate.rs`
- Modify: `crates/core/src/sched/mod.rs` (значения по умолчанию), спека (раздел «Проверено» — цифры)

**Interfaces:**
- Consumes: `usage`, `journal::record_from_post`-эквивалент из транскрипта, `lag::detect`.

- [ ] **Step 1:** Пример: по всем установкам Claude (через `Engine::system()`), транскрипты за 14 дней: (а) p50/p75/p95 «новых» токенов субагентов; (б) реконструировать вызовы инструментов из пар `tool_use`/`tool_result` основной сессии и прогнать `lag::detect` с текущими порогами → сколько `warned`/`stopped` в день на сессию; (в) время `sched --hook pre` на самом большом транскрипте: 200 прогонов, p95.
- [ ] **Step 2:** `cargo run --release --example sched_calibrate` на машине пользователя. Записать вывод.
- [ ] **Step 3:** Значения по умолчанию: субагент soft ≈ p75, hard ≈ p95 (округлить до 10k). Если `stopped` основной сессии > 1 в день — поднять вторые пороги брейнлага на 1 и повторить. Если p95 хука > 30 мс — сообщить контроллеру (спека: подсчёт токенов в демон), не продолжать.
- [ ] **Step 4:** обновить тест `settings_without_sched_get_defaults` под новые значения; `cargo test --workspace` PASS.
- [ ] **Step 5:** Commit `feat(sched): calibrated defaults`. Цифры — в описание PR.
