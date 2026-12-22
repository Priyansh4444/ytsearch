import { env, evictDurableObject } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const READER = env.FLY_RAW_SEARCH_MACHINE_ID;
const MINUTE = 60_000;

/** The parts of Fly the lease depends on, with the documented order of states. */
class FakeFly {
  state = "started";
  otherReader = "stopped";
  indexer = "stopped";
  health: Record<string, unknown> | undefined = { ok: true, idle_seconds: 3_600 };
  startFails = false;
  suspendFails = false;
  readonly calls: string[] = [];
  /** Resolves the current step of a suspend; suspends finish at once by default. */
  finishSuspend?: () => void;
  holdSuspends = false;
  /** While set, health checks wait for it. */
  healthGate?: Promise<void>;
  healthChecks = 0;

  readonly fetch = async (input: RequestInfo | URL): Promise<Response> => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.pathname === "/health") {
      this.healthChecks += 1;
      await this.healthGate;
      return this.health && this.state === "started"
        ? Response.json(this.health)
        : new Response(null, { status: 503 });
    }
    if (url.pathname === `/v1/apps/${env.FLY_APP_NAME}/machines`)
      return Response.json([{ id: "indexer", state: this.indexer }]);
    if (url.pathname.endsWith("/machines"))
      return Response.json([
        { id: "other-reader", state: this.otherReader },
        { id: READER, state: this.state },
      ]);
    const action = url.pathname.split(`/machines/${READER}/`)[1] ?? "";
    if (action === "wait") return this.wait(url.searchParams.get("state") ?? "");
    this.calls.push(action);
    return action === "suspend" ? this.suspend() : this.start();
  };

  private suspend(): Response {
    if (this.suspendFails || this.state !== "started") return new Response(null, { status: 412 });
    this.state = "suspending";
    if (this.holdSuspends) this.finishSuspend = () => (this.state = "suspended");
    else this.state = "suspended";
    return Response.json({ ok: true });
  }

  private start(): Response {
    if (this.startFails || !["suspended", "stopped"].includes(this.state))
      return new Response(null, { status: 412 });
    this.state = "starting";
    setTimeout(() => (this.state = "started"), 10);
    return Response.json({ previous_state: "suspended" });
  }

  private async wait(state: string): Promise<Response> {
    for (let polls = 0; polls < 200; polls += 1) {
      if (this.state === state) return Response.json({ ok: true });
      if (this.startFails) break;
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    return new Response(null, { status: 408 });
  }
}

let fly: FakeFly;
let lease: ReturnType<typeof env.READER_LEASE.getByName>;

