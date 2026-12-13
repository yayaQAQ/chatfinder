import { useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from "react";
import { writeText as clipboardWrite } from "@tauri-apps/plugin-clipboard-manager";
import { useParams, useSearchParams, useNavigate } from "react-router-dom";
import { openUrl } from "@tauri-apps/plugin-opener";
import { save as saveDialog } from "@tauri-apps/plugin-dialog";
import { writeTextFile } from "@tauri-apps/plugin-fs";
import { useVirtualizer } from "@tanstack/react-virtual";
import {
  ArrowLeft, ExternalLink, Star, MessageSquare, Copy, Check, PanelRightClose, PanelRight,
  Search, ChevronUp, ChevronDown, X, Trash2, FolderOpen, Settings, ListFilter, FileText,
  ArrowDownToLine, Download, Coins, GitFork,
} from "lucide-react";
import { api, type ConversationSummary, type MessageRow, type ResumeCommand } from "../lib/api";
import { FavoriteModal } from "../components/FavoriteModal";
import { MessageBubble } from "../components/MessageBubble";
import { ConfirmDialog } from "../components/ConfirmDialog";
import { PathConversationsDialog } from "../components/PathConversationsDialog";
import { TerminalSettings } from "../components/TerminalSettings";
import { EventRow, GroupRow, StepRow, SummaryRow } from "../components/reader/Rows";
import { Outline } from "../components/reader/Outline";
import { selectionToMarkdown } from "../lib/markdown";
import { useI18n, formatLongDate, type TranslationKey } from "../lib/i18n";
import { useToast } from "../lib/toast";
import { platformLabel } from "../lib/platforms";
import { modelLabel, modelFamily, modelBadgeClass } from "../lib/models";
import {
  buildTurns, findHits, flattenRows, formatTokens, locate, rowMessages, sessionMarkdown, turnMarkdown,
  type Row, type SearchHit, type ViewMode,
} from "../lib/turns";

const VIEW_MODES: { value: ViewMode; labelKey: TranslationKey }[] = [
  { value: "all", labelKey: "reader.modeAll" },
  { value: "chat", labelKey: "reader.modeChat" },
  { value: "changes", labelKey: "reader.modeChanges" },
];

const ROW_ESTIMATE: Record<Row["type"], number> = {
  question: 96, reply: 180, step: 30, summary: 40, group: 30, event: 44,
};
const ROW_GAP: Record<Row["type"], string> = {
  question: "pb-4", reply: "pb-6", step: "pb-0.5", summary: "pb-2", group: "pb-0.5", event: "pb-4",
};

function toggleIn<T>(set: Set<T>, v: T): Set<T> {
  const next = new Set(set);
  if (next.has(v)) next.delete(v);
  else next.add(v);
  return next;
}

function isTyping(e: KeyboardEvent): boolean {
  const el = e.target as HTMLElement | null;
  return !!el && (el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.isContentEditable);
}

export function ConversationDetail({ onDataChanged }: { onDataChanged?: () => void } = {}) {
  const { t, lang } = useI18n();
  const { push } = useToast();
  const { id } = useParams<{ id: string }>();
  const navigate = useNavigate();
  const [searchParams] = useSearchParams();
  const targetMsgId = searchParams.get("msg");
  const [conv, setConv] = useState<ConversationSummary | null>(null);
  const [messages, setMessages] = useState<MessageRow[]>([]);
  const [loading, setLoading] = useState(true);
  const [idCopied, setIdCopied] = useState(false);
  const [sourceCopied, setSourceCopied] = useState(false);
  const [deleteConfirmOpen, setDeleteConfirmOpen] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [pathDialogOpen, setPathDialogOpen] = useState(false);
  const [highlightedId, setHighlightedId] = useState<string | null>(null);
  const [selection, setSelection] = useState<{ text: string; messageId: string | null } | null>(null);
  const [favoriteTarget, setFavoriteTarget] = useState<{ text: string; messageId: string | null } | null>(null);
  const [resuming, setResuming] = useState(false);
  const [resumeCmdCopied, setResumeCmdCopied] = useState(false);
  const [panelOpen, setPanelOpen] = useState(true);
  const [terminalSettingsOpen, setTerminalSettingsOpen] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);

  // ── Reader view state ──────────────────────────────────────────────────
  const [mode, setMode] = useState<ViewMode>("all");
  const [expandAll, setExpandAll] = useState(false);
  const [toggledTurns, setToggledTurns] = useState<Set<number>>(new Set());
  const [toggledGroups, setToggledGroups] = useState<Set<string>>(new Set());
  const [openItems, setOpenItems] = useState<Set<string>>(new Set());
  const [targetLoc, setTargetLoc] = useState<string | null>(null);

  useEffect(() => {
    api.getSetting("reader_mode").then((v) => {
      if (v === "all" || v === "chat" || v === "changes") setMode(v);
    }).catch(() => {});
    api.getSetting("reader_expand_all").then((v) => setExpandAll(v === "1")).catch(() => {});
  }, []);
  const changeMode = (m: ViewMode) => {
    setMode(m);
    api.setSetting("reader_mode", m).catch(() => {});
  };
  const changeExpandAll = (v: boolean) => {
    setExpandAll(v);
    setToggledTurns(new Set());
    api.setSetting("reader_expand_all", v ? "1" : "0").catch(() => {});
  };

  const turns = useMemo(() => buildTurns(messages), [messages]);
  const locations = useMemo(() => locate(turns), [turns]);
  const cwd = conv?.cwd || conv?.summary || undefined;

  // ── In-conversation search ─────────────────────────────────────────────
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const query = useDeferredValue(searchOpen ? searchQuery.trim() : "");
  const [hitIndex, setHitIndex] = useState(0);
  const searchInputRef = useRef<HTMLInputElement>(null);
  const hits = useMemo(() => findHits(turns, query, mode), [turns, query, mode]);
  const hitMsgIds = useMemo(() => new Set(hits.map((h) => h.msgId)), [hits]);

  // Whatever a search hit or a jump target sits in has to be open.
  const forced = useMemo(() => {
    const turnsSet = new Set<number>();
    const groups = new Set<string>();
    const items = new Set<string>();
    const add = (msgId: string) => {
      const loc = locations.get(msgId);
      if (!loc) return;
      turnsSet.add(loc.turn);
      if (loc.group) groups.add(loc.group);
      if (loc.step) items.add(loc.step);
      items.add(msgId);
    };
    hitMsgIds.forEach(add);
    if (targetLoc) add(targetLoc);
    return { turns: turnsSet, groups, items };
  }, [hitMsgIds, targetLoc, locations]);

  const rows = useMemo(
    () =>
      flattenRows(turns, {
        mode,
        expandAll,
        toggledTurns,
        toggledGroups,
        forceTurns: forced.turns,
        forceGroups: forced.groups,
      }),
    [turns, mode, expandAll, toggledTurns, toggledGroups, forced],
  );
  const rowByMsg = useMemo(() => {
    const m = new Map<string, number>();
    rows.forEach((r, i) => rowMessages(r).forEach((msg) => m.set(msg.id, i)));
    return m;
  }, [rows]);
  const questionRows = useMemo(
    () => rows.flatMap((r, i) => (r.type === "question" ? [{ turn: r.turn, row: i }] : [])),
    [rows],
  );

  // ── Virtual list ───────────────────────────────────────────────────────
  const scrollRef = useRef<HTMLDivElement>(null);
  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: (i) => ROW_ESTIMATE[rows[i].type],
    getItemKey: (i) => rows[i].key,
    overscan: 8,
    paddingStart: 24,
    paddingEnd: 64,
  });
  const virtualItems = virtualizer.getVirtualItems();
  const scrollOffset = virtualizer.scrollOffset ?? 0;
  const activeTurn = (() => {
    const first = virtualItems.find((v) => v.end > scrollOffset + 40);
    return first ? rows[first.index]?.turn ?? 0 : 0;
  })();
  const viewport = scrollRef.current?.clientHeight ?? 0;
  const nearBottom = scrollOffset + viewport >= virtualizer.getTotalSize() - 400;

  /** Scroll a row into view, then (once mounted) the n-th search mark in it. */
  const scrollToMessage = useCallback(
    (msgId: string, occ?: number) => {
      const idx = rowByMsg.get(msgId);
      if (idx == null) return;
      virtualizer.scrollToIndex(idx, { align: "center" });
      // Rows mount and measure over a couple of frames; re-centre on the
      // exact element once its real height is known.
      const settle = (tries: number) => {
        const rowEl = scrollRef.current?.querySelector(`[data-index="${idx}"]`);
        if (!rowEl) {
          if (tries > 0) setTimeout(() => settle(tries - 1), 50);
          return;
        }
        const msgEl = rowEl.querySelector(`[data-message-id="${CSS.escape(msgId)}"]`) ?? rowEl;
        scrollRef.current?.querySelectorAll("mark.current-hit").forEach((m) => m.classList.remove("current-hit"));
        if (occ != null) {
          const marks = msgEl.querySelectorAll("mark");
          const mark = marks[occ] ?? marks[0];
          if (mark) {
            mark.classList.add("current-hit");
            mark.scrollIntoView({ block: "center" });
            return;
          }
        }
        msgEl.scrollIntoView({ block: "center" });
      };
      setTimeout(() => settle(6), 60);
    },
    [rowByMsg, virtualizer],
  );

  const gotoHit = (index: number) => {
    if (hits.length === 0) return;
    const wrapped = ((index % hits.length) + hits.length) % hits.length;
    setHitIndex(wrapped);
    const h: SearchHit = hits[wrapped];
    scrollToMessage(h.msgId, h.occ);
  };

  // First hit whenever the result set changes.
  useEffect(() => {
    if (!searchOpen || hits.length === 0) return;
    setHitIndex(0);
    scrollToMessage(hits[0].msgId, hits[0].occ);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hits, searchOpen]);

  useEffect(() => {
    if (searchOpen) searchInputRef.current?.focus();
  }, [searchOpen]);

  const closeSearch = () => {
    setSearchOpen(false);
    setSearchQuery("");
    setHitIndex(0);
  };

  const jumpToTurn = useCallback(
    (turn: number) => {
      const q = questionRows.find((r) => r.turn === turn);
      if (q) virtualizer.scrollToIndex(q.row, { align: "start" });
    },
    [questionRows, virtualizer],
  );

  // j / k step through turns; ⌘F / Ctrl+F opens the in-conversation search.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f") {
        e.preventDefault();
        setSearchOpen(true);
        searchInputRef.current?.focus();
        return;
      }
      if (isTyping(e) || e.metaKey || e.ctrlKey || e.altKey) return;
      if (e.key !== "j" && e.key !== "k") return;
      const pos = questionRows.findIndex((r) => r.turn === activeTurn);
      const next = e.key === "j" ? pos + 1 : pos - 1;
      const target = questionRows[Math.max(0, Math.min(questionRows.length - 1, next))];
      if (target) virtualizer.scrollToIndex(target.row, { align: "start" });
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [questionRows, activeTurn, virtualizer]);

  // ── Resume in terminal ─────────────────────────────────────────────────
  // The backend knows every agent's resume syntax and applies the proxy /
  // extra-args / shell settings itself. A fork starts a new session from this
  // one's history instead of appending to it (Claude Code only).
  const [resumeCommand, setResumeCommand] = useState<ResumeCommand | null>(null);
  const [forkCommand, setForkCommand] = useState<ResumeCommand | null>(null);
  const loadResumeSettings = useCallback(() => {
    if (!conv) return;
    api.resumeCommand(conv.id).then(setResumeCommand).catch(() => setResumeCommand(null));
    if (conv.platform === "claude-code")
      api.resumeCommand(conv.id, true).then(setForkCommand).catch(() => setForkCommand(null));
    else setForkCommand(null);
  }, [conv]);

  useEffect(() => {
    loadResumeSettings();
  }, [loadResumeSettings]);

  const handleResume = async (command: ResumeCommand | null = resumeCommand) => {
    if (!command) return;
    setResuming(true);
    try {
      await api.launchResumeTerminal(command.cmd, command.cwd ?? undefined);
      push(t("conversationDetail.resumeOpened"), "success");
    } catch {
      // Sandbox blocks process spawning — fall back to clipboard so the user
      // can paste the command in their own terminal.
      try {
        await clipboardWrite(command.cmd);
        push(t("conversationDetail.resumeCopied"), "info");
      } catch {
        push(command.cmd, "info");
      }
    } finally {
      setResuming(false);
    }
  };

  const handleCopyResumeCommand = async () => {
    if (!resumeCommand) return;
    try {
      await clipboardWrite(resumeCommand.full);
    } catch {
      await navigator.clipboard.writeText(resumeCommand.full).catch(() => {});
    }
    setResumeCmdCopied(true);
    push(t("conversationDetail.resumeCommandCopied"), "success");
    setTimeout(() => setResumeCmdCopied(false), 1600);
  };

  const deleteConversation = async () => {
    if (!id) return;
    setDeleting(true);
    try {
      await api.deleteConversation(id);
      push(t("common.deleteConversationToast"), "success");
      onDataChanged?.();
      navigate("/");
    } catch (e) {
      push(String(e), "error");
    } finally {
      setDeleting(false);
      setDeleteConfirmOpen(false);
    }
  };

  // ── Export ─────────────────────────────────────────────────────────────
  const mdLabels = { cwd, userLabel: t("reader.you"), agentLabel: t("reader.agent") };
  const copyTurn = async (turnIndex: number) => {
    const turn = turns[turnIndex];
    if (!turn) return;
    const md = turnMarkdown(turn, mdLabels);
    await clipboardWrite(md).catch(() => navigator.clipboard.writeText(md));
    push(t("reader.turnCopied"), "success");
  };
  const exportSession = async () => {
    if (!conv) return;
    setMenuOpen(false);
    const safe = (conv.title || conv.id).replace(/[\\/:*?"<>|\n\r]+/g, " ").trim().slice(0, 80) || "conversation";
    try {
      const path = await saveDialog({ defaultPath: `${safe}.md`, filters: [{ name: "Markdown", extensions: ["md"] }] });
      if (!path) return;
      const header = [
        `${platformLabel(conv.platform, lang)} · ${conv.id}`,
        ...(cwd ? [cwd] : []),
        ...(conv.updated_at ? [formatLongDate(conv.updated_at, lang)] : []),
        ...(conv.models.length ? [conv.models.join(", ")] : []),
      ];
      await writeTextFile(path, sessionMarkdown(conv.title || conv.id, turns, { ...mdLabels, header }));
      push(t("reader.exported", { path }), "success");
    } catch (e) {
      push(t("reader.exportFailed", { err: String(e) }), "error");
    }
  };

  // ── Load ───────────────────────────────────────────────────────────────
  useEffect(() => {
    if (!id) return;
    setLoading(true);
    setToggledTurns(new Set());
    setToggledGroups(new Set());
    setOpenItems(new Set());
    api
      .getConversation(id)
      .then(([c, msgs]) => {
        setConv(c);
        setMessages(msgs);
      })
      .finally(() => setLoading(false));
  }, [id]);

  // A global-search hit: open whatever it sits in, scroll there, flash it.
  useEffect(() => {
    if (loading || !targetMsgId) return;
    setTargetLoc(targetMsgId);
    setHighlightedId(targetMsgId);
    const clear = setTimeout(() => setHighlightedId(null), 2500);
    return () => clearTimeout(clear);
  }, [loading, targetMsgId]);
  useEffect(() => {
    if (targetLoc && rowByMsg.has(targetLoc)) scrollToMessage(targetLoc);
    // Only once the forced-open rows exist.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [targetLoc, rowByMsg.has(targetLoc ?? "")]);

  const handleMouseUp = () => {
    const sel = window.getSelection();
    const plainText = sel?.toString().trim();
    if (!plainText || !scrollRef.current) return;
    if (!sel || sel.rangeCount === 0) return;
    const anchorNode = sel.anchorNode;
    if (!anchorNode || !scrollRef.current.contains(anchorNode)) return;

    let node: Node | null = anchorNode;
    let messageId: string | null = null;
    while (node) {
      if (node instanceof HTMLElement && node.dataset.messageId) {
        messageId = node.dataset.messageId;
        break;
      }
      node = node.parentNode;
    }
    // Reconstruct markdown from the selected DOM range so bold/code/lists/
    // links survive into the favorite instead of being flattened to plain text.
    const text = selectionToMarkdown(sel.getRangeAt(0)) || plainText;
    setSelection({ text, messageId });
  };

  if (loading) {
    return (
      <div className="flex h-full items-center justify-center">
        <div className="flex flex-col items-center gap-3 text-stone-400">
          <div className="h-6 w-6 animate-spin rounded-full border-2 border-stone-300 border-t-orange-400" />
          <span className="text-sm">{t("conversationDetail.loading")}</span>
        </div>
      </div>
    );
  }

  if (!conv) {
    return <div className="flex h-full items-center justify-center text-sm text-stone-400">{t("conversationDetail.notFound")}</div>;
  }

  const platformLabelText = platformLabel(conv.platform, lang);
  const platformColor =
    conv.platform === "claude"
      ? "from-orange-400 to-rose-500"
      : conv.platform === "deepseek" || conv.platform === "deepseek-harness"
      ? "from-blue-500 to-indigo-600"
      : conv.platform === "claude-code"
      ? "from-amber-400 to-orange-600"
      : conv.platform === "codex"
      ? "from-sky-400 to-indigo-500"
      : conv.platform === "pi"
      ? "from-violet-400 to-purple-600"
      : "from-emerald-400 to-teal-600";
  const [tokIn, tokOut, tokCacheRead, tokCacheWrite] = conv.tokens ?? [0, 0, 0, 0];
  const hasTokens = tokIn + tokOut + tokCacheRead + tokCacheWrite > 0;
  const hasQuestions = questionRows.length > 0;

  const hq = (msgs: MessageRow[]) => (query && msgs.some((m) => hitMsgIds.has(m.id)) ? query : undefined);

  const renderRow = (row: Row) => {
    switch (row.type) {
      case "question":
        return (
          <MessageBubble
            message={row.msg}
            platform={conv.platform}
            lazy={false}
            highlighted={row.msg.id === highlightedId}
            highlightQuery={hq([row.msg])}
            footer={
              <button
                onClick={() => copyTurn(row.turn)}
                title={t("reader.copyTurn")}
                className="rounded p-0.5 text-stone-300 opacity-0 transition-opacity hover:text-orange-600 group-hover:opacity-100"
              >
                <Copy size={11} />
              </button>
            }
          />
        );
      case "reply":
        return (
          <MessageBubble
            message={row.msg}
            platform={conv.platform}
            lazy={false}
            showModel={row.showModel}
            highlighted={row.msg.id === highlightedId}
            highlightQuery={hq([row.msg])}
          />
        );
      case "summary":
        return (
          <SummaryRow
            turn={turns[row.turn]}
            expanded={row.expanded}
            onToggle={() => setToggledTurns((s) => toggleIn(s, row.turn))}
          />
        );
      case "group":
        return (
          <GroupRow
            group={row.group}
            expanded={row.expanded}
            onToggle={() => setToggledGroups((s) => toggleIn(s, row.group.id))}
          />
        );
      case "step": {
        const msgs = rowMessages(row);
        return (
          <div className={msgs.some((m) => m.id === highlightedId) ? "rounded-lg bg-amber-50" : ""}>
            <StepRow
              step={row.step}
              cwd={cwd}
              nested={row.nested}
              open={openItems.has(row.step.id) || forced.items.has(row.step.id)}
              onToggle={() => setOpenItems((s) => toggleIn(s, row.step.id))}
              highlightQuery={hq(msgs)}
            />
          </div>
        );
      }
      case "event":
        return (
          <EventRow
            msg={row.msg}
            open={openItems.has(row.msg.id) || forced.items.has(row.msg.id)}
            onToggle={() => setOpenItems((s) => toggleIn(s, row.msg.id))}
            highlightQuery={hq([row.msg])}
          />
        );
    }
  };

  return (
    <div className="flex h-full flex-col bg-[#f7f5f2]">
      {/* Header */}
      <div className="flex items-center gap-3 border-b border-stone-200 bg-white px-5 py-3.5 shadow-sm">
        <button
          onClick={() => navigate(-1)}
          className="flex h-8 w-8 items-center justify-center rounded-xl text-stone-400 transition-colors hover:bg-stone-100 hover:text-stone-700"
        >
          <ArrowLeft size={17} />
        </button>
        <div
          className={`flex h-7 w-7 shrink-0 items-center justify-center rounded-lg bg-gradient-to-br ${platformColor} text-white shadow-sm text-xs font-bold`}
        >
          {platformLabelText[0]}
        </div>
        <div className="flex-1 min-w-0">
          <h1 className="truncate font-semibold text-stone-800">{conv.title || t("common.untitledConversation")}</h1>
          <div className="flex items-center gap-2 flex-wrap">
            <p className="text-xs text-stone-400">
              {platformLabelText} · {t("common.messageCount", { n: conv.message_count })}
              {conv.updated_at ? ` · ${formatLongDate(conv.updated_at, lang)}` : ""}
            </p>
            {/* Every model this session ran on — a session can switch mid-way,
                so all of them are listed, in the order they first appear. */}
            {conv.models.map((m) => (
              <span
                key={m}
                title={m}
                className={`rounded-full border px-1.5 py-0.5 text-[10px] font-medium ${modelBadgeClass[modelFamily(m)]}`}
              >
                {modelLabel(m)}
              </span>
            ))}
            {hasTokens && (
              <span
                title={`${t("reader.tokens", { in: tokIn.toLocaleString(), out: tokOut.toLocaleString(), cache: tokCacheRead.toLocaleString() })}${tokCacheWrite ? ` · cache write ${tokCacheWrite.toLocaleString()}` : ""}`}
                className="flex items-center gap-1 rounded-full bg-stone-100 px-1.5 py-0.5 text-[10px] tabular-nums text-stone-500"
              >
                <Coins size={10} />
                ↑{formatTokens(tokIn + tokCacheRead + tokCacheWrite)} ↓{formatTokens(tokOut)}
              </span>
            )}
            <button
              onClick={() => {
                navigator.clipboard.writeText(conv.id);
                setIdCopied(true);
                setTimeout(() => setIdCopied(false), 1800);
              }}
              title={t("conversationDetail.copyId")}
              className="flex items-center gap-1 rounded-md bg-stone-100 px-1.5 py-0.5 font-mono text-[10px] text-stone-400 transition-colors hover:bg-stone-200 hover:text-stone-600"
            >
              {idCopied ? <Check size={9} /> : <Copy size={9} />}
              {conv.id.slice(0, 8)}…
            </button>
          </div>
          {/* The original transcript / export file — handy for pointing
              another agent at the raw conversation instead of retyping it. */}
          {conv.source_path ? (
            <div className="mt-0.5 flex max-w-full items-center gap-1 font-mono text-[11px] text-stone-400">
              <button
                onClick={async () => {
                  await clipboardWrite(conv.source_path).catch(() => navigator.clipboard.writeText(conv.source_path));
                  setSourceCopied(true);
                  push(t("conversationDetail.sourcePathCopied"), "success");
                  setTimeout(() => setSourceCopied(false), 1800);
                }}
                title={t("conversationDetail.copySourcePath")}
                className="flex min-w-0 items-center gap-1 rounded-md px-0.5 transition-colors hover:text-orange-600"
              >
                {sourceCopied ? <Check size={11} className="shrink-0" /> : <FileText size={11} className="shrink-0" />}
                <span className="truncate">{conv.source_path}</span>
              </button>
              <button
                onClick={() => api.revealConversationSource(conv.id).catch((e) => push(String(e), "error"))}
                title={t("conversationDetail.revealSource")}
                className="shrink-0 rounded-md p-0.5 transition-colors hover:bg-stone-100 hover:text-orange-600"
              >
                <ExternalLink size={11} />
              </button>
            </div>
          ) : (
            <p className="mt-0.5 flex items-center gap-1 text-[11px] text-stone-300" title={t("conversationDetail.sourceUnknown")}>
              <FileText size={11} className="shrink-0" />
              <span className="truncate">{t("conversationDetail.sourceUnknown")}</span>
            </p>
          )}
          {conv.summary && (
            <button
              onClick={() => setPathDialogOpen(true)}
              title={t("conversationDetail.viewPathConversations")}
              className="mt-0.5 flex max-w-full items-center gap-1 rounded-md px-0.5 font-mono text-[11px] text-stone-400 transition-colors hover:text-orange-600"
            >
              <FolderOpen size={11} className="shrink-0" />
              <span className="truncate">{conv.summary}</span>
            </button>
          )}
        </div>
        <div className="flex items-center gap-2">
          <div className="relative">
            <button
              onClick={() => setMenuOpen((v) => !v)}
              title={t("conversationDetail.filterKinds")}
              className={`flex h-8 w-8 items-center justify-center rounded-xl transition-colors ${
                menuOpen || mode !== "all" ? "bg-amber-100 text-amber-600" : "text-stone-400 hover:bg-stone-100 hover:text-stone-700"
              }`}
            >
              <ListFilter size={15} />
            </button>
            {menuOpen && (
              <>
                <div className="fixed inset-0 z-10" onClick={() => setMenuOpen(false)} />
                <div className="absolute right-0 top-10 z-20 w-56 rounded-xl border border-stone-200 bg-white p-1.5 shadow-xl">
                  {VIEW_MODES.map((m) => (
                    <label
                      key={m.value}
                      className="flex cursor-pointer items-center gap-2 rounded-lg px-2 py-1.5 text-sm text-stone-700 hover:bg-stone-50"
                    >
                      <input
                        type="radio"
                        name="reader-mode"
                        checked={mode === m.value}
                        onChange={() => changeMode(m.value)}
                        className="h-3.5 w-3.5 accent-amber-600"
                      />
                      {t(m.labelKey)}
                    </label>
                  ))}
                  <div className="my-1 h-px bg-stone-100" />
                  <label className="flex cursor-pointer items-center gap-2 rounded-lg px-2 py-1.5 text-sm text-stone-700 hover:bg-stone-50">
                    <input
                      type="checkbox"
                      checked={expandAll}
                      onChange={(e) => changeExpandAll(e.target.checked)}
                      className="h-3.5 w-3.5 accent-amber-600"
                    />
                    {t("reader.expandAll")}
                  </label>
                  <div className="my-1 h-px bg-stone-100" />
                  <button
                    onClick={exportSession}
                    className="flex w-full items-center gap-2 rounded-lg px-2 py-1.5 text-left text-sm text-stone-700 hover:bg-stone-50"
                  >
                    <Download size={14} className="text-stone-400" />
                    {t("reader.exportMarkdown")}
                  </button>
                  <p className="px-2 pb-0.5 pt-1.5 text-[10.5px] text-stone-400">{t("reader.shortcuts")}</p>
                </div>
              </>
            )}
          </div>
          <button
            onClick={() => setSearchOpen((v) => !v)}
            title={t("conversationDetail.searchInConversation")}
            className={`flex h-8 w-8 items-center justify-center rounded-xl transition-colors ${
              searchOpen ? "bg-amber-100 text-amber-600" : "text-stone-400 hover:bg-stone-100 hover:text-stone-700"
            }`}
          >
            <Search size={15} />
          </button>
          {resumeCommand && (
            <>
              <button
                onClick={() => handleResume()}
                disabled={resuming}
                title={resumeCommand.cmd}
                className="flex items-center gap-1.5 rounded-lg border border-stone-200 bg-white px-3 py-1.5 text-sm text-stone-600 transition-colors hover:bg-stone-50 hover:text-stone-800 disabled:opacity-50"
              >
                <ExternalLink size={13} />
                {resuming ? t("conversationDetail.resumeLaunching") : t("conversationDetail.resumeConversation")}
              </button>
              {forkCommand && (
                <button
                  onClick={() => handleResume(forkCommand)}
                  disabled={resuming}
                  title={`${t("reader.forkHint")}\n${forkCommand.cmd}`}
                  className="flex h-8 w-8 items-center justify-center rounded-lg border border-stone-200 bg-white text-stone-400 transition-colors hover:bg-stone-50 hover:text-stone-700 disabled:opacity-50"
                >
                  <GitFork size={14} />
                </button>
              )}
              <button
                onClick={handleCopyResumeCommand}
                title={`${t("conversationDetail.copyResumeCommand")}\n${resumeCommand.full}`}
                className={`flex h-8 w-8 items-center justify-center rounded-lg border transition-colors ${
                  resumeCmdCopied
                    ? "border-emerald-200 bg-emerald-50 text-emerald-600"
                    : "border-stone-200 bg-white text-stone-400 hover:bg-stone-50 hover:text-stone-700"
                }`}
              >
                {resumeCmdCopied ? <Check size={14} /> : <Copy size={14} />}
              </button>
              <button
                onClick={() => setTerminalSettingsOpen(true)}
                title={t("terminalSettings.title")}
                className="flex h-8 w-8 items-center justify-center rounded-lg border border-stone-200 bg-white text-stone-400 transition-colors hover:bg-stone-50 hover:text-stone-700"
              >
                <Settings size={14} />
              </button>
            </>
          )}
          {conv.url && !resumeCommand && (
            <button
              onClick={() => openUrl(conv.url!)}
              className="flex items-center gap-1.5 rounded-lg border border-stone-200 bg-white px-3 py-1.5 text-sm text-stone-600 transition-colors hover:bg-stone-50 hover:text-stone-800"
            >
              <ExternalLink size={13} />
              {t("conversationDetail.continueConversation")}
            </button>
          )}
          <button
            onClick={() => setDeleteConfirmOpen(true)}
            title={t("conversationDetail.deleteConversation")}
            className="flex h-8 w-8 items-center justify-center rounded-xl text-stone-400 transition-colors hover:bg-red-50 hover:text-red-600"
          >
            <Trash2 size={15} />
          </button>
        </div>
      </div>

      {/* In-conversation search bar */}
      {searchOpen && (
        <div className="flex items-center gap-2 border-b border-stone-200 bg-white px-5 py-2.5">
          <Search size={14} className="shrink-0 text-stone-400" />
          <input
            ref={searchInputRef}
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                gotoHit(e.shiftKey ? hitIndex - 1 : hitIndex + 1);
              } else if (e.key === "Escape") {
                closeSearch();
              }
            }}
            placeholder={t("conversationDetail.searchInConversationPlaceholder")}
            className="h-8 flex-1 rounded-lg border border-stone-200 bg-stone-50 px-3 text-sm outline-none transition-colors focus:border-amber-300 focus:bg-white focus:ring-2 focus:ring-amber-100"
          />
          <span className="shrink-0 whitespace-nowrap text-xs tabular-nums text-stone-400">
            {searchQuery.trim()
              ? hits.length > 0
                ? t("conversationDetail.searchMatchCount", { i: hitIndex + 1, n: hits.length })
                : t("conversationDetail.searchNoMatches")
              : ""}
          </span>
          <button
            onClick={() => gotoHit(hitIndex - 1)}
            disabled={hits.length === 0}
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-stone-400 transition-colors hover:bg-stone-100 hover:text-stone-700 disabled:opacity-30 disabled:hover:bg-transparent"
          >
            <ChevronUp size={15} />
          </button>
          <button
            onClick={() => gotoHit(hitIndex + 1)}
            disabled={hits.length === 0}
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-stone-400 transition-colors hover:bg-stone-100 hover:text-stone-700 disabled:opacity-30 disabled:hover:bg-transparent"
          >
            <ChevronDown size={15} />
          </button>
          <button
            onClick={closeSearch}
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-stone-400 transition-colors hover:bg-stone-100 hover:text-stone-700"
          >
            <X size={15} />
          </button>
        </div>
      )}

      {/* Body: transcript + outline */}
      <div className="flex flex-1 overflow-hidden">
        <div className="relative flex-1">
          <div ref={scrollRef} onMouseUp={handleMouseUp} className="absolute inset-0 overflow-y-auto">
            {messages.length === 0 ? (
              <div className="flex flex-col items-center gap-3 py-16 text-stone-400">
                <MessageSquare size={32} strokeWidth={1.5} />
                <p className="text-sm">{t("conversationDetail.noMessages")}</p>
              </div>
            ) : (
              <div className="relative mx-auto max-w-3xl px-5" style={{ height: virtualizer.getTotalSize() }}>
                {virtualItems.map((v) => {
                  const row = rows[v.index];
                  return (
                    <div
                      key={v.key}
                      data-index={v.index}
                      ref={virtualizer.measureElement}
                      className={`absolute left-5 right-5 top-0 ${ROW_GAP[row.type]}`}
                      style={{ transform: `translateY(${v.start}px)` }}
                    >
                      {renderRow(row)}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
          {!nearBottom && rows.length > 0 && (
            <button
              onClick={() => virtualizer.scrollToIndex(rows.length - 1, { align: "end" })}
              className="absolute bottom-5 right-6 flex items-center gap-1.5 rounded-full border border-stone-200 bg-white/95 px-3 py-1.5 text-xs text-stone-600 shadow-lg backdrop-blur transition-colors hover:text-orange-600"
            >
              <ArrowDownToLine size={13} />
              {t("reader.latest")}
            </button>
          )}
        </div>

        {/* Right panel: outline */}
        {hasQuestions && (
          <div className={`flex shrink-0 flex-col border-l border-stone-200 bg-white transition-all duration-200 ${panelOpen ? "w-60" : "w-8"}`}>
            <div className="flex items-center justify-between border-b border-stone-100 px-2 py-2.5">
              {panelOpen && (
                <p className="ml-1 text-[11px] font-semibold uppercase tracking-wide text-stone-400">
                  {t("reader.outline")}
                </p>
              )}
              <button
                onClick={() => setPanelOpen((v) => !v)}
                title={panelOpen ? t("conversationDetail.collapsePanel") : t("conversationDetail.expandPanel")}
                className="flex h-5 w-5 items-center justify-center rounded text-stone-300 hover:bg-stone-100 hover:text-stone-500 transition-colors"
              >
                {panelOpen ? <PanelRightClose size={13} /> : <PanelRight size={13} />}
              </button>
            </div>
            {panelOpen && <Outline turns={turns} activeTurn={activeTurn} onJump={jumpToTurn} />}
          </div>
        )}
      </div>

      {/* Selection toolbar */}
      {selection && (
        <div className="pointer-events-none fixed inset-x-0 bottom-8 flex justify-center z-50">
          <div className="pointer-events-auto flex items-center gap-2 rounded-full bg-stone-900/95 px-4 py-2.5 text-sm text-white shadow-2xl animate-fade-in backdrop-blur-sm">
            <span className="max-w-[240px] truncate text-stone-300 text-xs">{t("conversationDetail.textSelected")}</span>
            <div className="h-4 w-px bg-stone-700" />
            <button
              onClick={() => setFavoriteTarget(selection)}
              className="flex items-center gap-1.5 rounded-full bg-amber-500 px-3 py-1 text-xs font-medium hover:bg-amber-400 transition-colors"
            >
              <Star size={12} />
              {t("conversationDetail.saveSnippet")}
            </button>
            <button onClick={() => setSelection(null)} className="text-stone-500 hover:text-stone-300 transition-colors">
              ✕
            </button>
          </div>
        </div>
      )}

      {favoriteTarget && id && (
        <FavoriteModal
          conversationId={id}
          messageId={favoriteTarget.messageId}
          selectedText={favoriteTarget.text}
          onClose={() => setFavoriteTarget(null)}
          onSaved={() => {
            setFavoriteTarget(null);
            setSelection(null);
          }}
        />
      )}

      {deleteConfirmOpen && (
        <ConfirmDialog
          title={t("common.deleteConversationConfirmTitle")}
          message={t("common.deleteConversationConfirmMessage", { n: conv.message_count })}
          confirmLabel={t("common.delete")}
          cancelLabel={t("common.cancel")}
          busy={deleting}
          onConfirm={deleteConversation}
          onCancel={() => setDeleteConfirmOpen(false)}
        />
      )}

      {pathDialogOpen && conv.summary && (
        <PathConversationsDialog
          path={conv.summary}
          currentId={conv.id}
          onClose={() => setPathDialogOpen(false)}
        />
      )}

      {terminalSettingsOpen && (
        <TerminalSettings
          onClose={() => setTerminalSettingsOpen(false)}
          onSaved={loadResumeSettings}
        />
      )}
    </div>
  );
}
