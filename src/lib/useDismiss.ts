import { useEffect, useRef, type MouseEvent } from "react";

// Every modal closes the same three ways — its close button, a click on the
// backdrop, Escape — through this hook.
//
// Escape goes only to the topmost open modal (the most recently mounted), so a
// confirm dialog over a settings dialog closes on its own instead of taking
// its parent with it. A modal that can't close right now (an import running)
// still swallows the key rather than letting the one beneath close.

type Entry = { fire: () => void };
const stack: Entry[] = [];

function onKeyDown(e: KeyboardEvent) {
  // A dropdown that closed itself on this key calls preventDefault; an IME
  // uses Escape to cancel the candidate being composed.
  if (e.key !== "Escape" || e.defaultPrevented || e.isComposing) return;
  const top = stack[stack.length - 1];
  if (!top) return;
  e.preventDefault();
  top.fire();
}

/** Spread the returned props onto the backdrop element. `enabled: false`
 * keeps the modal open (mirror whatever hides its close button). */
export function useDismiss(onClose: () => void, enabled = true) {
  const latest = useRef({ onClose, enabled });
  latest.current = { onClose, enabled };

  useEffect(() => {
    const entry: Entry = {
      fire: () => {
        if (latest.current.enabled) latest.current.onClose();
      },
    };
    stack.push(entry);
    if (stack.length === 1) window.addEventListener("keydown", onKeyDown);
    return () => {
      const i = stack.indexOf(entry);
      if (i >= 0) stack.splice(i, 1);
      if (stack.length === 0) window.removeEventListener("keydown", onKeyDown);
    };
  }, []);

  // Only a press that starts *and* ends on the backdrop counts, so dragging a
  // text selection out of the dialog doesn't close it.
  const pressedBackdrop = useRef(false);
  return {
    onMouseDown: (e: MouseEvent) => {
      pressedBackdrop.current = e.target === e.currentTarget;
    },
    onClick: (e: MouseEvent) => {
      if (pressedBackdrop.current && e.target === e.currentTarget && latest.current.enabled) latest.current.onClose();
      pressedBackdrop.current = false;
    },
  };
}
