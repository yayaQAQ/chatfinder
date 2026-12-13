import { memo, useMemo } from "react";

type Line = { t: "add" | "del" | "ctx" | "hunk" | "file"; text: string; a?: number; b?: number };

/** Line diff of two strings (LCS), for Edit's old_string/new_string. Falls
 * back to all-removed-then-all-added when the inputs are too large for the
 * quadratic table. */
export function diffStrings(oldStr: string, newStr: string): Line[] {
  const a = oldStr.split("\n");
  const b = newStr.split("\n");
  if (a.length * b.length > 250_000) {
    return [...a.map((text) => ({ t: "del" as const, text })), ...b.map((text) => ({ t: "add" as const, text }))];
  }
  const n = a.length;
  const m = b.length;
  const dp = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
  for (let i = n - 1; i >= 0; i--)
    for (let j = m - 1; j >= 0; j--) dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
  const out: Line[] = [];
  let i = 0;
  let j = 0;
  while (i < n || j < m) {
    if (i < n && j < m && a[i] === b[j]) {
      out.push({ t: "ctx", text: a[i], a: i + 1, b: j + 1 });
      i++;
      j++;
    } else if (j < m && (i >= n || dp[i][j + 1] >= dp[i + 1][j])) {
      out.push({ t: "add", text: b[j], b: j + 1 });
      j++;
    } else {
      out.push({ t: "del", text: a[i], a: i + 1 });
      i++;
    }
  }
  return out;
}

/** Unified diff or Codex `*** Begin Patch` text → lines, with line numbers
 * taken from `@@ -a,b +c,d @@` headers where present. */
export function parsePatch(patch: string): Line[] {
  const out: Line[] = [];
  let a = 0;
  let b = 0;
  for (const raw of patch.split("\n")) {
    if (raw === "*** Begin Patch" || raw === "*** End Patch" || raw === "*** End of File") continue;
    const file = /^\*\*\* (Update|Add|Delete) File: (.+)$/.exec(raw) ?? /^\+\+\+ (?:b\/)?(.+)$/.exec(raw);
    if (file) {
      out.push({ t: "file", text: file.length === 3 ? `${file[1]} ${file[2]}` : file[1] });
      a = b = 0;
      continue;
    }
    if (/^--- /.test(raw) || /^diff --git /.test(raw) || /^index [0-9a-f]/.test(raw)) continue;
    const hunk = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(raw);
    if (hunk) {
      a = +hunk[1];
      b = +hunk[2];
      out.push({ t: "hunk", text: raw });
      continue;
    }
    if (raw.startsWith("@@")) {
      out.push({ t: "hunk", text: raw });
      continue;
    }
    if (raw.startsWith("+")) out.push({ t: "add", text: raw.slice(1), b: b ? b++ : undefined });
    else if (raw.startsWith("-")) out.push({ t: "del", text: raw.slice(1), a: a ? a++ : undefined });
    else out.push({ t: "ctx", text: raw.startsWith(" ") ? raw.slice(1) : raw, a: a ? a++ : undefined, b: b ? b++ : undefined });
  }
  return out;
}

const ROW: Record<Line["t"], string> = {
  add: "bg-emerald-50 text-emerald-900",
  del: "bg-rose-50 text-rose-900",
  ctx: "text-stone-600",
  hunk: "bg-sky-50 text-sky-700",
  file: "bg-stone-100 font-semibold text-stone-700",
};
const SIGN: Record<Line["t"], string> = { add: "+", del: "-", ctx: " ", hunk: "", file: "" };

/** Show at most `maxLines`, keeping changed lines and a little context. */
function trimContext(lines: Line[], context = 3): (Line | null)[] {
  if (lines.length <= 60) return lines;
  const keep = new Array(lines.length).fill(false);
  lines.forEach((l, i) => {
    if (l.t !== "ctx") for (let k = Math.max(0, i - context); k <= Math.min(lines.length - 1, i + context); k++) keep[k] = true;
  });
  const out: (Line | null)[] = [];
  lines.forEach((l, i) => {
    if (keep[i]) out.push(l);
    else if (out[out.length - 1] !== null) out.push(null);
  });
  return out;
}

export const DiffView = memo(function DiffView({
  oldText,
  newText,
  patch,
}: {
  oldText?: string;
  newText?: string;
  patch?: string;
}) {
  const lines = useMemo(
    () => trimContext(patch != null ? parsePatch(patch) : diffStrings(oldText ?? "", newText ?? "")),
    [oldText, newText, patch],
  );
  const added = lines.filter((l) => l?.t === "add").length;
  const removed = lines.filter((l) => l?.t === "del").length;
  return (
    <div className="overflow-hidden rounded-lg border border-stone-200 bg-white">
      <div className="flex gap-2 border-b border-stone-100 bg-stone-50 px-3 py-1 font-mono text-[11px]">
        <span className="text-emerald-600">+{added}</span>
        <span className="text-rose-600">-{removed}</span>
      </div>
      <div className="max-h-[28rem] overflow-auto">
        <table className="w-full border-collapse font-mono text-[12px] leading-[1.45]">
          <tbody>
            {lines.map((l, i) =>
              l === null ? (
                <tr key={i} className="bg-stone-50 text-stone-400">
                  <td colSpan={4} className="px-3 text-center">⋯</td>
                </tr>
              ) : (
                <tr key={i} className={ROW[l.t]}>
                  {l.t === "file" || l.t === "hunk" ? (
                    <td colSpan={4} className="px-3 py-0.5">{l.text}</td>
                  ) : (
                    <>
                      <td className="w-10 select-none border-r border-stone-100 px-1.5 text-right text-stone-300">{l.a ?? ""}</td>
                      <td className="w-10 select-none border-r border-stone-100 px-1.5 text-right text-stone-300">{l.b ?? ""}</td>
                      <td className="w-4 select-none pl-1.5 text-stone-400">{SIGN[l.t]}</td>
                      <td className="whitespace-pre-wrap break-all pr-3">{l.text}</td>
                    </>
                  )}
                </tr>
              ),
            )}
          </tbody>
        </table>
      </div>
    </div>
  );
});
