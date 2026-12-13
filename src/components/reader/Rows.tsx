import { memo, useState, type ReactNode } from "react";
import { writeText as clipboardWrite } from "@tauri-apps/plugin-clipboard-manager";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import {
  Check, ChevronDown, ChevronRight, CircleX, Copy, FolderSearch, History, OctagonX,
  Search as SearchIcon, Sparkles, Terminal, Timer,
} from "lucide-react";
import type { MessageRow } from "../../lib/api";
import {
  formatDuration, parseMeta, resultImages, resultText, shortenPath, stepTitle, thinkingSummary,
  type Step, type StepItem, type Turn,
} from "../../lib/turns";
import { useI18n } from "../../lib/i18n";
import { useToast } from "../../lib/toast";
import { Markdown } from "../MessageBubble";
import { DiffView } from "./DiffView";

const PREVIEW_LINES = 12;

export function PathChip({ path, cwd }: { path: string; cwd?: string }) {
  const { t } = useI18n();
  const { push } = useToast();
  const [copied, setCopied] = useState(false);
  return (
    <span className="group/path inline-flex min-w-0 items-center gap-0.5" title={path}>
      <button
        onClick={(e) => {
          e.stopPropagation();
          clipboardWrite(path).catch(() => navigator.clipboard.writeText(path));
          setCopied(true);
          push(t("reader.pathCopied"), "success");
          setTimeout(() => setCopied(false), 1500);
        }}
        className="truncate rounded px-0.5 font-mono text-stone-600 hover:bg-stone-100 hover:text-orange-700"
      >
        {shortenPath(path, cwd)}
      </button>
      <span className="flex shrink-0 opacity-0 transition-opacity group-hover/path:opacity-100">
        {copied ? <Check size={11} className="text-emerald-500" /> : <Copy size={11} className="text-stone-300" />}
        <button
          title={t("reader.revealPath")}
          onClick={(e) => {
            e.stopPropagation();
            revealItemInDir(path).catch((err) => push(String(err), "error"));
          }}
          className="ml-0.5 text-stone-300 hover:text-orange-600"
        >
          <FolderSearch size={11} />
        </button>
      </span>
    </span>
  );
}

function elapsed(a?: MessageRow, b?: MessageRow): string | null {
  if (!a?.created_at || !b?.created_at) return null;
  const ms = Date.parse(b.created_at) - Date.parse(a.created_at);
  return ms >= 1000 ? formatDuration(ms) : null;
}