beforeEach(() => {
  fly = new FakeFly();
  lease = env.READER_LEASE.getByName(crypto.randomUUID());
  vi.useFakeTimers({ toFake: ["Date"], now: new Date("2026-12-22T20:00:00Z") });
  vi.stubGlobal("fetch", fly.fetch);
  vi.spyOn(console, "log").mockImplementation(() => undefined);
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const pass = (ms: number) => vi.setSystemTime(Date.now() + ms);

async function putToSleep(): Promise<void> {
  await lease.settle();
  expect(fly.state).toBe("suspended");
  fly.calls.length = 0;
}

describe("waking", () => {
  test("visitors who arrive together share one start, and later ones need none", async () => {
    await putToSleep();
    await Promise.all([lease.wake(), lease.wake(), lease.wake()]);
    expect(fly.state).toBe("started");
    await lease.wake();
    expect(fly.calls).toEqual(["start"]);
  });

  test("a visitor who arrives during a suspend gets a running reader", async () => {
    fly.holdSuspends = true;
    const settled = lease.settle();
    await vi.waitFor(() => expect(fly.state).toBe("suspending"));
    const woken = lease.wake();
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(fly.calls).toEqual(["suspend"]);
    fly.finishSuspend?.();
    await Promise.all([settled, woken]);
    expect(fly.state).toBe("started");
  });

  test("a restart of the object does not forget that the reader sleeps", async () => {
    await putToSleep();
    await evictDurableObject(lease);
    await lease.wake();
    expect(fly.state).toBe("started");
  });

  test("a refused suspend costs the next visitor nothing", async () => {
    fly.suspendFails = true;
    await lease.settle();
    await lease.wake();
    expect(fly.state).toBe("started");
    expect(await lease.resting()).toBe(true);
  });
});

describe("suspending", () => {
  test("waits until ten minutes after the last visit", async () => {
    await lease.wake();
    pass(10 * MINUTE - 1);
    await lease.settle();
    expect(fly.state).toBe("started");
    pass(1);
    await lease.settle();
    expect(fly.state).toBe("suspended");
  });

  test.each<[string, (fly: FakeFly) => void]>([
    ["the indexer runs", (fake) => (fake.indexer = "started")],
    ["the indexer is starting", (fake) => (fake.indexer = "starting")],
    ["a release runs a second reader", (fake) => (fake.otherReader = "started")],
    ["the reader works", (fake) => (fake.health = { ok: true, idle_seconds: 5 })],
    ["the reader cannot say whether it works", (fake) => (fake.health = { ok: true })],
    ["the reader is still warming up", (fake) => (fake.health = undefined)],
  ])("never happens while %s", async (_name, arrange) => {
    arrange(fly);
    await lease.settle();
    expect(fly.calls).toEqual([]);
  });

  test("is called off by a visitor who arrives during the last check", async () => {
    const { promise, resolve: answer } = Promise.withResolvers<void>();
    fly.healthGate = promise;
    const settled = lease.settle();
    await vi.waitFor(() => expect(fly.healthChecks).toBe(1));
    await lease.wake();
    answer();
    await settled;
    expect(fly.calls).toEqual([]);
  });
});

describe("repair", () => {
  test("a stopped reader starts before anybody asks for it", async () => {
    fly.state = "stopped";
    await lease.settle();
    expect(fly.state).toBe("started");
  });

  test("a reader suspended by hand wakes for a recent visitor and sleeps on for nobody", async () => {
    fly.state = "suspended";
    await lease.settle();
    expect(fly.calls).toEqual([]);
    await lease.wake();
    fly.state = "suspended";
    await lease.settle();
    expect(fly.state).toBe("started");
  });

  test("a changing reader is left alone", async () => {
    fly.state = "replacing";
    await lease.settle();
    expect(fly.calls).toEqual([]);
  });
});

test("a reader is called ready while asleep and just after, but not when it will not start", async () => {
  expect(await lease.resting()).toBe(false);
  await putToSleep();
  expect(await lease.resting()).toBe(true);
  await lease.wake();
  expect(await lease.resting()).toBe(true);
  pass(20_000);
  expect(await lease.resting()).toBe(false);

  pass(10 * MINUTE);
  await putToSleep();
  fly.startFails = true;
  const wake = async () => lease.wake();
  const failed = expect(wake()).rejects.toThrow("Fly machine wait failed with HTTP 408");
  await vi.waitFor(() => expect(fly.calls).toEqual(["start"]));
  pass(61_000);
  await failed;
  expect(await lease.resting()).toBe(false);
  fly.startFails = false;
  await lease.wake();
  expect(await lease.resting()).toBe(true);
});

// Any order of visits, cron ticks, crashes, hand-made changes and indexer runs
// must leave a visitor with a running reader and never freeze work.
test.each(Array.from({ length: 40 }, (_, seed) => seed + 1))("random history %i", async (seed) => {
  let random = seed;
  const pick = (choices: number) => {
    random = (random * 48_271) % 2_147_483_647;
    return random % choices;
  };
  let lastVisit = -Infinity;
  for (let step = 0; step < 40; step += 1) {
    const suspends = fly.calls.filter((call) => call === "suspend").length;
    const visits = [];
    switch (pick(8)) {
      case 0:
      case 1:
        visits.push(lease.wake());
        break;
      case 2:
        visits.push(lease.settle(), lease.wake(), lease.settle());
        break;
      case 3:
        await lease.resting(); // Only a running object can be evicted.
        await evictDurableObject(lease);
        break;
      case 4:
        fly.state = ["suspended", "stopped", "started"][pick(3)] ?? "started";
        break;
      case 5:
        fly.indexer = fly.indexer === "stopped" ? "started" : "stopped";
        break;
      default:
        pass(pick(15) * MINUTE);
        await lease.settle();
    }
    if (visits.length > 0) {
      await Promise.all(visits);
      lastVisit = Date.now();
      // The Worker settles the lease whenever a search finds no reader.
      if (fly.state !== "started") await lease.settle();
      expect(fly.state).toBe("started");
    }
    const suspended = fly.calls.filter((call) => call === "suspend").length > suspends;
    if (suspended) {
      expect(fly.indexer).toBe("stopped");
      if (visits.length === 0) expect(Date.now() - lastVisit).toBeGreaterThanOrEqual(10 * MINUTE);
    }
  }
});
