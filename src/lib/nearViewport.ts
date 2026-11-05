import { useEffect, useState, type RefObject } from "react";

// One IntersectionObserver per scroll container, shared by every message in
// it — a long agent session can have thousands of bubbles, and one observer
// each would be wasteful.
const observers = new WeakMap<Element, IntersectionObserver>();
const callbacks = new WeakMap<Element, () => void>();

// The observer's root must be the actual scroll container: with the implicit
// (window) root, rootMargin doesn't extend past an inner overflow:auto clip,
// so nothing would be pre-rendered ahead of the scroll position.
function scrollParent(el: Element): Element | null {
  for (let p = el.parentElement; p; p = p.parentElement) {
    const oy = getComputedStyle(p).overflowY;
    if (oy === "auto" || oy === "scroll") return p;
  }
  return null;
}

/** True once `ref`'s element has come within ~1200px of its scroll
 * container's visible area (or `force` is set). Latches — never flips back —
 * so content rendered once stays rendered. */
export function useNearViewport(ref: RefObject<Element | null>, force = false): boolean {
  const [near, setNear] = useState(false);

  useEffect(() => {
    if (near) return;
    const el = ref.current;
    if (!el) return;
    const root = scrollParent(el);
    const key = root ?? document.documentElement;
    let io = observers.get(key);
    if (!io) {
      io = new IntersectionObserver(
        (entries) => {
          for (const e of entries) if (e.isIntersecting) callbacks.get(e.target)?.();
        },
        { root, rootMargin: "1200px 0px" },
      );
      observers.set(key, io);
    }
    callbacks.set(el, () => setNear(true));
    io.observe(el);
    return () => {
      io.unobserve(el);
      callbacks.delete(el);
    };
  }, [near, ref]);

  return near || force;
}
