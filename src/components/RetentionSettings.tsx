import { useEffect, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { X, Archive, Save, RotateCcw, FileSearch, AlertTriangle, Infinity as InfinityIcon, HelpCircle } from "lucide-react";
import { api, type AgentRetention } from "../lib/api";
import { useToast } from "../lib/toast";
import { useI18n } from "../lib/i18n";
import { ConfirmDialog } from "./ConfirmDialog";
import { useDismiss } from "../lib/useDismiss";

interface Props {
  onClose: () => void;
}

const PRESETS = [30, 90, 365, 365 * 3, 3650];

export function RetentionSettings({ onClose }: Props) {
  const dismiss = useDismiss(onClose);
  const { t } = useI18n();
  const { push } = useToast();
  const [agents, setAgents] = useState<AgentRetention[]>([]);
  // Session-only: a sandboxed build reaches ~/.claude/settings.json only
  // through a file the user picked, and that grant doesn't outlive the app.
  const [claudePath, setClaudePath] = useState<string | undefined>();
  const [draft, setDraft] = useState("");
  const [saving, setSaving] = useState(false);
  // `null` inside means "remove the key" (restore default); `undefined` = no dialog.
  const [pendingShorter, setPendingShorter] = useState<{ days: number | null } | undefined>();

  const claude = agents.find((a) => a.tool === "claude-code");
  const defaultDays = claude?.default_days ?? 30;
  const effectiveDays = claude?.configured_days ?? defaultDays;

  const load = (path?: string) =>
    api.retentionStatus(path).then((list) => {
      setAgents(list);
      const c = list.find((a) => a.tool === "claude-code");
      setDraft(String(c?.configured_days ?? c?.default_days ?? 30));
    }).catch((e) => push(String(e), "error"));

  useEffect(() => { load(); }, []);

  const formatDays = (n: number) =>
    n % 365 === 0 ? t("retentionSettings.years", { n: n / 365 }) : t("retentionSettings.days", { n });

  const write = async (days: number | null, allowShorter: boolean) => {
    setSaving(true);
    try {
      const next = await api.retentionSetClaudeDays(days, allowShorter, claudePath);
      setAgents((prev) => prev.map((a) => (a.tool === next.tool ? next : a)));
      setDraft(String(next.configured_days ?? next.default_days ?? 30));
      push(t("retentionSettings.savedToast"), "success");
    } catch (e) {
      push(t("retentionSettings.saveFailed", { error: String(e) }), "error");
    } finally {
      setSaving(false);
      setPendingShorter(undefined);
    }
  };

  const draftDays = Number(draft);
  const draftValid = Number.isInteger(draftDays) && draftDays >= 1 && draftDays <= 36500;

  // Shortening the window makes Claude Code delete transcripts on its next
  // start — ask first, whether it's below the default or just below today's
  // value (which includes "restore default" from a longer setting).
  const requestWrite = (days: number | null) => {
    const target = days ?? defaultDays;
    if (target < defaultDays || target < effectiveDays) {
      setPendingShorter({ days });
      return;
    }
    write(days, false);
  };

  const save = () => {
    if (draftValid) requestWrite(draftDays);
  };

  const pickFile = async () => {
    const file = await open({
      multiple: false,
      title: t("retentionSettings.pickFileTitle"),
      defaultPath: claude?.config_path ?? undefined,
      filters: [{ name: "settings.json", extensions: ["json"] }],
    });
    if (!file || typeof file !== "string") return;
    setClaudePath(file);
    await load(file);
  };

  const inputCls =
    "h-9 w-24 rounded-xl border border-stone-200 bg-stone-50 px-3 text-sm tabular-nums outline-none transition-colors focus:border-amber-300 focus:bg-white focus:ring-2 focus:ring-amber-100";
  const labelCls = "mb-1.5 flex items-center gap-1.5 text-xs font-semibold text-stone-600";
  const others = agents.filter((a) => a.tool !== "claude-code");
  const missing = claude && !claude.readable;

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/30 backdrop-blur-sm" {...dismiss}>
      <div className="w-[560px] overflow-hidden rounded-2xl bg-white shadow-2xl ring-1 ring-stone-200">
        {/* Header */}
        <div className="flex items-center justify-between border-b border-stone-100 px-6 py-4">
          <div className="flex items-center gap-2.5">
            <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-stone-100 text-stone-600">
              <Archive size={17} />
            </div>
            <div>
              <h2 className="font-semibold text-stone-800">{t("retentionSettings.title")}</h2>
              <p className="text-xs text-stone-400">{t("retentionSettings.subtitle")}</p>
            </div>
          </div>
          <button onClick={onClose} className="rounded-full p-1.5 text-stone-400 hover:bg-stone-100 hover:text-stone-600">
            <X size={17} />
          </button>
        </div>

        <div className="space-y-5 px-6 py-5">
          {/* Claude Code */}
          {claude && (
            <div>
              <div className="mb-2 flex items-baseline justify-between">
                <span className="text-sm font-semibold text-stone-800">Claude Code</span>
                <span className="text-xs text-stone-500">
                  {t("retentionSettings.current")}
                  <span className="font-medium text-stone-700">{formatDays(effectiveDays)}</span>
                  {claude.configured_days == null && t("retentionSettings.isDefault")}
                </span>
              </div>
              <p className="mb-3 text-[11px] leading-relaxed text-stone-400">
                {t("retentionSettings.claudeHint", { n: defaultDays })}
              </p>

              {(claude.error || missing) && (
                <div className="mb-3 flex items-start gap-2 rounded-xl border border-amber-200 bg-amber-50 px-3 py-2 text-[11px] text-amber-700">
                  <AlertTriangle size={13} className="mt-0.5 shrink-0" />
                  <div className="min-w-0 flex-1">
                    <p>{claude.error ?? t("retentionSettings.fileMissing")}</p>
                    <button onClick={pickFile} className="mt-1 inline-flex items-center gap-1 font-medium underline-offset-2 hover:underline">
                      <FileSearch size={12} />
                      {t("retentionSettings.pickFile")}
                    </button>
                  </div>
                </div>
              )}

              <label className={labelCls}>{t("retentionSettings.keepFor")}</label>
              <div className="mb-2 flex flex-wrap gap-1.5">
                {PRESETS.map((n) => (
                  <button
                    key={n}
                    onClick={() => setDraft(String(n))}
                    className={`rounded-full border px-3 py-1 text-xs transition-colors ${
                      draftDays === n
                        ? "border-stone-900 bg-stone-900 text-white"
                        : "border-stone-200 text-stone-600 hover:bg-stone-50"
                    }`}
                  >
                    {formatDays(n)}
                    {n === defaultDays && t("retentionSettings.isDefault")}
                  </button>
                ))}
              </div>
              <div className="flex items-center gap-2">
                <input
                  type="number"
                  min={1}
                  max={36500}
                  value={draft}
                  onChange={(e) => setDraft(e.target.value)}
                  className={inputCls}
                />
                <span className="text-xs text-stone-500">{t("retentionSettings.daysUnit")}</span>
                {draftValid && draftDays < defaultDays && (
                  <span className="flex items-center gap-1 text-[11px] text-rose-600">
                    <AlertTriangle size={12} />
                    {t("retentionSettings.belowDefault", { n: defaultDays })}
                  </span>
                )}
                {!draftValid && draft !== "" && (
                  <span className="text-[11px] text-rose-600">{t("retentionSettings.invalid")}</span>
                )}
              </div>
              {claude.config_path && (
                <p className="mt-2 truncate text-[11px] text-stone-400" title={claude.config_path}>
                  {claude.config_path}
                </p>
              )}
            </div>
          )}

          {/* Other agents: nothing to configure, but say what happens */}
          {others.length > 0 && (
            <div className="space-y-1.5 border-t border-stone-100 pt-4">
              {others.map((a) => (
                <div key={a.tool} className="flex items-start gap-2 text-xs">
                  {a.policy === "keeps_forever" ? (
                    <InfinityIcon size={13} className="mt-0.5 shrink-0 text-emerald-500" />
                  ) : (
                    <HelpCircle size={13} className="mt-0.5 shrink-0 text-stone-400" />
                  )}
                  <span className="w-32 shrink-0 font-medium text-stone-700">{a.label}</span>
                  <span className="text-stone-500">
                    {a.tool === "codex"
                      ? t("retentionSettings.codexPolicy")
                      : t("retentionSettings.unknownPolicy")}
                  </span>
                </div>
              ))}
            </div>
          )}
        </div>

        {/* Actions */}
        <div className="flex items-center justify-between gap-2 border-t border-stone-100 px-6 py-4">
          <button
            onClick={() => requestWrite(null)}
            disabled={saving || !claude || claude.configured_days == null}
            className="flex items-center gap-1.5 rounded-xl px-3 py-2 text-sm text-stone-500 transition-colors hover:bg-stone-50 hover:text-stone-700 disabled:opacity-40"
          >
            <RotateCcw size={13} />
            {t("retentionSettings.restoreDefault")}
          </button>
          <div className="flex items-center gap-2">
            <button
              onClick={onClose}
              className="rounded-xl border border-stone-200 px-4 py-2 text-sm font-medium text-stone-600 transition-colors hover:bg-stone-50"
            >
              {t("common.cancel")}
            </button>
            <button
              onClick={save}
              disabled={saving || !claude || !draftValid || draftDays === claude.configured_days}
              className="flex items-center gap-1.5 rounded-xl bg-stone-900 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-stone-800 disabled:opacity-50"
            >
              <Save size={14} />
              {t("retentionSettings.save")}
            </button>
          </div>
        </div>
      </div>

      {pendingShorter && (() => {
        const n = pendingShorter.days ?? defaultDays;
        return (
          <ConfirmDialog
            title={t("retentionSettings.confirmTitle")}
            message={
              n < defaultDays
                ? t("retentionSettings.confirmBelowDefault", { n, d: defaultDays })
                : t("retentionSettings.confirmShorter", { n, cur: effectiveDays })
            }
            confirmLabel={t("retentionSettings.confirmButton")}
            cancelLabel={t("common.cancel")}
            busy={saving}
            onConfirm={() => write(pendingShorter.days, true)}
            onCancel={() => setPendingShorter(undefined)}
          />
        );
      })()}
    </div>
  );
}
