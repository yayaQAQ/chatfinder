// Turns a flat message list into what the reader shows: one turn per human
// question, the agent's work in between folded into steps, and the final
// reply. Pure functions only — the reader component owns all UI state.

import type { MessageRow } from "./api";
import { markdownToSearchText } from "./markdown";

/** Structured side data the importer stores on agent messages. */
export interface MessageMeta {
  tool?: string;
  input?: Record<string, unknown>;
  callId?: string;
  isError?: boolean;
  event?: "compact" | "command" | "interrupted";
}

const metaCache = new WeakMap<MessageRow, MessageMeta>();
export function parseMeta(m: MessageRow): MessageMeta {
  let v = metaCache.get(m);
  if (!v) {
    try {
      v = m.meta ? (JSON.parse(m.meta) as MessageMeta) : {};
    } catch {
      v = {};
    }
    metaCache.set(m, v);
  }
  return v;
}

export type Step =
  | { type: "tool"; id: string; call: MessageRow; result?: MessageRow; tool: string; input: Record<string, unknown>; failed: boolean }
  | { type: "orphan"; id: string; msg: MessageRow } // a tool result whose call isn't in the log
  | { type: "thinking"; id: string; msg: MessageRow }
  | { type: "note"; id: string; msg: MessageRow }; // assistant text between tool calls

export type Entry =
  | { kind: "step"; step: Step }
  | { kind: "reply"; msg: MessageRow }
  | { kind: "event"; msg: MessageRow };

export interface TurnStats {
  tools: number;
  commands: number;
  files: string[];
  failures: number;
  durationMs: number | null;
}

export interface Turn {
  index: number;
  /** Undefined for whatever precedes the first human message. */
  question?: MessageRow;
  entries: Entry[];
  stats: TurnStats;
  hasReply: boolean;
  aborted: boolean;
}

export function stepMessages(step: Step): MessageRow[] {
  if (step.type === "tool") return step.result ? [step.call, step.result] : [step.call];
  return [step.msg];
}

export const CHANGE_TOOLS = new Set(["Edit", "MultiEdit", "Write", "Patch", "NotebookEdit"]);
const EXPLORE_TOOLS = new Set(["Read", "Grep", "Glob", "LS", "WebFetch", "WebSearch", "view_image", "search"]);

/** Tool name of a legacy message (imported before `meta` existed): the
 * importer always started tool calls with an inline-code `Name target`. */
function legacyTool(text: string): string {
  const m = /^`([^`\s]+)/.exec(text);
  return m ? m[1] : "tool";
}

function patchFiles(patch: string): string[] {
  const out: string[] = [];
  for (const m of patch.matchAll(/^\*\*\* (?:Update|Add|Delete) File: (.+)$/gm)) out.push(m[1].trim());
  for (const m of patch.matchAll(/^\+\+\+ (?:b\/)?(.+)$/gm)) if (m[1] !== "/dev/null") out.push(m[1].trim());
  return out;
}

export function changedFiles(step: Step): string[] {
  if (step.type !== "tool" || !CHANGE_TOOLS.has(step.tool)) return [];
  if (step.tool === "Patch") return patchFiles(String(step.input.patch ?? step.call.text));
  const p = step.input.file_path ?? step.input.path ?? step.input.notebook_path;
  return typeof p === "string" && p ? [p] : [];
}

function time(m?: MessageRow): number | null {
  if (!m?.created_at) return null;
  const t = Date.parse(m.created_at);
  return Number.isNaN(t) ? null : t;
}

