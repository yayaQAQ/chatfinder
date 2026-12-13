import { memo, useEffect, useRef } from "react";
import { CircleX } from "lucide-react";
import type { Turn } from "../../lib/turns";
import { useI18n } from "../../lib/i18n";

export function stripForPreview(text: string, imagePlaceholder: string): string {
  return text
    .replace(/!\[.*?\]\(<data:image\/[^>]*>\)/g, imagePlaceholder)
    .replace(/!\[.*?\]\(data:image\/[^)]*\)/g, imagePlaceholder)
    .replace(/!\[.*?\]\(.*?\)/g, imagePlaceholder)
    .replace(/\[(.+?)\]\(.*?\)/g, "$1")
    .replace(/```[\s\S]*?```/g, "")
    .replace(/`(.+?)`/g, "$1")
    .replace(/^#{1,6}\s+/gm, "")
    .replace(/[*_~]/g, "")
    .replace(/<\/?pasted_content[^>]*>/g, "")
    .replace(/\n+/g, " ")
    .trim();
}

/** One entry per turn: what was asked, the start of the answer, and how much
 * work happened in between. The turn being read is highlighted. */
export const Outline = memo(function Outline({
  turns,
  activeTurn,
  onJump,
}: {
  turns: Turn[];
  activeTurn: number;
  onJump: (turn: number) => void;
}) {
  const { t } = useI18n();
  const img = t("conversationDetail.imagePlaceholder");
  const listRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    listRef.current
      ?.querySelector(`[data-turn="${activeTurn}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [activeTurn]);

  let n = 0;
  return (
    <div ref={listRef} className="flex-1 overflow-y-auto py-1">
      {turns.map((turn) => {
        if (!turn.question) return null;
        n++;
        const reply = turn.entries.find((e) => e.kind === "reply");
        const steps = turn.entries.filter((e) => e.kind === "step").length;
        const active = turn.index === activeTurn;
        return (
          <button
            key={turn.index}
            data-turn={turn.index}
            onClick={() => onJump(turn.index)}
            className={`flex w-full flex-col gap-0.5 border-l-2 px-3 py-2 text-left transition-colors hover:bg-stone-50 ${
              active ? "border-orange-400 bg-amber-50/70" : "border-transparent"
            }`}
          >
            <span className="flex items-center gap-1.5 font-mono text-[10px] text-stone-300">
              #{n}
              {steps > 0 && <span className="text-stone-400">· {t("reader.steps", { n: steps })}</span>}
              {turn.stats.failures > 0 && <CircleX size={10} className="text-rose-400" />}
            </span>
            <span className="line-clamp-3 text-[11px] leading-relaxed text-stone-700">
              {stripForPreview(turn.question.text, img) || img}
            </span>
            {reply?.kind === "reply" && (
              <span className="line-clamp-2 text-[10.5px] leading-relaxed text-stone-400">
                ↳ {stripForPreview(reply.msg.text, img)}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
});
