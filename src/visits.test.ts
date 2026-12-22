import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { announceVisits } from "./visits";

let page: AbortController;

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new Error("offline")));
  page = new AbortController();
  announceVisits(page.signal);
});

afterEach(() => {
  page.abort();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const move = () => document.dispatchEvent(new Event("pointermove"));

test("announces a return once per five minutes, starting from the page load", () => {
  move();
  expect(fetch).not.toHaveBeenCalled();
  vi.advanceTimersByTime(5 * 60_000);
  move();
  move();
  expect(fetch).toHaveBeenCalledExactlyOnceWith("/api/visits", { method: "POST" });
  vi.advanceTimersByTime(5 * 60_000);
  document.dispatchEvent(new Event("keydown"));
  expect(fetch).toHaveBeenCalledTimes(2);
});

test("says nothing while hidden or after the page is gone", () => {
  vi.advanceTimersByTime(5 * 60_000);
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
  document.dispatchEvent(new Event("visibilitychange"));
  hidden.mockRestore();
  page.abort();
  move();
  expect(fetch).not.toHaveBeenCalled();
});