export function buildTurns(messages: MessageRow[]): Turn[] {
  const turns: Turn[] = [];
  let cur: Turn | null = null;
  let open: Extract<Step, { type: "tool" }>[] = [];
  const byCall = new Map<string, Extract<Step, { type: "tool" }>>();
  // Assistant text is a reply until a later step in the same turn shows it
  // was only narration between tool calls.
  let pendingText: MessageRow[] = [];

  const start = (question?: MessageRow) => {
    finish();
    cur = { index: turns.length, question, entries: [], stats: emptyStats(), hasReply: false, aborted: false };
    turns.push(cur);
    open = [];
    byCall.clear();
  };
  const ensure = (): Turn => {
    if (!cur) start();
    return cur!;
  };
  const flushAsNotes = () => {
    const t = ensure();
    for (const msg of pendingText) t.entries.push({ kind: "step", step: { type: "note", id: msg.id, msg } });
    pendingText = [];
  };
  const finish = () => {
    if (!cur) return;
    const t: Turn = cur;
    for (const msg of pendingText) t.entries.push({ kind: "reply", msg });
    t.hasReply = pendingText.length > 0;
    pendingText = [];
  };

  for (const m of messages) {
    const meta = parseMeta(m);
    if (m.sender === "human") {
      start(m);
      continue;
    }
    if (m.sender === "meta") {
      const t = ensure();
      // An event doesn't end narration; keep pending replies before it.
      for (const msg of pendingText) t.entries.push({ kind: "reply", msg });
      if (pendingText.length) t.hasReply = true;
      pendingText = [];
      t.entries.push({ kind: "event", msg: m });
      if (meta.event === "interrupted") t.aborted = true;
      continue;
    }
    const kind = m.kind || "text";
    if (kind === "text") {
      ensure();
      pendingText.push(m);
      continue;
    }
    flushAsNotes();
    const t = ensure();
    // A step after a reply means that reply was narration after all.
    t.hasReply = false;
    if (kind === "thinking") {
      t.entries.push({ kind: "step", step: { type: "thinking", id: m.id, msg: m } });
    } else if (kind === "tool_use") {
      const step: Extract<Step, { type: "tool" }> = {
        type: "tool",
        id: m.id,
        call: m,
        tool: meta.tool ?? legacyTool(m.text),
        input: meta.input ?? {},
        failed: false,
      };
      if (meta.callId) byCall.set(meta.callId, step);
      open.push(step);
      t.entries.push({ kind: "step", step });
    } else if (kind === "tool_result") {
      const step = (meta.callId && byCall.get(meta.callId)) || (!meta.callId ? open.find((s) => !s.result) : undefined);
      if (step && !step.result) {
        step.result = m;
        step.failed = !!meta.isError;
        open = open.filter((s) => s !== step);
      } else {
        t.entries.push({ kind: "step", step: { type: "orphan", id: m.id, msg: m } });
      }
    }
  }
  finish();

  for (const t of turns) {
    const files = new Set<string>();
    let first = time(t.question) ?? null;
    let last: number | null = null;
    for (const e of t.entries) {
      for (const msg of e.kind === "step" ? stepMessages(e.step) : [e.msg]) {
        const tm = time(msg);
        if (tm != null) {
          first ??= tm;
          last = tm;
        }
      }
      if (e.kind !== "step") continue;
      const s = e.step;
      if (s.type === "tool") {
        t.stats.tools++;
        if (s.tool === "Bash" || s.tool === "exec") t.stats.commands++;
        if (s.failed) t.stats.failures++;
        changedFiles(s).forEach((f) => files.add(f));
      }
    }
    t.stats.files = [...files];
    t.stats.durationMs = first != null && last != null && last > first ? last - first : null;
  }
  return turns;
}

function emptyStats(): TurnStats {
  return { tools: 0, commands: 0, files: [], failures: 0, durationMs: null };
}

// ─── Titles ─────────────────────────────────────────────────────────────────

export function shortenPath(path: string, cwd?: string): string {
  if (cwd && path.startsWith(cwd + "/")) return path.slice(cwd.length + 1);
  const home = /^(\/Users\/[^/]+|\/home\/[^/]+|[A-Za-z]:\\Users\\[^\\]+)/.exec(path);
  return home ? "~" + path.slice(home[1].length) : path;
}

function oneLine(s: string, max = 80): string {
  const line = s.split("\n").find((l) => l.trim()) ?? "";
  const t = line.trim();
  return t.length > max ? t.slice(0, max - 1) + "…" : t;
}

const str = (v: unknown) => (typeof v === "string" ? v : "");

