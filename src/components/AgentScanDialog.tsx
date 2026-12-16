import { useEffect, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { X, FolderSearch, FolderOpen, CheckCircle2, Bot, Loader2, RefreshCw, Clock, ChevronDown, ChevronRight } from "lucide-react";
import { api, type AutoSyncStatus, type AgentSource, type AgentDirOverrides, type ImportSummary, type ImportProgress as Progress } from "../lib/api";
import { useToast } from "../lib/toast";
import { useI18n, type TranslationKey } from "../lib/i18n";
import { useDismiss } from "../lib/useDismiss";
import { hostOs, type HostOs } from "../lib/platform";
import { AGENT_PLATFORMS } from "../lib/platforms";

// Every file picker hides dotfiles by default and each one reveals them
// differently, so the hint has to match the dialog the user is looking at.
const HIDDEN_FOLDER_HINT: Record<HostOs, TranslationKey> = {
  macos: "agentScanDialog.hiddenFolderHintMac",
  linux: "agentScanDialog.hiddenFolderHintLinux",
  windows: "agentScanDialog.hiddenFolderHintWindows",
};

interface Props {
  onClose: () => void;
  onImported: () => void;
}

const toolIconColor: Record<string, string> = {
  "claude-code": "bg-orange-100 text-orange-600",
  codex: "bg-sky-100 text-sky-600",
  pi: "bg-violet-100 text-violet-600",
  "deepseek-harness": "bg-blue-100 text-blue-600",
  opencode: "bg-zinc-200 text-zinc-700",
  gemini: "bg-cyan-100 text-cyan-600",
  copilot: "bg-slate-200 text-slate-700",
  qoder: "bg-lime-100 text-lime-700",
  antigravity: "bg-teal-100 text-teal-600",
};

const TOOL_IDS: readonly string[] = AGENT_PLATFORMS;
const settingKey = (tool: string) => `agent_dir:${tool}`;

const TOOL_DEFAULT_DIRS: Record<string, string> = {
  "claude-code": "~/.claude/projects",
  "codex": "~/.codex/sessions",
  "pi": "~/.pi-desktop/sessions",
  "deepseek-harness": "~/.dsh/sessions",
  "opencode": "~/.local/share/opencode",
  "gemini": "~/.gemini/tmp",
  "copilot": "~/.copilot/session-state",
  "qoder": "~/.qoder/projects",
  "antigravity": "~/.gemini/antigravity-cli/brain",
};

export function AgentScanDialog({ onClose, onImported }: Props) {
  const [scanning, setScanning] = useState(true);
  // Agents with nothing on disk are folded away — with nine supported tools
  // most users have only a few, and listing every empty one at full size
  // pushed the dialog past the window.
  const [missingOpen, setMissingOpen] = useState(false);
  const [sources, setSources] = useState<AgentSource[]>([]);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<Progress | null>(null);
  const [summary, setSummary] = useState<ImportSummary | null>(null);
  const [overrides, setOverrides] = useState<AgentDirOverrides>({});
  const [autoSync, setAutoSync] = useState<AutoSyncStatus | null>(null);
  const [syncing, setSyncing] = useState(false);
  const [pickingTool, setPickingTool] = useState<string | null>(null);
  // Closable from the backdrop or Escape, except mid-import (the close button
  // is hidden then too) or while the folder picker is up.
  const dismiss = useDismiss(onClose, !busy && !pickingTool);
  const { push } = useToast();
  const { t } = useI18n();

  const scan = async (withOverrides: AgentDirOverrides = overrides) => {
    setScanning(true);
    setSummary(null);
    try {
      const found = await api.scanAgentSources(withOverrides);
      setSources(found);
      setSelected(new Set(found.filter((s) => s.session_count > 0).map((s) => s.tool)));
    } catch (e) {
      push(t("agentScanDialog.scanFailedToast", { error: String(e) }), "error");
    } finally {
      setScanning(false);
    }
  };

  // Load persisted directory overrides first, then scan with them.
  useEffect(() => {
    const init = async () => {
      const saved: AgentDirOverrides = {};
      for (const tool of TOOL_IDS) {
        const val = await api.getSetting(settingKey(tool));
        if (val) saved[tool] = val;
      }
      setOverrides(saved);
      await scan(saved);
    };
    init();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const toggle = (tool: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(tool)) next.delete(tool);
      else next.add(tool);
      return next;
    });
  };

  const pickFolder = async (source: AgentSource) => {
    setPickingTool(source.tool);
    try {
      const dir = await open({ directory: true, multiple: false, title: t("agentScanDialog.chooseFolderTitle", { label: source.label }), defaultPath: source.dir ?? undefined });
      if (!dir || typeof dir !== "string") return;
      await api.setSetting(settingKey(source.tool), dir);
      const nextOverrides = { ...overrides, [source.tool]: dir };
      setOverrides(nextOverrides);
      await scan(nextOverrides);
    } finally {
      setPickingTool(null);
    }
  };

  const clearOverride = async (tool: string) => {
    await api.setSetting(settingKey(tool), "");
    const nextOverrides = { ...overrides };
    delete nextOverrides[tool];
    setOverrides(nextOverrides);
    await scan(nextOverrides);
  };

  useEffect(() => {
    api.autoSyncStatus().then(setAutoSync).catch(() => {});
  }, []);

  const runAutoSyncAction = async (fn: () => Promise<AutoSyncStatus>) => {
    setSyncing(true);
    try {
      setAutoSync(await fn());
    } catch (e) {
      push(t("agentScanDialog.autoSyncFailed", { error: String(e) }), "error");
    } finally {
      setSyncing(false);
    }
  };

  const intervalLabel = (m: number) =>
    m >= 1440 ? t("agentScanDialog.autoSyncDaily")
      : m >= 60 ? t("agentScanDialog.autoSyncHours", { n: m / 60 })
      : t("agentScanDialog.autoSyncMinutes", { n: m });

  const totalSessions = sources
    .filter((s) => selected.has(s.tool))
    .reduce((n, s) => n + s.session_count, 0);

  const runImport = async () => {
    if (selected.size === 0) return;
    setBusy(true);
    setProgress(null);
    try {
      const result = await api.importAgentSessions(
        [...selected],
        (p) => setProgress(p),
        overrides,
      );
      setSummary(result);
      onImported();
    } catch (e) {
      push(t("agentScanDialog.indexFailedToast", { error: String(e) }), "error");
    } finally {
      setBusy(false);
    }
  };

  const isDbPhase = progress?.phase === "db";
  const pct =
    isDbPhase && progress!.total > 0
      ? Math.round((progress!.current / progress!.total) * 100)
      : null;

  const missingCount = sources.filter((s) => s.session_count === 0).length;

  const MissingToggle = () => (
    <button
      onClick={() => setMissingOpen((v) => !v)}
      className="mb-1.5 mt-1 flex w-full items-center gap-1 text-[11px] font-medium text-stone-400 hover:text-stone-600"
    >
      {missingOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
      {t("agentScanDialog.notDetected", { n: missingCount })}
    </button>
  );
  const showFooter = !scanning && !summary && !busy;

  return (
    <div
      className="fixed inset-0 z-40 flex items-center justify-center bg-black/30 backdrop-blur-sm"
      {...dismiss}
    >
      <div className="flex max-h-[88vh] w-[480px] flex-col overflow-hidden rounded-2xl bg-white shadow-2xl ring-1 ring-stone-200">
        {/* Header */}
        <div className="flex shrink-0 items-center justify-between border-b border-stone-100 px-6 py-4">
          <div className="flex items-center gap-2.5">
            <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-violet-100 text-violet-600">
              <FolderSearch size={17} />
            </div>
            <div>
              <h2 className="font-semibold text-stone-800">{t("agentScanDialog.title")}</h2>
              <p className="text-xs text-stone-400">Claude Code · Codex · Gemini CLI · OpenCode · …</p>
            </div>
          </div>
          {!busy && (
            <button
              onClick={onClose}
              className="rounded-full p-1.5 text-stone-400 hover:bg-stone-100 hover:text-stone-600"
            >
              <X size={17} />
            </button>
          )}
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto px-6 py-5">
          {/* ── Scanning ── */}
          {scanning && (
            <div className="flex flex-col items-center gap-3 py-10 text-stone-500">
              <Loader2 size={26} className="animate-spin text-violet-500" />
              <p className="text-sm">{t("agentScanDialog.scanning")}</p>
            </div>
          )}

          {/* ── Found: prompt to index ── */}
          {!scanning && !summary && !busy && (
            <>
              <div className="mb-3 flex items-center justify-between">
                <p className="text-sm text-stone-600">
                  {t("agentScanDialog.foundPrompt")}
                </p>
                <button
                  onClick={() => scan()}
                  title={t("agentScanDialog.rescanAll")}
                  className="shrink-0 rounded-lg p-1.5 text-stone-400 hover:bg-stone-100 hover:text-stone-600"
                >
                  <RefreshCw size={13} />
                </button>
              </div>
              <div className="space-y-2">
                {[...sources.filter((s) => s.session_count > 0), ...(missingOpen ? sources.filter((s) => s.session_count === 0) : [])].map((s, idx, list) => {
                  const on = selected.has(s.tool);
                  const hasSessions = s.session_count > 0;
                  const hasOverride = Boolean(overrides[s.tool]);
                  const firstMissing = !hasSessions && (idx === 0 || list[idx - 1].session_count > 0);

                  if (!hasSessions) {
                    return (
                      <div key={s.tool}>
                        {firstMissing && <MissingToggle />}
                      <div
                        className="flex w-full items-center gap-2.5 rounded-lg border border-dashed border-stone-200 bg-stone-50 px-2.5 py-1.5"
                      >
                        <div
                          className={`flex h-6 w-6 shrink-0 items-center justify-center rounded-md ${
                            toolIconColor[s.tool] ?? "bg-stone-100 text-stone-500"
                          }`}
                        >
                          <Bot size={13} />
                        </div>
                        <div className="min-w-0 flex-1">
                          <p className="truncate text-[13px] font-medium text-stone-700">
                            {s.label}
                            <span className="ml-1.5 text-[11px] font-normal text-stone-400">
                              {s.accessible ? t("agentScanDialog.dirEmpty") : t("agentScanDialog.dirNotAccessible")}
                            </span>
                          </p>
                          <p className="truncate font-mono text-[10px] text-stone-300" title={hasOverride ? undefined : t(HIDDEN_FOLDER_HINT[hostOs])}>
                            {TOOL_DEFAULT_DIRS[s.tool] ?? s.dir}
                          </p>
                        </div>
                        <div className="flex shrink-0 flex-col items-end gap-1">
                          <div className="flex items-center gap-1">
                            {hasOverride && (
                              <button
                                onClick={() => clearOverride(s.tool)}
                                title={t("agentScanDialog.clearFolder")}
                                className="flex items-center justify-center rounded-lg p-1.5 text-stone-400 hover:bg-stone-200 hover:text-stone-600"
                              >
                                <X size={12} />
                              </button>
                            )}
                            <button
                              onClick={() => pickFolder(s)}
                              disabled={pickingTool === s.tool}
                              className="flex shrink-0 items-center gap-1 rounded-md border border-stone-200 bg-white px-2 py-1 text-[11px] font-medium text-stone-600 hover:bg-stone-100 disabled:opacity-50"
                            >
                              {pickingTool === s.tool ? (
                                <Loader2 size={12} className="animate-spin" />
                              ) : (
                                <FolderOpen size={12} />
                              )}
                              {t("agentScanDialog.chooseFolder")}
                            </button>
                          </div>
                        </div>
                      </div>
                      </div>
                    );
                  }

                  return (
                    <button
                      key={s.tool}
                      onClick={() => toggle(s.tool)}
                      className={`flex w-full items-center gap-3 rounded-xl border px-3 py-2.5 text-left transition-colors ${
                        on
                          ? "border-violet-300 bg-violet-50"
                          : "border-stone-200 bg-white hover:bg-stone-50"
                      }`}
                    >
                      <div
                        className={`flex h-9 w-9 shrink-0 items-center justify-center rounded-lg ${
                          toolIconColor[s.tool] ?? "bg-stone-100 text-stone-500"
                        }`}
                      >
                        <Bot size={18} />
                      </div>
                      <div className="min-w-0 flex-1">
                        <p className="font-medium text-stone-800">{s.label}</p>
                        <p className="truncate font-mono text-[11px] text-stone-400">{s.dir}</p>
                      </div>
                      <div className="shrink-0 text-right">
                        <p className="text-sm font-semibold tabular-nums text-stone-700">
                          {t("agentScanDialog.sessionsCount", { n: s.session_count.toLocaleString() })}
                        </p>
                        <p className="text-[11px] text-stone-400">
                          {t("agentScanDialog.messagesCount", { n: s.message_count.toLocaleString() })}
                        </p>
                      </div>
                      {/* Change-folder controls — stopPropagation so toggle doesn't fire */}
                      <div
                        className="flex shrink-0 items-center gap-0.5"
                        onClick={(e) => e.stopPropagation()}
                      >
                        {hasOverride && (
                          <button
                            onClick={() => clearOverride(s.tool)}
                            title={t("agentScanDialog.clearFolder")}
                            className="flex items-center justify-center rounded-lg p-1.5 text-stone-400 hover:bg-stone-200 hover:text-stone-600"
                          >
                            <X size={11} />
                          </button>
                        )}
                        <button
                          onClick={() => pickFolder(s)}
                          disabled={pickingTool === s.tool}
                          title={t("agentScanDialog.changeFolder")}
                          className="flex items-center justify-center rounded-lg p-1.5 text-stone-400 hover:bg-stone-200 hover:text-stone-600 disabled:opacity-50"
                        >
                          {pickingTool === s.tool ? (
                            <Loader2 size={13} className="animate-spin" />
                          ) : (
                            <FolderOpen size={13} />
                          )}
                        </button>
                      </div>
                      <div
                        className={`flex h-5 w-5 shrink-0 items-center justify-center rounded-md border ${
                          on ? "border-violet-500 bg-violet-500 text-white" : "border-stone-300"
                        }`}
                      >
                        {on && <CheckCircle2 size={14} />}
                      </div>
                    </button>
                  );
                })}
                {!missingOpen && sources.some((s) => s.session_count === 0) && <MissingToggle />}
              </div>

            </>
          )}

          {/* ── Importing ── */}
          {busy && (
            <div className="flex flex-col gap-5 py-2">
              <div className="flex items-center justify-between">
                <div className="flex items-center gap-2">
                  <div className="h-2 w-2 animate-pulse rounded-full bg-violet-400" />
                  <span className="text-sm font-medium text-stone-700">
                    {!progress
                      ? t("agentScanDialog.preparing")
                      : progress.phase === "parse"
                      ? t("agentScanDialog.parsingSessions")
                      : t("agentScanDialog.writingDb")}
                  </span>
                </div>
                {isDbPhase && progress!.total > 0 && (
                  <span className="tabular-nums text-sm text-stone-500">
                    {t("agentScanDialog.dbCount", { current: progress!.current.toLocaleString(), total: progress!.total.toLocaleString() })}
                  </span>
                )}
              </div>
              <div className="space-y-1.5">
                <div className="h-3 w-full overflow-hidden rounded-full bg-stone-100">
                  {pct !== null ? (
                    <div
                      className="h-full rounded-full bg-gradient-to-r from-violet-400 to-fuchsia-500 transition-all duration-200"
                      style={{ width: `${pct}%` }}
                    />
                  ) : (
                    <div className="relative h-full w-full overflow-hidden rounded-full">
                      <div className="absolute inset-y-0 w-1/2 animate-[shimmer_1.4s_ease-in-out_infinite] rounded-full bg-gradient-to-r from-transparent via-violet-300 to-transparent" />
                    </div>
                  )}
                </div>
                <div className="text-xs text-stone-400">
                  {pct !== null ? `${pct}%` : t("agentScanDialog.pleaseWaitSessions")}
                </div>
              </div>
            </div>
          )}

          {/* ── Success ── */}
          {summary && (
            <div className="flex flex-col gap-4">
              <div className="flex flex-col items-center gap-2 py-2">
                <CheckCircle2 size={36} className="text-emerald-500" />
                <p className="font-semibold text-stone-800">{t("agentScanDialog.indexComplete")}</p>
              </div>
              <div className="rounded-2xl bg-stone-50 p-4">
                <p className="mb-3 text-sm text-stone-500">
                  {t("agentScanDialog.totalScanned", { n: summary.total_in_file.toLocaleString() })}
                </p>
                <div className="grid grid-cols-3 gap-3 text-center">
                  <div className="rounded-xl bg-white p-3 ring-1 ring-stone-200">
                    <p className="text-xl font-bold text-emerald-600">{summary.added.toLocaleString()}</p>
                    <p className="mt-0.5 text-xs text-stone-400">{t("agentScanDialog.added")}</p>
                  </div>
                  <div className="rounded-xl bg-white p-3 ring-1 ring-stone-200">
                    <p className="text-xl font-bold text-amber-500">{summary.updated.toLocaleString()}</p>
                    <p className="mt-0.5 text-xs text-stone-400">{t("agentScanDialog.updated")}</p>
                  </div>
                  <div className="rounded-xl bg-white p-3 ring-1 ring-stone-200">
                    <p className="text-xl font-bold text-stone-400">{summary.skipped.toLocaleString()}</p>
                    <p className="mt-0.5 text-xs text-stone-400">{t("agentScanDialog.skipped")}</p>
                  </div>
                </div>
              </div>
              <button
                onClick={onClose}
                className="w-full rounded-xl bg-stone-900 py-2.5 text-sm font-medium text-white transition-colors hover:bg-stone-800"
              >
                {t("agentScanDialog.done")}
              </button>
            </div>
          )}

          {/* Automatic resync — what keeps the archive, and everything MCP
              serves from it, from going stale between manual scans. */}
          {autoSync && !busy && (
            <div className="mt-4 rounded-xl border border-stone-200 px-4 py-3">
              <div className="flex items-start justify-between gap-3">
                <div className="min-w-0">
                  <div className="flex items-center gap-1.5 text-sm font-medium text-stone-800">
                    <Clock size={14} className="shrink-0 text-stone-400" />
                    {t("agentScanDialog.autoSyncTitle")}
                  </div>
                  <p className="mt-1 text-xs leading-relaxed text-stone-500">
                    {t("agentScanDialog.autoSyncHint")}
                  </p>
                </div>
                <button
                  disabled={syncing}
                  onClick={() => runAutoSyncAction(() => api.autoSyncSetEnabled(!autoSync.enabled))}
                  aria-pressed={autoSync.enabled}
                  className={`relative h-6 w-11 shrink-0 rounded-full transition-colors disabled:opacity-50 ${
                    autoSync.enabled ? "bg-emerald-500" : "bg-stone-300"
                  }`}
                >
                  <span
                    className={`absolute top-0.5 h-5 w-5 rounded-full bg-white shadow transition-all ${
                      autoSync.enabled ? "left-[22px]" : "left-0.5"
                    }`}
                  />
                </button>
              </div>

              {autoSync.enabled && (
                <div className="mt-3 flex flex-wrap items-center gap-2">
                  <span className="text-xs text-stone-500">{t("agentScanDialog.autoSyncEvery")}</span>
                  {autoSync.interval_choices.map((m) => (
                    <button
                      key={m}
                      disabled={syncing}
                      onClick={() => runAutoSyncAction(() => api.autoSyncSetInterval(m))}
                      className={`rounded-lg border px-2.5 py-1 text-xs font-medium transition-colors disabled:opacity-50 ${
                        autoSync.interval_minutes === m
                          ? "border-emerald-300 bg-emerald-50 text-emerald-700"
                          : "border-stone-200 bg-stone-50 text-stone-600 hover:bg-stone-100"
                      }`}
                    >
                      {intervalLabel(m)}
                    </button>
                  ))}
                </div>
              )}

              <div className="mt-3 flex items-center justify-between gap-2">
                <span className="min-w-0 truncate text-xs text-stone-400">
                  {autoSync.last_run
                    ? t("agentScanDialog.autoSyncLastRun", {
                        when: new Date(autoSync.last_run).toLocaleString(),
                        result: autoSync.last_result ?? "",
                      })
                    : t("agentScanDialog.autoSyncNever")}
                </span>
                <button
                  disabled={syncing || autoSync.in_flight}
                  onClick={() => runAutoSyncAction(async () => {
                    const next = await api.autoSyncRunNow();
                    onImported();
                    return next;
                  })}
                  className="flex shrink-0 items-center gap-1.5 rounded-lg border border-stone-200 px-2.5 py-1 text-xs font-medium text-stone-600 hover:bg-stone-50 disabled:opacity-50"
                >
                  <RefreshCw size={12} className={syncing ? "animate-spin" : ""} />
                  {syncing ? t("agentScanDialog.autoSyncRunning") : t("agentScanDialog.autoSyncNow")}
                </button>
              </div>
            </div>
          )}
        </div>

        {/* Kept outside the scrolling body so it's always reachable. */}
        {showFooter && (
          <div className="shrink-0 border-t border-stone-100 px-6 py-4">
            <button
              disabled={selected.size === 0}
              onClick={runImport}
              className="w-full rounded-xl bg-gradient-to-r from-violet-500 to-fuchsia-500 py-2.5 text-sm font-medium text-white shadow-sm transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
            >
              {totalSessions > 0 ? t("agentScanDialog.indexImportWithCount", { n: totalSessions.toLocaleString() }) : t("agentScanDialog.indexImport")}
            </button>
            <p className="mt-2 text-center text-[11px] text-stone-400">
              {t("agentScanDialog.readOnlyHint")}
            </p>
          </div>
        )}
      </div>
    </div>
  );
}
