<script lang="ts">
  import type { Source } from "../lib/api";
  import { formatTokens } from "../lib/format";
  import { flagLabel, t, type Lang } from "../lib/i18n";

  let { source, lang, busy, onToggle }: { source: Source; lang: Lang; busy: boolean; onToggle: (on: boolean) => void } = $props();
  const name = $derived(source.id === "other" ? t(lang, "other") : source.name);
  const notes = $derived(source.flags.map((f) => flagLabel(f, lang)).join(" · "));
  const warn = $derived(source.flags.some((f) => f.type !== "unused" && f.type !== "remote"));
</script>

<div class="row" class:off={!source.enabled}>
  <div class="text">
    <span class="name" title={source.name}>{name}</span>
    {#if notes}<span class="note" class:warn>{notes}</span>{/if}
  </div>
  <span class="tokens">{source.approx ? "≈" : ""}{formatTokens(source.tokens)}</span>
  {#if source.toggleable}
    <label class="switch" aria-label={name}>
      <input type="checkbox" checked={source.enabled} disabled={busy} onchange={(e) => onToggle((e.target as HTMLInputElement).checked)} />
      <span></span>
    </label>
  {:else}
    <span class="switch-placeholder"></span>
  {/if}
</div>

<style>
  .row { display: flex; align-items: center; gap: 10px; padding: 7px 0; border-bottom: 1px solid var(--line); }
  .row.off .name, .row.off .tokens { color: var(--muted); }
  .text { flex: 1; min-width: 0; display: flex; flex-direction: column; }
  .name { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .note { font-size: 12px; color: var(--muted); }
  .note.warn { color: var(--warn); }
  .tokens { font-variant-numeric: tabular-nums; color: var(--muted); min-width: 44px; text-align: right; }
  .switch, .switch-placeholder { width: 34px; height: 20px; flex: none; }
  .switch { position: relative; }
  .switch input { opacity: 0; width: 0; height: 0; position: absolute; }
  .switch span { position: absolute; inset: 0; border-radius: 10px; background: var(--track); transition: background 0.15s; cursor: pointer; }
  .switch span::after { content: ""; position: absolute; left: 2px; top: 2px; width: 16px; height: 16px; border-radius: 50%; background: white; transition: transform 0.15s; box-shadow: 0 1px 2px rgb(0 0 0 / 0.3); }
  .switch input:checked + span { background: var(--accent); }
  .switch input:checked + span::after { transform: translateX(14px); }
  .switch input:disabled + span { opacity: 0.5; cursor: default; }
  .switch input:focus-visible + span { outline: 2px solid var(--accent); outline-offset: 2px; }
</style>