/** `Bash(cargo build)`, `Read(src/a.ts:10-40)`, `Update(src/a.rs)` … */
export function stepTitle(step: Extract<Step, { type: "tool" }>, cwd?: string): { name: string; arg: string; path?: string } {
  const i = step.input;
  const p = str(i.file_path) || str(i.path) || str(i.notebook_path);
  switch (step.tool) {
    case "Bash":
      return { name: "Bash", arg: oneLine(str(i.command) || step.call.text.replace(/^`Bash`\s*```bash\n?/, "")) };
    case "exec":
      return { name: "exec", arg: oneLine(str(i.code).replace(/^text\(await tools\.\w+\(\{?cmd:\s*/, "")) };
    case "Read": {
      const off = typeof i.offset === "number" ? i.offset : null;
      const lim = typeof i.limit === "number" ? i.limit : null;
      const range = off != null ? `:${off}${lim != null ? `-${off + lim}` : ""}` : "";
      return { name: "Read", arg: shortenPath(p, cwd) + range, path: p };
    }
    case "Write":
      return { name: "Write", arg: shortenPath(p, cwd), path: p };
    case "Edit":
    case "MultiEdit":
    case "NotebookEdit":
      return { name: "Update", arg: shortenPath(p, cwd), path: p };
    case "Patch": {
      const files = patchFiles(str(i.patch));
      return { name: "Patch", arg: files.map((f) => shortenPath(f, cwd)).join(", ") || "…" };
    }
    case "Grep":
      return { name: "Grep", arg: `"${str(i.pattern)}"${p ? ` in ${shortenPath(p, cwd)}` : ""}` };
    case "Glob":
      return { name: "Glob", arg: str(i.pattern) };
    case "WebSearch":
      return { name: "WebSearch", arg: str(i.query).includes('"') ? str(i.query) : `"${str(i.query)}"` };
    case "WebFetch":
      return { name: "WebFetch", arg: str(i.url) };
    case "Task":
    case "Agent":
      return { name: step.tool, arg: oneLine(str(i.description) || str(i.prompt)) };
    case "TodoWrite":
      return { name: "TodoWrite", arg: Array.isArray(i.todos) ? `${i.todos.length} items` : "" };
  }
  const mcp = /^mcp__(.+?)__(.+)$/.exec(step.tool);
  if (mcp) return { name: `${mcp[1]} · ${mcp[2]}`, arg: oneLine(firstString(i)) };
  if (Object.keys(i).length === 0) {
    // Legacy row: `Name detail` prefix.
    const m = /^`[^`\s]+\s*([^`]*)`/.exec(step.call.text);
    return { name: step.tool, arg: m ? m[1] : "" };
  }
  return { name: step.tool, arg: oneLine(firstString(i)) };
}

function firstString(o: Record<string, unknown>): string {
  for (const v of Object.values(o)) if (typeof v === "string" && v.trim()) return v;
  return "";
}

/** Plain text of a tool result, without the code fence the importer adds. */
export function resultText(m?: MessageRow): string {
  if (!m) return "";
  const fence = /^```[^\n]*\n([\s\S]*?)\n```/.exec(m.text);
  return fence ? fence[1] : m.text;
}

/** Images (markdown) that came back with a tool result. */
export function resultImages(m?: MessageRow): string[] {
  if (!m) return [];
  return [...m.text.matchAll(/!\[[^\]]*\]\(<?data:[^)>]*>?\)/g)].map((x) => x[0]);
}

export function thinkingSummary(text: string): string {
  const bold = /^\s*\*\*(.+?)\*\*/.exec(text);
  return bold ? bold[1] : oneLine(text, 100);
}

// ─── Grouping consecutive exploration ───────────────────────────────────────

export type StepItem = { type: "single"; step: Step } | { type: "group"; id: string; steps: Extract<Step, { type: "tool" }>[] };

/** Runs of 2+ successful read/search calls collapse into one "Explored" row. */
export function groupSteps(steps: Step[]): StepItem[] {
  const out: StepItem[] = [];
  let run: Extract<Step, { type: "tool" }>[] = [];
  const flush = () => {
    if (run.length >= 2) out.push({ type: "group", id: `g:${run[0].id}`, steps: run });
    else run.forEach((s) => out.push({ type: "single", step: s }));
    run = [];
  };
  for (const s of steps) {
    if (s.type === "tool" && !s.failed && EXPLORE_TOOLS.has(s.tool)) {
      run.push(s);
    } else if (s.type === "thinking" && run.length) {
      // Thinking between reads doesn't break an exploration run's grouping
      // visually, but keep it visible: end the run here.
      flush();
      out.push({ type: "single", step: s });
    } else {
      flush();
      out.push({ type: "single", step: s });
    }
  }
  flush();
  return out;
}

// ─── Rows for the virtual list ──────────────────────────────────────────────

export type ViewMode = "all" | "chat" | "changes";

export type Row =
  | { type: "question"; key: string; turn: number; msg: MessageRow }
  | { type: "summary"; key: string; turn: number; expanded: boolean }
  | { type: "step"; key: string; turn: number; step: Step; nested: boolean }
  | { type: "group"; key: string; turn: number; group: Extract<StepItem, { type: "group" }>; expanded: boolean }
  | { type: "reply"; key: string; turn: number; msg: MessageRow; showModel: boolean }
  | { type: "event"; key: string; turn: number; msg: MessageRow };

const MAX_PINNED_FAILURES = 5;

export interface FlattenOptions {
  mode: ViewMode;
  expandAll: boolean;
  /** Turns the user toggled away from the default. */
  toggledTurns: Set<number>;
  toggledGroups: Set<string>;
  /** Turns / groups that must be open (search hits, jump target). */
  forceTurns: Set<number>;
  forceGroups: Set<string>;
}

/** Whether a turn's steps are shown by default: when there's nothing else to
 * read (no final reply) or the turn was cut off. */
export function defaultExpanded(t: Turn, expandAll: boolean): boolean {
  return expandAll || (!t.hasReply && t.stats.tools > 0) || t.aborted;
}

export function flattenRows(turns: Turn[], o: FlattenOptions): Row[] {
  const rows: Row[] = [];
  for (const t of turns) {
    if (t.question) rows.push({ type: "question", key: `q:${t.question.id}`, turn: t.index, msg: t.question });
    const steps = t.entries.flatMap((e) => (e.kind === "step" ? [e.step] : []));
    const expanded =
      o.forceTurns.has(t.index) || defaultExpanded(t, o.expandAll) !== o.toggledTurns.has(t.index);

    let summaryDone = false;
    let lastModel: string | null = null;
    const pushSteps = (list: Step[]) => {
      for (const item of groupSteps(list)) {
        if (item.type === "single") {
          rows.push({ type: "step", key: `s:${item.step.id}`, turn: t.index, step: item.step, nested: false });
        } else {
          const gOpen = o.forceGroups.has(item.id) || o.toggledGroups.has(item.id);
          rows.push({ type: "group", key: item.id, turn: t.index, group: item, expanded: gOpen });
          if (gOpen) item.steps.forEach((s) => rows.push({ type: "step", key: `s:${s.id}`, turn: t.index, step: s, nested: true }));
        }
      }
    };

    // Steps are rendered as one block where the first step appears, so the
    // summary row sits between the question and the work it summarises.
    let pending: Step[] = [];
    const flushSteps = () => {
      if (!pending.length) return;
      if (o.mode === "all") {
        if (!summaryDone && steps.length > 0) {
          rows.push({ type: "summary", key: `sum:${t.index}`, turn: t.index, expanded });
          summaryDone = true;
        }
        if (expanded) pushSteps(pending);
        else {
          const failed = pending.filter((s) => s.type === "tool" && s.failed).slice(0, MAX_PINNED_FAILURES);
          failed.forEach((s) => rows.push({ type: "step", key: `s:${s.id}`, turn: t.index, step: s, nested: false }));
        }
      } else if (o.mode === "changes") {
        pending
          .filter((s) => s.type === "tool" && CHANGE_TOOLS.has(s.tool))
          .forEach((s) => rows.push({ type: "step", key: `s:${s.id}`, turn: t.index, step: s, nested: false }));
      }
      pending = [];
    };

    for (const e of t.entries) {
      if (e.kind === "step") {
        pending.push(e.step);
        continue;
      }
      flushSteps();
      if (e.kind === "event") rows.push({ type: "event", key: `e:${e.msg.id}`, turn: t.index, msg: e.msg });
      else {
        const showModel = !!e.msg.model && e.msg.model !== lastModel;
        lastModel = e.msg.model ?? lastModel;
        rows.push({ type: "reply", key: `r:${e.msg.id}`, turn: t.index, msg: e.msg, showModel });
      }
    }
    flushSteps();
  }
  return rows;
}

/** Messages a row renders — what search and favorites see in it. */
export function rowMessages(r: Row): MessageRow[] {
  switch (r.type) {
    case "question":
    case "reply":
    case "event":
      return [r.msg];
    case "step":
      return stepMessages(r.step);
    default:
      return [];
  }
}

// ─── Search ─────────────────────────────────────────────────────────────────

export interface SearchHit {
  msgId: string;
  /** Occurrence number within that message. */
  occ: number;
}

export function countOccurrences(haystack: string, needle: string): number {
  if (!needle) return 0;
  let n = 0;
  for (let i = haystack.indexOf(needle); i !== -1; i = haystack.indexOf(needle, i + needle.length)) n++;
  return n;
}

const searchTextCache = new WeakMap<MessageRow, string>();
export function searchText(m: MessageRow): string {
  let s = searchTextCache.get(m);
  if (s === undefined) {
    s = markdownToSearchText(m.text).toLowerCase();
    searchTextCache.set(m, s);
  }
  return s;
}

/** Every occurrence across the messages a mode can show, in reading order. */
export function findHits(turns: Turn[], query: string, mode: ViewMode): SearchHit[] {
  const q = query.trim().toLowerCase();
  if (!q) return [];
  const hits: SearchHit[] = [];
  const add = (m: MessageRow) => {
    const n = countOccurrences(searchText(m), q);
    for (let i = 0; i < n; i++) hits.push({ msgId: m.id, occ: i });
  };
  for (const t of turns) {
    if (t.question) add(t.question);
    for (const e of t.entries) {
      if (e.kind !== "step") add(e.msg);
      else if (mode === "all" || (mode === "changes" && e.step.type === "tool" && CHANGE_TOOLS.has(e.step.tool)))
        stepMessages(e.step).forEach(add);
    }
  }
  return hits;
}

/** Where a message lives: its turn, and the exploration group if it's in one. */
export function locate(turns: Turn[]): Map<string, { turn: number; group?: string; step?: string }> {
  const out = new Map<string, { turn: number; group?: string; step?: string }>();
  for (const t of turns) {
    if (t.question) out.set(t.question.id, { turn: t.index });
    const steps: Step[] = [];
    for (const e of t.entries) {
      if (e.kind === "step") steps.push(e.step);
      else out.set(e.msg.id, { turn: t.index });
    }
    for (const item of groupSteps(steps)) {
      const list = item.type === "single" ? [item.step] : item.steps;
      for (const s of list)
        for (const m of stepMessages(s))
          out.set(m.id, { turn: t.index, group: item.type === "group" ? item.id : undefined, step: s.id });
    }
  }
  return out;
}

// ─── Markdown export ────────────────────────────────────────────────────────

function stepLine(s: Step, cwd?: string): string | null {
  if (s.type === "tool") {
    const { name, arg } = stepTitle(s, cwd);
    return `- ⏺ ${name}(${arg})${s.failed ? " — failed" : ""}`;
  }
  if (s.type === "thinking") return `- ✻ Thinking: ${thinkingSummary(s.msg.text)}`;
  if (s.type === "note") return `- ${oneLine(s.msg.text, 160)}`;
  return null;
}

export function turnMarkdown(t: Turn, opts: { cwd?: string; userLabel: string; agentLabel: string }): string {
  const parts: string[] = [];
  if (t.question) parts.push(`### ${opts.userLabel}\n\n${t.question.text}`);
  const lines: string[] = [];
  const flush = () => {
    if (lines.length) parts.push(lines.join("\n"));
    lines.length = 0;
  };
  for (const e of t.entries) {
    if (e.kind === "step") {
      const l = stepLine(e.step, opts.cwd);
      if (l) lines.push(l);
      continue;
    }
    flush();
    if (e.kind === "event") parts.push(`> ${oneLine(e.msg.text, 200)}`);
    else parts.push(`### ${opts.agentLabel}${e.msg.model ? ` (${e.msg.model})` : ""}\n\n${e.msg.text}`);
  }
  flush();
  return parts.join("\n\n");
}

export function sessionMarkdown(
  title: string,
  turns: Turn[],
  opts: { cwd?: string; userLabel: string; agentLabel: string; header?: string[] },
): string {
  const head = [`# ${title}`, ...(opts.header ?? []).map((h) => `- ${h}`)].join("\n");
  return [head, ...turns.map((t) => turnMarkdown(t, opts))].join("\n\n---\n\n") + "\n";
}

export function formatDuration(ms: number): string {
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(m / 60)}h${String(m % 60).padStart(2, "0")}m`;
}

export function formatTokens(n: number): string {
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e3) return `${(n / 1e3).toFixed(1)}k`;
  return String(n);
}
