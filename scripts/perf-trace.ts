/* oxlint-disable no-console -- a CLI whose output is its result. */
// Measures what browser interactions cost: elements restyled, style recalc,
// layout, paint and main-thread time, from Chromium's own tracing and
// Performance.getMetrics. Compares two or more builds served at URLs, running
// them in alternating order so drift on the machine hits every side equally.
//
//   bun scripts/perf-trace.ts before=http://127.0.0.1:4301 after=http://127.0.0.1:4302
//
// Options (environment): SCENARIOS=swarm,results  ROUNDS=9  STEPS=240
// PLAYWRIGHT_CHROMIUM_PATH picks a Chromium binary, as in playwright.config.ts.
// scripts/perf-trace.sh builds a base ref and the working tree and runs this.
import { appendFileSync } from "node:fs";
import { chromium, type Page } from "playwright";
import type { SearchAvailability, SearchResponse } from "../src/types";

type Target = { name: string; url: string };
type Sample = Record<string, number>;
type Scenario = {
  description: string;
  path: string;
  /** Waits for the page to settle, then returns the interaction to measure. */
  prepare: (page: Page) => Promise<() => Promise<void>>;
};

const ROUNDS = Number(process.env.ROUNDS ?? 9);
const STEPS = Number(process.env.STEPS ?? 240);

const channels = Array.from({ length: 43 }, (_, index) => ({
  id: `example-${index}`,
  handle: `@example${index}`,
  name: `Example Creator ${index}`,
  channel_id: `UCexample${index}`,
  public_video_count: 20,
  indexed_video_count: 10,
  indexed_chunk_count: 50,
}));

const availability: SearchAvailability = {
  status: "ready",
  search_enabled: true,
  enforced: true,
  schedule_policy: "scheduled",
  schedule_phase: "open",
  time_zone: "America/Los_Angeles",
  daily_window: { opens: "12:00", closes: "00:00", label: "12:00 PM–12:00 AM Pacific Time" },
  next_transition_at: "2026-07-27T07:00:00.000Z",
};

function searchResponse(query: string): SearchResponse {
  const videos = Array.from({ length: 12 }, (_, video) => {
    const hits = Array.from({ length: 5 }, (_, hit) => ({
      id: `moment-${video}-${hit}`,
      video_id: `video${video}`,
      title: `Reliable Rust testing, part ${video + 1}`,
      text: `A practical approach to Rust testing, with property tests and fixtures (${hit + 1}).`,
      match_kind: "transcript",
      youtuber_handle: "@example0",
      youtuber_name: "Example Creator 0",
      content_kind: "video",
      t_start_ms: (hit + 1) * 12_000,
      timestamp: `0:${String((hit + 1) * 12).padStart(2, "0")}`,
      youtube_url: `https://www.youtube.com/watch?v=video${video}&t=${(hit + 1) * 12}s`,
      embed_url: "about:blank",
    }));
    return {
      video_id: `video${video}`,
      title: `Reliable Rust testing, part ${video + 1}`,
      youtuber_handle: "@example0",
      youtuber_name: "Example Creator 0",
      content_kind: "video",
      match_count: hits.length,
      youtube_url: `https://www.youtube.com/watch?v=video${video}&t=12s`,
      embed_url: "about:blank",
      best_timestamp: "0:12",
      hits,
    };
  });
  return {
    query,
    total_moments: 60,
    total_videos: 12,
    totals_approximate: false,
    total_found: 60,
    out_of: 60,
    time_to_first_result_ms: 8,
    page: 1,
    per_page: 12,
    sort: "relevance",
    mode: "lexical",
    has_next_page: false,
    videos,
  } as SearchResponse;
}

const nextFrame = (page: Page) =>
  page.evaluate(
    () =>
      new Promise<void>((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(() => resolve())),
      ),
  );

const scenarios: Record<string, Scenario> = {
  swarm: {
    description: `pointer sweep over the home channel swarm, ${STEPS} frames, 43 channels`,
    path: "/",
    async prepare(page) {
      const swarm = page.getByLabel("Choose a YouTube channel");
      await swarm.getByRole("link").nth(42).waitFor();
      if (!(await page.evaluate(() => matchMedia("(pointer: fine)").matches))) {
        throw new Error("pointer: fine is false, so the swarm handler would not run");
      }
      await page.waitForTimeout(1000);
      const box = await swarm.boundingBox();
      if (!box) throw new Error("swarm has no box");
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await nextFrame(page);
      return async () => {
        for (let step = 0; step < STEPS; step += 1) {
          const t = (step / STEPS) * Math.PI * 2;
          await page.mouse.move(
            box.x + box.width * (0.5 + 0.45 * Math.sin(3 * t)),
            box.y + box.height * (0.5 + 0.45 * Math.sin(2 * t + 0.4)),
          );
          await nextFrame(page);
        }
      };
    },
  },
  results: {
    description: `scroll through 12 results with 5 moments each, ${STEPS} frames`,
    path: "/?q=rust+testing",
    async prepare(page) {
      await page.getByText("Reliable Rust testing, part 12").first().waitFor();
      await page.waitForTimeout(1000);
      await page.mouse.move(640, 400);
      return async () => {
        for (let step = 0; step < STEPS; step += 1) {
          // Down for the first half, back up for the second.
          await page.mouse.wheel(0, step < STEPS / 2 ? 60 : -60);
          await nextFrame(page);
        }
      };
    },
  },
};

