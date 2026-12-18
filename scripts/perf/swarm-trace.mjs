// Measures what one pointer sweep over the home channel swarm costs the
// browser: elements restyled, layouts, paints and their durations. Runs each
// build in alternating order so drift on the runner hits both sides equally.
// Usage: node scripts/perf/swarm-trace.mjs before=http://127.0.0.1:4301 after=http://127.0.0.1:4302
import { chromium } from "playwright";
import { appendFileSync } from "node:fs";

const ROUNDS = Number(process.env.ROUNDS ?? 9);
const STEPS = Number(process.env.STEPS ?? 240);
const targets = process.argv.slice(2).map((arg) => {
  const [name, url] = arg.split("=");
  return { name, url };
});

const channels = Array.from({ length: 43 }, (_, index) => ({
  id: `example-${index}`,
  handle: `@example${index}`,
  name: `Example Creator ${index}`,
  channel_id: `UCexample${index}`,
  public_video_count: 20,
  indexed_video_count: 10,
  indexed_chunk_count: 50,
}));
const availability = {
  status: "ready",
  search_enabled: true,
  enforced: true,
  schedule_policy: "scheduled",
  schedule_phase: "open",
  time_zone: "America/Los_Angeles",
  daily_window: { opens: "12:00", closes: "00:00", label: "12:00 PM–12:00 AM Pacific Time" },
  next_transition_at: "2026-07-27T07:00:00.000Z",
};

const browser = await chromium.launch();

async function measure(target) {
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  await page.route("**/api/**", (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === "/api/availability") return route.fulfill({ json: availability });
    if (path === "/api/youtubers") return route.fulfill({ json: { channels } });
    if (path === "/api/health") return route.fulfill({ json: { ok: true } });
    if (path === "/api/index-status") return route.fulfill({ json: { handle: "", status: "idle" } });
    return route.fulfill({ status: 404, json: { error: "not mocked" } });
  });
  await page.goto(target.url);
  const swarm = page.getByLabel("Choose a YouTube channel");
  await swarm.getByRole("link").nth(42).waitFor();
  const finePointer = await page.evaluate(() => matchMedia("(pointer: fine)").matches);
  if (!finePointer) throw new Error("pointer: fine is false, the swarm handler would not run");
  await page.waitForTimeout(1000);
  const box = await swarm.boundingBox();
  const frame = () =>
    page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
  // Warm up once along the path so first-use costs do not land in the sample.
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await frame();

  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Performance.enable");
  const metric = async () =>
    Object.fromEntries((await cdp.send("Performance.getMetrics")).metrics.map((m) => [m.name, m.value]));
  await browser.startTracing(page, {
    categories: ["devtools.timeline", "disabled-by-default-devtools.timeline"],
  });
  const m0 = await metric();
  for (let step = 0; step < STEPS; step += 1) {
    const t = (step / STEPS) * Math.PI * 2;
    const x = box.x + box.width * (0.5 + 0.45 * Math.sin(3 * t));
    const y = box.y + box.height * (0.5 + 0.45 * Math.sin(2 * t + 0.4));
    await page.mouse.move(x, y);
    await frame();
  }
  const m1 = await metric();
  const trace = JSON.parse((await browser.stopTracing()).toString("utf8"));
  const events = trace.traceEvents ?? trace;
  let restyledElements = 0;
  let paints = 0;
  let paintMs = 0;
  let prePaintMs = 0;
  for (const event of events) {
    if (event.name === "UpdateLayoutTree") {
      restyledElements += event.args?.elementCount ?? event.args?.data?.elementCount ?? 0;
    } else if (event.name === "Paint" && event.ph === "X") {
      paints += 1;
      paintMs += (event.dur ?? 0) / 1000;
    } else if (event.name === "PrePaint" && event.ph === "X") {
      prePaintMs += (event.dur ?? 0) / 1000;
    }
  }
  await page.close();
  return {
    restyledElements,
    recalcs: m1.RecalcStyleCount - m0.RecalcStyleCount,
    recalcMs: (m1.RecalcStyleDuration - m0.RecalcStyleDuration) * 1000,
    layouts: m1.LayoutCount - m0.LayoutCount,
    layoutMs: (m1.LayoutDuration - m0.LayoutDuration) * 1000,
    paints,
    paintMs,
    prePaintMs,
    scriptMs: (m1.ScriptDuration - m0.ScriptDuration) * 1000,
    taskMs: (m1.TaskDuration - m0.TaskDuration) * 1000,
  };
}

const samples = Object.fromEntries(targets.map((t) => [t.name, []]));
for (let round = 0; round < ROUNDS; round += 1) {
  const order = round % 2 === 0 ? targets : [...targets].reverse();
  for (const target of order) samples[target.name].push(await measure(target));
}
await browser.close();

const median = (values) => {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)];
};
const keys = Object.keys(samples[targets[0].name][0]);
const rows = keys.map((key) => {
  const cells = targets.map((t) => median(samples[t.name].map((s) => s[key])));
  const ratio = cells[0] === 0 ? "" : (cells[cells.length - 1] / cells[0]).toFixed(3);
  return `| ${key} | ${cells.map((c) => (Number.isInteger(c) ? c : c.toFixed(2))).join(" | ")} | ${ratio} |`;
});
const table = [
  `Medians of ${ROUNDS} rounds, ${STEPS} pointer frames each, 43 channels, 1280x800.`,
  "",
  `| metric | ${targets.map((t) => t.name).join(" | ")} | ratio |`,
  `|---|${targets.map(() => "---|").join("")}---|`,
  ...rows,
].join("\n");
console.log(table);
console.log(JSON.stringify(samples));
if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${table}\n`);
