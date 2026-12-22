import { API_BASE_URL } from "./api";

const ANNOUNCE_EVERY_MS = 5 * 60_000;

/**
 * The search machine sleeps while nobody is here. Opening a page wakes it; this
 * wakes it again when somebody returns to a page that stayed open, at the first
 * sign of them, so it is up before they finish typing.
 */
export function announceVisits(signal: AbortSignal): void {
  let announced = Date.now();
  const visit = () => {
    if (document.hidden || Date.now() - announced < ANNOUNCE_EVERY_MS) return;
    announced = Date.now();
    void fetch(`${API_BASE_URL}/api/visits`, { method: "POST" }).catch(() => undefined);
  };
  for (const sign of ["visibilitychange", "pointermove", "pointerdown", "keydown"])
    document.addEventListener(sign, visit, { signal, passive: true });
}