const selected = (process.env.SCENARIOS ?? Object.keys(scenarios).join(",")).split(",");
const targets: Target[] = process.argv.slice(2).map((argument) => {
  const [name, url] = argument.split("=");
  if (!name || !url) throw new Error(`expected name=url, got ${argument}`);
  return { name, url: url.replace(/\/$/, "") };
});
if (targets.length === 0)
  throw new Error("usage: bun scripts/perf-trace.ts name=url [name=url ...]");
for (const name of selected) if (!scenarios[name]) throw new Error(`unknown scenario: ${name}`);

const executablePath = process.env.PLAYWRIGHT_CHROMIUM_PATH;
const browser = await chromium.launch(executablePath ? { executablePath } : {});

async function measure(target: Target, scenario: Scenario): Promise<Sample> {
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  await page.route("**/api/**", (route) => {
    const url = new URL(route.request().url());
    if (url.pathname === "/api/availability") return route.fulfill({ json: availability });
    if (url.pathname === "/api/youtubers") return route.fulfill({ json: { channels } });
    if (url.pathname === "/api/health") return route.fulfill({ json: { ok: true } });
    if (url.pathname === "/api/index-status") {
      return route.fulfill({ json: { handle: "", status: "idle" } });
    }
    if (url.pathname === "/api/search") {
      return route.fulfill({ json: searchResponse(url.searchParams.get("q") ?? "") });
    }
    return route.fulfill({ status: 404, json: { error: "not mocked" } });
  });
  await page.goto(target.url + scenario.path);
  const interact = await scenario.prepare(page);

  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Performance.enable");
  const metrics = async () =>
    Object.fromEntries(
      (await cdp.send("Performance.getMetrics")).metrics.map((m) => [m.name, m.value]),
    ) as Record<string, number>;
  await browser.startTracing(page, {
    categories: ["devtools.timeline", "disabled-by-default-devtools.timeline"],
  });
  const before = await metrics();
  await interact();
  const after = await metrics();
  const trace = JSON.parse((await browser.stopTracing()).toString("utf8")) as
    | { traceEvents: TraceEvent[] }
    | TraceEvent[];
  await page.close();

  let restyledElements = 0;
  let paints = 0;
  let paintMs = 0;
  let prePaintMs = 0;
  for (const event of Array.isArray(trace) ? trace : trace.traceEvents) {
    if (event.name === "UpdateLayoutTree") {
      restyledElements += event.args?.elementCount ?? event.args?.data?.elementCount ?? 0;
    } else if (event.name === "Paint" && event.ph === "X") {
      paints += 1;
      paintMs += (event.dur ?? 0) / 1000;
    } else if (event.name === "PrePaint" && event.ph === "X") {
      prePaintMs += (event.dur ?? 0) / 1000;
    }
  }
  const delta = (name: string) => (after[name] ?? 0) - (before[name] ?? 0);
  return {
    "elements restyled": restyledElements,
    "style recalcs": delta("RecalcStyleCount"),
    "style recalc ms": delta("RecalcStyleDuration") * 1000,
    layouts: delta("LayoutCount"),
    "layout ms": delta("LayoutDuration") * 1000,
    paints,
    "paint ms": paintMs,
    "pre-paint ms": prePaintMs,
    "script ms": delta("ScriptDuration") * 1000,
    "main thread ms": delta("TaskDuration") * 1000,
  };
}

type TraceEvent = {
  name: string;
  ph?: string;
  dur?: number;
  args?: { elementCount?: number; data?: { elementCount?: number } };
};

const median = (values: number[]) => {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)] ?? 0;
};
const format = (value: number) =>
  Number.isInteger(value) ? value.toLocaleString("en-US") : value.toFixed(1);

const report: string[] = [];
const raw: Record<string, Record<string, Sample[]>> = {};
for (const name of selected) {
  const scenario = scenarios[name]!;
  const samples: Record<string, Sample[]> = Object.fromEntries(targets.map((t) => [t.name, []]));
  for (let round = 0; round < ROUNDS; round += 1) {
    const order = round % 2 === 0 ? targets : [...targets].reverse();
    for (const target of order) samples[target.name]!.push(await measure(target, scenario));
  }
  raw[name] = samples;
  const first = samples[targets[0]!.name]!;
  const last = samples[targets[targets.length - 1]!.name]!;
  report.push(
    `### ${name}: ${scenario.description}`,
    "",
    `Medians of ${ROUNDS} rounds at 1280x800.`,
    "",
    `| metric | ${targets.map((t) => t.name).join(" | ")} | change |`,
    `|---|${targets.map(() => "---|").join("")}---|`,
  );
  for (const metric of Object.keys(first[0]!)) {
    const cells = targets.map((t) => median(samples[t.name]!.map((s) => s[metric] ?? 0)));
    const base = median(first.map((s) => s[metric] ?? 0));
    const head = median(last.map((s) => s[metric] ?? 0));
    const change =
      base === 0 ? (head === 0 ? "0%" : "new") : `${(((head - base) / base) * 100).toFixed(0)}%`;
    report.push(`| ${metric} | ${cells.map(format).join(" | ")} | ${change} |`);
  }
  report.push("");
}
await browser.close();

const markdown = report.join("\n");
console.log(markdown);
if (process.env.PERF_TRACE_JSON) console.log(JSON.stringify(raw));
if (process.env.GITHUB_STEP_SUMMARY)
  appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${markdown}\n`);