function Output({ text, images, failed, highlightQuery }: { text: string; images: string[]; failed: boolean; highlightQuery?: string }) {
  const { t } = useI18n();
  const [full, setFull] = useState(false);
  const lines = text.split("\n");
  const q = highlightQuery?.toLowerCase();
  // A search hit below the preview would be invisible — show it all.
  const hitBelow = !!q && lines.slice(PREVIEW_LINES).join("\n").toLowerCase().includes(q);
  const showAll = full || hitBelow || lines.length <= PREVIEW_LINES;
  const shown = showAll ? text : lines.slice(0, PREVIEW_LINES).join("\n");
  return (
    <div>
      {text.trim() ? (
        <Markdown
          text={"```\n" + shown.replace(/```/g, "ˋˋˋ") + "\n```"}
          highlightQuery={highlightQuery}
          className={`text-sm ${failed ? "[&_pre]:!bg-[#2a1618]" : ""}`}
        />
      ) : (
        !images.length && <p className="text-xs italic text-stone-400">{t("reader.noOutput")}</p>
      )}
      {lines.length > PREVIEW_LINES && !hitBelow && (
        <button onClick={() => setFull((v) => !v)} className="-mt-1 text-[11px] text-orange-600 hover:underline">
          {full ? t("reader.showLess") : t("reader.showAllLines", { n: lines.length })}
        </button>
      )}
      {images.length > 0 && (
        <div className="mt-2 grid grid-cols-2 gap-2 [&_img]:!my-0 [&_img]:max-h-60">
          {images.map((md, i) => (
            <Markdown key={i} text={md} />
          ))}
        </div>
      )}
    </div>
  );
}

function ToolInput({ step, highlightQuery }: { step: Extract<Step, { type: "tool" }>; highlightQuery?: string }) {
  const i = step.input;
  const s = (v: unknown) => (typeof v === "string" ? v : undefined);
  if (step.tool === "Edit" && s(i.old_string) != null) return <DiffView oldText={s(i.old_string)} newText={s(i.new_string) ?? ""} />;
  if (step.tool === "MultiEdit" && Array.isArray(i.edits))
    return (
      <div className="flex flex-col gap-2">
        {(i.edits as Record<string, unknown>[]).map((e, k) => (
          <DiffView key={k} oldText={s(e.old_string) ?? ""} newText={s(e.new_string) ?? ""} />
        ))}
      </div>
    );
  if (step.tool === "Patch" && s(i.patch)) return <DiffView patch={s(i.patch)} />;
  // The stored text already renders Write/Bash/exec/legacy rows as code.
  if (["Write", "Bash", "exec"].includes(step.tool) || Object.keys(i).length === 0)
    return <Markdown text={step.call.text.replace(/^`[^`]*`\s*/, "")} highlightQuery={highlightQuery} className="text-sm" />;
  return (
    <Markdown text={"```json\n" + JSON.stringify(i, null, 2) + "\n```"} highlightQuery={highlightQuery} className="text-sm" />
  );
}

function RowShell({ nested, children }: { nested?: boolean; children: ReactNode }) {
  return <div className={`ml-11 ${nested ? "border-l-2 border-stone-200 pl-3" : ""}`}>{children}</div>;
}

export const StepRow = memo(function StepRow({
  step,
  cwd,
  open,
  onToggle,
  nested,
  highlightQuery,
}: {
  step: Step;
  cwd?: string;
  open: boolean;
  onToggle: () => void;
  nested?: boolean;
  highlightQuery?: string;
}) {
  const { t } = useI18n();

  if (step.type === "note") {
    return (
      <RowShell nested={nested}>
        <div data-message-id={step.msg.id} className="py-0.5 text-[13px] text-stone-500">
          <Markdown text={step.msg.text} highlightQuery={highlightQuery} className="[&_p]:my-0.5" />
        </div>
      </RowShell>
    );
  }

  if (step.type === "thinking") {
    const n = step.msg.text.length;
    return (
      <RowShell nested={nested}>
        <div data-message-id={step.msg.id}>
          <button onClick={onToggle} className="flex w-full min-w-0 items-center gap-1.5 py-1 text-left text-[12px] text-stone-400 hover:text-stone-600">
            {open ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
            <Sparkles size={12} className="shrink-0 text-amber-400" />
            <span className="shrink-0 font-medium">{t("reader.thinking")}</span>
            <span className="truncate italic">{thinkingSummary(step.msg.text)}</span>
            <span className="ml-auto shrink-0 tabular-nums">{t("reader.chars", { n: n >= 1000 ? `${(n / 1000).toFixed(1)}k` : n })}</span>
          </button>
          {open && (
            <div className="mb-2 rounded-lg border border-amber-100 bg-amber-50/40 px-3 py-2 text-[13px] italic text-stone-600">
              <Markdown text={step.msg.text} highlightQuery={highlightQuery} />
            </div>
          )}
        </div>
      </RowShell>
    );
  }

  if (step.type === "orphan") {
    const failed = !!parseMeta(step.msg).isError;
    return (
      <RowShell nested={nested}>
        <div data-message-id={step.msg.id} className="py-1">
          <Output text={resultText(step.msg)} images={resultImages(step.msg)} failed={failed} highlightQuery={highlightQuery} />
        </div>
      </RowShell>
    );
  }

  const { name, arg, path } = stepTitle(step, cwd);
  const pending = !step.result;
  const dur = elapsed(step.call, step.result);
  return (
    <RowShell nested={nested}>
      <div data-message-id={step.call.id}>
        <div
          role="button"
          tabIndex={0}
          onClick={onToggle}
          onKeyDown={(e) => (e.key === "Enter" || e.key === " ") && (e.preventDefault(), onToggle())}
          className={`flex w-full min-w-0 cursor-pointer items-center gap-1.5 rounded-md px-1 py-1 text-left text-[13px] hover:bg-stone-100/70 ${
            step.failed ? "text-rose-700" : "text-stone-700"
          }`}
        >
          {open ? <ChevronDown size={12} className="shrink-0 text-stone-400" /> : <ChevronRight size={12} className="shrink-0 text-stone-400" />}
          {step.failed ? (
            <CircleX size={12} className="shrink-0 text-rose-500" />
          ) : pending ? (
            // No output recorded (web searches, or a call cut off mid-run).
            <span className="mx-[3px] h-1.5 w-1.5 shrink-0 rounded-full bg-stone-300" />
          ) : (
            <span className="mx-[3px] h-1.5 w-1.5 shrink-0 rounded-full bg-emerald-500" />
          )}
          <span className="shrink-0 font-semibold">{name}</span>
          <span className="flex min-w-0 items-center text-stone-500">
            (
            {path ? <PathChip path={path} cwd={cwd} /> : <span className="truncate font-mono text-[12px]">{arg}</span>}
            {path && arg !== shortenPath(path, cwd) && <span className="shrink-0 font-mono text-[12px]">{arg.slice(shortenPath(path, cwd).length)}</span>}
            )
          </span>
          <span className="ml-auto flex shrink-0 items-center gap-2 pl-2 text-[11px] text-stone-400">
            {step.failed && <span className="rounded bg-rose-100 px-1.5 py-px font-medium text-rose-600">{t("reader.failed")}</span>}
            {dur && (
              <span className="flex items-center gap-0.5 tabular-nums">
                <Timer size={10} />
                {dur}
              </span>
            )}
          </span>
        </div>
        {open && (
          <div className="mb-2 ml-5 mt-1 flex flex-col gap-2">
            <ToolInput step={step} highlightQuery={highlightQuery} />
            {step.result && (
              <div data-message-id={step.result.id}>
                <Output
                  text={resultText(step.result)}
                  images={resultImages(step.result)}
                  failed={step.failed}
                  highlightQuery={highlightQuery}
                />
              </div>
            )}
          </div>
        )}
      </div>
    </RowShell>
  );
});

export function SummaryRow({ turn, expanded, onToggle }: { turn: Turn; expanded: boolean; onToggle: () => void }) {
  const { t } = useI18n();
  const s = turn.stats;
  const steps = turn.entries.filter((e) => e.kind === "step").length;
  const parts: ReactNode[] = [t("reader.steps", { n: steps })];
  if (s.commands) parts.push(t("reader.commands", { n: s.commands }));
  if (s.files.length) parts.push(t("reader.files", { n: s.files.length }));
  if (s.failures) parts.push(<span className="text-rose-600">{t("reader.failures", { n: s.failures })}</span>);
  if (turn.aborted) parts.push(<span className="text-amber-600">{t("reader.aborted")}</span>);
  return (
    <div className="ml-11">
      <button
        onClick={onToggle}
        className="flex items-center gap-1.5 rounded-full border border-stone-200 bg-white px-2.5 py-1 text-[12px] text-stone-500 shadow-sm transition-colors hover:border-orange-200 hover:text-stone-700"
      >
        {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
        {parts.map((p, i) => (
          <span key={i} className="flex items-center gap-1.5">
            {i > 0 && <span className="text-stone-300">·</span>}
            {p}
          </span>
        ))}
        {s.durationMs != null && s.durationMs >= 1000 && (
          <span className="flex items-center gap-1 text-stone-400">
            <span className="text-stone-300">·</span>
            <Timer size={11} />
            {formatDuration(s.durationMs)}
          </span>
        )}
      </button>
    </div>
  );
}

export function GroupRow({
  group,
  expanded,
  onToggle,
}: {
  group: Extract<StepItem, { type: "group" }>;
  expanded: boolean;
  onToggle: () => void;
}) {
  const { t } = useI18n();
  const reads = group.steps.filter((s) => s.tool === "Read" || s.tool === "WebFetch" || s.tool === "view_image").length;
  const searches = group.steps.length - reads;
  return (
    <RowShell>
      <button onClick={onToggle} className="flex items-center gap-1.5 rounded-md px-1 py-1 text-[13px] text-stone-600 hover:bg-stone-100/70">
        {expanded ? <ChevronDown size={12} className="text-stone-400" /> : <ChevronRight size={12} className="text-stone-400" />}
        <SearchIcon size={12} className="text-sky-500" />
        <span className="font-semibold">{t("reader.explored", { n: group.steps.length })}</span>
        <span className="text-[12px] text-stone-400">
          {[reads ? t("reader.reads", { n: reads }) : "", searches ? t("reader.searches", { n: searches }) : ""].filter(Boolean).join(", ")}
        </span>
      </button>
    </RowShell>
  );
}

export function EventRow({ msg, open, onToggle, highlightQuery }: { msg: MessageRow; open: boolean; onToggle: () => void; highlightQuery?: string }) {
  const { t } = useI18n();
  const event = parseMeta(msg).event;
  if (event === "command") {
    return (
      <div data-message-id={msg.id} className="flex justify-center">
        <span className="flex items-center gap-1.5 rounded-full bg-stone-100 px-3 py-1 font-mono text-[12px] text-stone-600 ring-1 ring-stone-200">
          <Terminal size={11} className="text-stone-400" />
          {msg.text}
        </span>
      </div>
    );
  }
  if (event === "interrupted") {
    return (
      <div data-message-id={msg.id} className="flex justify-center">
        <span className="flex items-center gap-1.5 rounded-full bg-amber-50 px-3 py-1 text-[12px] text-amber-700 ring-1 ring-amber-200">
          <OctagonX size={12} />
          {t("reader.interrupted")}
        </span>
      </div>
    );
  }
  const compact = event === "compact";
  const long = msg.text.length > 240 || msg.text.split("\n").length > 4;
  return (
    <div data-message-id={msg.id} className="flex flex-col items-center gap-1">
      <button
        onClick={onToggle}
        disabled={!compact && !long}
        className="flex max-w-[85%] items-start gap-2 rounded-xl bg-stone-100/80 px-3 py-2 text-left text-xs text-stone-500 ring-1 ring-stone-200 enabled:hover:bg-stone-100"
      >
        {compact ? <History size={12} className="mt-0.5 shrink-0 text-sky-500" /> : <Terminal size={12} className="mt-0.5 shrink-0 text-stone-400" />}
        {compact ? (
          <span className="font-medium text-stone-600">{t("reader.compacted")}</span>
        ) : (
          <span className={`whitespace-pre-wrap break-words font-mono ${open ? "" : "line-clamp-3"}`}>{msg.text}</span>
        )}
        {(compact || long) && (open ? <ChevronDown size={12} className="mt-0.5 shrink-0" /> : <ChevronRight size={12} className="mt-0.5 shrink-0" />)}
      </button>
      {compact && open && (
        <div className="max-w-[85%] rounded-xl border border-sky-100 bg-sky-50/40 px-4 py-2 text-[13px] text-stone-600">
          <Markdown text={msg.text} highlightQuery={highlightQuery} />
        </div>
      )}
    </div>
  );
}
