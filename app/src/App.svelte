<script lang="ts">
  import { onMount } from "svelte";
  import { api, type JournalEntry, type Report } from "./lib/api";
  import { cleanedFiles, firstOf, formatBytes, formatTokens, formatUntil, garbageRow, idleSources, needsSwitchOffConsent, nothingCleaned, restorableLabel, splitRestorable, repoBudgetRow } from "./lib/format";
  import { pickLanguage, t } from "./lib/i18n";
  import SourceRow from "./components/SourceRow.svelte";

  const lang = pickLanguage(navigator.language);
  const FIRST = 8;

  let report = $state<Report | null>(null);
  let selected = $state<string | null>(null);
  let busy = $state(false);
  let toggled = $state(false);
  let expanded = $state(false);
  let showGarbage = $state(false);
  let askingOff = $state(false);
  let journal = $state<JournalEntry[] | null>(null);
  let error = $state<string | null>(null);

  const install = $derived(report?.installs.find((i) => i.install.id === selected) ?? report?.installs[0] ?? null);
  const sources = $derived(install?.sources ?? []);
  const idleList = $derived(idleSources(sources));
  const idleTokens = $derived(idleList.reduce((n, s) => n + s.tokens, 0));
  const visible = $derived(expanded ? sources : sources.slice(0, FIRST));
  const idle = $derived(report?.garbage.filter((g) => g.kind === "IdleSession") ?? []);
  const auto = $derived(report?.garbage.filter((g) => g.auto) ?? []);
  const autoBytes = $derived(auto.reduce((n, g) => n + g.bytes, 0));
  const cleaned = $derived(report?.cleaned_today);
  const split = $derived(splitRestorable(report?.restorable ?? []));
  // Every automatic switch-off is listed; files and helpers show the newest few.
  const switchedOff = $derived(split.switchedOff);
  const back = $derived(firstOf(split.other, 3));

  async function run(f: () => Promise<Report>) {
    busy = true;
    error = null;
    try {
      report = await f();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  function toggle(sourceId: string, on: boolean) {
    if (!install) return;
    toggled = true;
    run(() => api.setEnabled(install.install.id, sourceId, on));
  }

  function switchOffUnused() {
    if (!install) return;
    const id = install.install.id;
    askingOff = false;
    toggled = true;
    run(() => api.switchOffUnused(id));
  }

  function end(id: string) {
    const [pid, start] = id.split(":").map(Number);
    run(() => api.terminate(pid, start));
  }

  async function openJournal() {
    journal = await api.journal();
  }

  onMount(() => {
    run(api.report);
    const off = api.onReport((r) => (report = r));
    return () => off.then((f) => f());
  });
</script>

<main>
  {#if journal}
    <header><button class="link" onclick={() => (journal = null)}>← {t(lang, "back")}</button><h2>{t(lang, "journal")}</h2></header>
    <ul class="journal">
      {#each journal.toReversed() as e}
        <li><span>{new Date(e.at).toLocaleTimeString(lang, { hour: "2-digit", minute: "2-digit" })}</span><span class="target" title={[e.target, e.detail].filter(Boolean).join("\n")}>{e.action} · {e.label || e.target.split("/").pop()}</span><span>{e.bytes ? formatBytes(e.bytes) : ""}</span></li>
      {/each}
    </ul>
  {:else}
    <header>
      {#if report && report.installs.length > 1}
        <select bind:value={selected} onchange={() => { expanded = false; askingOff = false; }}>
          {#each report.installs as i}<option value={i.install.id}>{i.install.agent} · {i.install.label}</option>{/each}
        </select>
      {:else}
        <span class="label">{install ? `${install.install.agent} · ${install.install.label}` : "Agent GC"}</span>
      {/if}
      <button class="icon" title={t(lang, "rescan")} disabled={busy} onclick={() => run(api.rescan)}>{busy ? "…" : "↻"}</button>
    </header>

    {#if !report}
      <p class="muted center">{t(lang, "scanning")}</p>
    {:else if install}
      <section class="headline">
        {#if install.headline != null}
          <div><span class="big">{formatTokens(install.headline)}</span> <span class="muted">{t(lang, "tokensAtStart")}</span></div>
          {#if install.week_ago != null}<div class="muted small">{t(lang, "wasWeekAgo", { n: formatTokens(install.week_ago) })}</div>{/if}
        {:else}
          <div class="muted">{t(lang, "noData")}</div>
        {/if}
      </section>

      <section class="list">
        {#each idle as g (g.id)}
          <div class="idle"><div class="text"><span>{t(lang, "idle")}</span><span class="note">{g.label}</span></div><button disabled={busy} onclick={() => end(g.id)}>{t(lang, "end")}</button></div>
        {/each}
        {#each visible as s (s.id)}
          <SourceRow source={s} {lang} {busy} onToggle={(on) => toggle(s.id, on)} />
        {/each}
        {#if sources.length > FIRST}
          <button class="link" onclick={() => (expanded = !expanded)}>{expanded ? t(lang, "less") : t(lang, "more", { n: sources.length - FIRST })}</button>
        {/if}
        {#if idleList.length}
          {#if askingOff}
            <div class="ask"><p class="small">{t(lang, "offUnusedAsk", { n: idleList.length })}</p><button class="primary" disabled={busy} onclick={switchOffUnused}>{t(lang, "yes")}</button> <button class="link" onclick={() => (askingOff = false)}>{t(lang, "cancel")}</button></div>
          {:else}
            <button class="link" disabled={busy} onclick={() => (askingOff = true)}>{t(lang, "offUnused", { n: idleList.length, tokens: formatTokens(idleTokens) })}</button>
          {/if}
        {/if}
        {#if toggled}<p class="muted small">{t(lang, "takesEffect")}</p>{/if}
      </section>
    {/if}

    {#if error}<p class="error">{t(lang, "error")}: {error}</p>{/if}

    {#if report}
      <footer>
        {#if report.clean_errors.length}
          <p class="error" title={report.clean_errors.join("\n")}>{t(lang, "cleanErrors", { n: report.clean_errors.length, first: report.clean_errors[0] })}</p>
        {/if}
        {#if report.repo_budgets?.length}
          <p class="muted small">{t(lang, "overRepoBudget")}</p>
          <ul class="garbage">
            {#each report.repo_budgets as b (b.repo + b.install)}{@const row = repoBudgetRow(b)}
              <li title={b.repo}><span>{row.label}</span><span class="muted">{row.line}</span></li>
            {/each}
          </ul>
        {/if}
        {#if needsSwitchOffConsent(report)}
          <p class="muted small">{t(lang, "switchOffConsent")}</p>
          <button class="primary" disabled={busy} onclick={() => run(api.confirmAutoSwitchOff)}>{t(lang, "allow")}</button>
        {/if}
        {#if !report.auto_clean_confirmed}
          <button class="link" onclick={() => (showGarbage = !showGarbage)}>{t(lang, "canClean", { bytes: formatBytes(autoBytes), n: auto.length })}</button>
          {#if showGarbage}
            <p class="muted small">{t(lang, "cleanAutoHint")}</p>
            <ul class="garbage">{#each auto as g}{@const row = garbageRow(g, lang)}<li><span title={g.id}>{row.label}</span><span>{row.size}</span></li>{/each}</ul>
          {/if}
          <button class="primary" disabled={busy} onclick={() => run(api.confirmAutoClean)}>{t(lang, "cleanAuto")}</button>
        {:else if cleaned && cleanedFiles(cleaned)}
          <button class="link" onclick={openJournal}>
            ✓ {t(lang, "cleanedToday", { bytes: formatBytes(cleaned.bytes + cleaned.held) })}{cleaned.processes ? `, ${t(lang, "processes", { n: cleaned.processes })}` : ""}{cleaned.worktrees ? `, ${t(lang, "worktrees", { n: cleaned.worktrees })}` : ""}
          </button>
        {:else if !cleaned || nothingCleaned(cleaned)}
          <span class="muted small">{t(lang, "nothingCleaned")}</span>
        {/if}
        {#if cleaned?.sources}<p class="muted small">{t(lang, "switchedOff", { n: cleaned.sources, tokens: formatTokens(cleaned.tokens ?? 0) })}</p>{/if}
        {#if switchedOff.length}
          <p class="muted small">{t(lang, "switchedOffAuto")}</p>
          <ul class="garbage">
            {#each switchedOff as e (e.id)}
              <li><span title={e.original}>{restorableLabel(e)}</span><span class="muted">{t(lang, "switchedOffRow")}</span><button class="link" disabled={busy} onclick={() => run(() => api.restore(e.id))}>{t(lang, "bringBack")}</button></li>
            {/each}
          </ul>
        {/if}
        {#if back.shown.length}
          <p class="muted small">{t(lang, "restorable")}{cleaned?.held ? ` · ${t(lang, "heldBack", { bytes: formatBytes(cleaned.held) })}` : ""}</p>
          <ul class="garbage">
            {#each back.shown as e (e.id)}
              <li><span title={e.original}>{e.label}</span><span class="muted">{t(lang, "until", { t: formatUntil(e.expires, new Date(), lang) })}</span><button class="link" disabled={busy} onclick={() => run(() => api.restore(e.id))}>{t(lang, "restore")}</button></li>
            {/each}
          </ul>
          {#if back.rest}<p class="muted small">{t(lang, "andMore", { n: back.rest })}</p>{/if}
        {/if}
      </footer>
    {/if}
  {/if}
</main>

<style>
  :global(:root) {
    --bg: #fbfaf7; --fg: #1d1d1b; --muted: #75736c; --line: #ebe8e1; --accent: #1f6f70; --track: #cfccc4; --warn: #a2551b;
    color-scheme: light dark;
  }
  @media (prefers-color-scheme: dark) {
    :global(:root) { --bg: #1c1c1e; --fg: #ececea; --muted: #9a9892; --line: #2e2e30; --accent: #3a9e9f; --track: #4a4a4d; --warn: #e3a06a; }
  }
  :global(html, body) { margin: 0; height: 100%; background: var(--bg); color: var(--fg); font: 14px/1.35 -apple-system, BlinkMacSystemFont, "Segoe UI", Ubuntu, sans-serif; user-select: none; -webkit-user-select: none; }
  main { display: flex; flex-direction: column; height: 100vh; padding: 12px 16px; box-sizing: border-box; }
  header { display: flex; align-items: center; gap: 8px; min-height: 28px; }
  header h2 { font-size: 14px; margin: 0; }
  select { flex: 1; font: inherit; background: transparent; color: inherit; border: 1px solid var(--line); border-radius: 6px; padding: 3px 6px; }
  .label { flex: 1; color: var(--muted); }
  .headline { padding: 14px 0 10px; }
  .big { font-size: 34px; font-weight: 600; font-variant-numeric: tabular-nums; letter-spacing: -0.5px; }
  .list { flex: 1; overflow-y: auto; }
  .idle { display: flex; align-items: center; gap: 10px; padding: 7px 0; border-bottom: 1px solid var(--line); }
  .idle .text, .text { flex: 1; display: flex; flex-direction: column; min-width: 0; }
  .note { font-size: 12px; color: var(--warn); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  footer { border-top: 1px solid var(--line); padding-top: 10px; display: flex; flex-direction: column; gap: 6px; }
  button { font: inherit; color: inherit; background: transparent; border: 1px solid var(--line); border-radius: 6px; padding: 4px 10px; cursor: pointer; }
  button:disabled { opacity: 0.5; cursor: default; }
  button.primary { background: var(--accent); border-color: var(--accent); color: white; padding: 7px 10px; }
  button.link { border: none; padding: 4px 0; text-align: left; color: var(--accent); }
  button.icon { border: none; font-size: 16px; padding: 0 4px; }
  .muted { color: var(--muted); }
  .small { font-size: 12px; margin: 4px 0; }
  .center { text-align: center; margin-top: 40%; }
  .error { color: var(--warn); font-size: 12px; }
  ul { list-style: none; margin: 0; padding: 0; font-size: 12px; max-height: 140px; overflow-y: auto; }
  ul.journal { max-height: none; flex: 1; font-size: 13px; }
  li { display: flex; gap: 8px; padding: 3px 0; }
  li span:nth-child(1) { flex: none; color: var(--muted); }
  .garbage li span:first-child { flex: 1; color: inherit; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .target { flex: 1; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
</style>
