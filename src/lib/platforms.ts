// Canonical platform display names. `platformLabel` is the single place that
// decides how a platform renders.
import { APP_STORE_BUILD } from "./brand";
import type { Lang } from "./i18n";

const LABELS: Record<string, string> = {
  claude: "Claude",
  deepseek: "DeepSeek",
  "claude-code": "Claude Code",
  codex: "Codex",
  pi: "Pi Desktop",
  "deepseek-harness": "DeepSeek Harness",
  opencode: "OpenCode",
  gemini: "Gemini CLI",
  copilot: "Copilot CLI",
  qoder: "Qoder",
  antigravity: "Antigravity",
  agent: "Local agents",
};

/** Local coding-agent platforms, in the order filters and pickers list them. */
export const AGENT_PLATFORMS = [
  "claude-code", "codex", "pi", "deepseek-harness",
  "opencode", "gemini", "copilot", "qoder", "antigravity",
] as const;

/** Badge colours (Tailwind classes) per platform: background + text + border. */
export const PLATFORM_BADGE: Record<string, string> = {
  claude: "bg-orange-100 text-orange-700 border-orange-200",
  chatgpt: "bg-emerald-100 text-emerald-700 border-emerald-200",
  deepseek: "bg-blue-100 text-blue-700 border-blue-200",
  "claude-code": "bg-amber-100 text-amber-700 border-amber-200",
  codex: "bg-sky-100 text-sky-700 border-sky-200",
  pi: "bg-violet-100 text-violet-700 border-violet-200",
  "deepseek-harness": "bg-indigo-100 text-indigo-700 border-indigo-200",
  opencode: "bg-zinc-200 text-zinc-800 border-zinc-300",
  gemini: "bg-cyan-100 text-cyan-700 border-cyan-200",
  copilot: "bg-slate-200 text-slate-700 border-slate-300",
  qoder: "bg-lime-100 text-lime-700 border-lime-200",
  antigravity: "bg-teal-100 text-teal-700 border-teal-200",
};

/** Avatar gradients per agent platform. */
export const PLATFORM_GRADIENT: Record<string, string> = {
  "claude-code": "from-amber-400 to-orange-600",
  codex: "from-sky-400 to-indigo-500",
  pi: "from-violet-400 to-purple-600",
  "deepseek-harness": "from-blue-500 to-indigo-600",
  opencode: "from-zinc-500 to-zinc-800",
  gemini: "from-cyan-400 to-blue-600",
  copilot: "from-slate-500 to-slate-800",
  qoder: "from-lime-400 to-green-600",
  antigravity: "from-teal-400 to-emerald-600",
};

// Kept out of LABELS and behind the build flag so the App Store bundle doesn't
// carry the brand name at all — the unused branch is folded away at build time
// (see brand.ts).
const CHATGPT_LABEL: Record<Lang, string> = APP_STORE_BUILD
  ? { zh: "AI 对话", en: "AI chat" }
  : { zh: "ChatGPT", en: "ChatGPT" };

export function platformLabel(platform: string, lang: Lang = "zh"): string {
  if (platform === "chatgpt") return CHATGPT_LABEL[lang] ?? CHATGPT_LABEL.zh;
  return LABELS[platform] ?? platform;
}
