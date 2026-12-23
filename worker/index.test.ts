import { createExecutionContext, waitOnExecutionContext } from "cloudflare:test";
import { afterEach, describe, expect, test, vi } from "vitest";
import worker from "./index";
import { shouldWakeIndexer } from "./wake-policy";

const TEST_RAW_MACHINE_ID = "11111111111111";
const TEST_RETIRED_RAW_MACHINE_ID = "22222222222222";

const EDGE_CACHED_PATHS = ["/api/search?q=rust", "/api/availability", "/api/index-status"];

afterEach(async () => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  for (const path of EDGE_CACHED_PATHS) {
    await caches.default.delete(new Request(`https://search.pronsh.dev${path}`));
  }
});

// Runs the Worker with a real execution context and waits for its
// `waitUntil` work, such as edge-cache writes, before returning.
async function fetchWorker(request: Request, env: Env): Promise<Response> {
  const ctx = createExecutionContext();
  const response = await worker.fetch(request, env, ctx);
  await waitOnExecutionContext(ctx);
  return response;
}

describe("index request approval wake gate", () => {
  test("does not wake the indexer for a new public request", () => {
    expect(shouldWakeIndexer("POST", "/api/index-requests", true)).toBe(false);
  });

  test("wakes the indexer after an approved request", () => {
    expect(shouldWakeIndexer("POST", "/api/index-requests/request-1/approve", true)).toBe(true);
  });

  test("does not wake the indexer when approval fails upstream", () => {
    expect(shouldWakeIndexer("POST", "/api/index-requests/request-1/approve", false)).toBe(false);
  });
});

describe("dashboard approval password", () => {
  const secrets = {
    DASHBOARD_APPROVAL_PASSKEY: "dashboard-test-password",
    DASHBOARD_QUEUE_TOKEN: "canonical-queue-token",
  };
  const dashboardRequest = (
    path = "/api/dashboard/index-requests",
    method = "GET",
    password = secrets.DASHBOARD_APPROVAL_PASSKEY,
  ) =>
    new Request(`https://search.pronsh.dev${path}`, {
      method,
      headers: { Authorization: `Bearer ${password}`, "x-index-queue-token": "untrusted-token" },
    });

  test("maps authenticated listing to queue service using only the server credential", async () => {
    const fetchMock = vi.fn().mockResolvedValue(Response.json({ requests: [] }));
    vi.stubGlobal("fetch", fetchMock);
    const response = await fetchWorker(
      dashboardRequest(),
      testEnv({ ...secrets, INDEX_QUEUE_API_BASE_URL: "https://queue.example.test" }),
    );
    expect(response.status).toBe(200);
    expect(response.headers.get("Cache-Control")).toBe("no-store");
    const upstream = fetchMock.mock.calls[0]?.[0] as Request;
    expect(upstream.url).toBe(
      "https://queue.example.test/api/index-requests?limit=1000&view=pending",
    );
    expect(upstream.headers.get("Authorization")).toBe("Bearer canonical-queue-token");
    expect(upstream.headers.has("x-index-queue-token")).toBe(false);
    expect([...upstream.headers.values()].join(" ")).not.toContain(
      secrets.DASHBOARD_APPROVAL_PASSKEY,
    );
  });

  test("versioned dashboard listing uses the same authenticated queue route", async () => {
    const fetchMock = vi.fn().mockResolvedValue(Response.json({ requests: [] }));
    vi.stubGlobal("fetch", fetchMock);
    const response = await fetchWorker(
      dashboardRequest("/api/v1/dashboard/index-requests?view=all&limit=1"),
      testEnv({ ...secrets, INDEX_QUEUE_API_BASE_URL: "https://queue.example.test" }),
    );
    expect(response.status).toBe(200);
    const upstream = fetchMock.mock.calls[0]?.[0] as Request;
    expect(upstream.url).toBe(
      "https://queue.example.test/api/index-requests?limit=1000&view=pending",
    );
    expect(upstream.headers.get("Authorization")).toBe("Bearer canonical-queue-token");
  });

  test("invalid credentials never reach upstream", async () => {
    vi.stubGlobal("fetch", vi.fn());
    const response = await fetchWorker(
      dashboardRequest(undefined, "GET", "wrong"),
      testEnv(secrets),
    );
    expect(response.status).toBe(401);
    expect(fetch).not.toHaveBeenCalled();
  });

  test("fails closed when either server secret is absent", async () => {
    vi.stubGlobal("fetch", vi.fn());
    for (const configured of [
      {},
      { DASHBOARD_APPROVAL_PASSKEY: secrets.DASHBOARD_APPROVAL_PASSKEY },
      { DASHBOARD_QUEUE_TOKEN: secrets.DASHBOARD_QUEUE_TOKEN },
    ]) {
      expect((await fetchWorker(dashboardRequest(), testEnv(configured))).status).toBe(503);
    }
    expect(fetch).not.toHaveBeenCalled();
  });

  test("rejects all mutations beyond approval and wrong methods", async () => {
    vi.stubGlobal("fetch", vi.fn());
    for (const [path, method, status] of [
      ["/api/dashboard/index-requests", "POST", 405],
      ["/api/dashboard/index-requests/id/approve", "DELETE", 405],
      ["/api/dashboard/index-requests/id/reject", "POST", 404],
      ["/api/dashboard/index-requests/id/status", "PATCH", 404],
      ["/api/dashboard/index-requests/id", "DELETE", 404],
      ["/api/dashboard/index-activity", "POST", 404],
    ] as const) {
      expect((await fetchWorker(dashboardRequest(path, method), testEnv(secrets))).status).toBe(
        status,
      );
    }
    expect(fetch).not.toHaveBeenCalled();
  });

  test("maps approval and wakes the indexer only after upstream success", async () => {
    const send = vi.fn().mockResolvedValue(undefined);
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json({ request: { status: "queued" } }))
      .mockResolvedValueOnce(Response.json({ error: "failed" }, { status: 500 }));
    vi.stubGlobal("fetch", fetchMock);
    const env = testEnv({ ...secrets, INDEX_WAKE_QUEUE: { send } });
    const first = await fetchWorker(
      dashboardRequest("/api/dashboard/index-requests/request-1/approve", "POST"),
      env,
    );
    const second = await fetchWorker(
      dashboardRequest("/api/dashboard/index-requests/request-2/approve", "POST"),
      env,
    );
    expect(first.status).toBe(200);
    expect(second.status).toBe(500);
    expect((fetchMock.mock.calls[0]?.[0] as Request | undefined)?.url).toContain(
      "/api/index-requests/request-1/approve",
    );
    expect(send).toHaveBeenCalledExactlyOnceWith({ reason: "index-request" });
  });
});

describe("scheduled repair wake", () => {
  test("puts a durable wake on the queue with schedule context in logs", async () => {
    const send = vi.fn().mockResolvedValue(undefined);
    const log = vi.spyOn(console, "log").mockImplementation(() => undefined);
    const scheduledTime = Date.UTC(2026, 6, 22, 6, 17);

    await worker.scheduled(
      {
        cron: "17 * * * *",
        scheduledTime,
        noRetry: vi.fn(),
      },
      testEnv({ INDEX_WAKE_QUEUE: { send } }),
    );

    expect(send).toHaveBeenCalledOnce();
    expect(send).toHaveBeenCalledWith({ reason: "scheduled-repair" });
    expect(log).toHaveBeenCalledWith(
      JSON.stringify({
        event: "indexer_repair_wake_enqueued",
        cron: "17 * * * *",
        scheduled_time: scheduledTime,
      }),
    );
    log.mockRestore();
  });
});

describe("edge cache", () => {
  const searchRequest = () => new Request("https://search.pronsh.dev/api/search?q=rust");

  test("serves a repeated search from the edge and marks it cached", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const fetchMock = vi
      .fn()
      .mockImplementation(async () => Response.json({ query: "rust", time_to_first_result_ms: 8 }));
    vi.stubGlobal("fetch", fetchMock);

    const first = await fetchWorker(searchRequest(), testEnv());
    expect(await first.json()).not.toHaveProperty("edge_cached");
    const second = await fetchWorker(searchRequest(), testEnv());

    expect(fetchMock).toHaveBeenCalledOnce();
    expect(await second.json()).toMatchObject({ query: "rust", edge_cached: true });
    expect(second.headers.get("Cache-Control")).toBe("no-store");
  });

  test("a hybrid search answered lexically is not stored, so hybrid returns when it can", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const answers = ["lexical", "hybrid", "hybrid"];
    const fetchMock = vi
      .fn()
      .mockImplementation(async () => Response.json({ query: "rust", mode: answers.shift() }));
    vi.stubGlobal("fetch", fetchMock);
    const hybridRequest = () =>
      new Request("https://search.pronsh.dev/api/search?q=rust&mode=hybrid");

    const fallback = await fetchWorker(hybridRequest(), testEnv());
    expect(await fallback.json()).toMatchObject({ mode: "lexical" });
    const recovered = await fetchWorker(hybridRequest(), testEnv());
    expect(await recovered.json()).toEqual({ query: "rust", mode: "hybrid" });
    const cached = await fetchWorker(hybridRequest(), testEnv());
    expect(await cached.json()).toMatchObject({ mode: "hybrid", edge_cached: true });

    expect(fetchMock).toHaveBeenCalledTimes(2);
    await caches.default.delete(hybridRequest());
  });

  test("never caches a failed search", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const fetchMock = vi
      .fn()
      .mockImplementation(async () => Response.json({ error: "busy" }, { status: 503 }));
    vi.stubGlobal("fetch", fetchMock);

    await fetchWorker(searchRequest(), testEnv());
    const second = await fetchWorker(searchRequest(), testEnv());

    expect(second.status).toBe(503);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  test("probes origin health once per availability window", async () => {
    const fetchMock = vi.fn().mockImplementation(async () => Response.json({ ok: true }));
    vi.stubGlobal("fetch", fetchMock);
    const env = testEnv({ SEARCH_SCHEDULE_MODE: "always_on" });
    const availability = () => new Request("https://search.pronsh.dev/api/availability");

    await fetchWorker(availability(), env);
    const second = await fetchWorker(availability(), env);

    expect(fetchMock).toHaveBeenCalledOnce();
    expect(await second.json()).toMatchObject({ status: "ready", search_enabled: true });
  });
});

describe("scheduled search availability", () => {
  test("serves static assets without consulting Fly", async () => {
    const assetFetch = vi.fn().mockImplementation(() => Promise.resolve(new Response("app")));
    vi.stubGlobal("fetch", vi.fn());

    const response = await fetchWorker(
      new Request("https://search.pronsh.dev/"),
      testEnv({ ASSETS: { fetch: assetFetch } }),
    );

    expect(await response.text()).toBe("app");
    expect(assetFetch).toHaveBeenCalledOnce();
    expect(fetch).not.toHaveBeenCalled();
  });

  test("blocks off-hours searches without contacting Fly or the API", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T17:00:00Z"));
    const fetchMock = vi.fn();
    vi.stubGlobal("fetch", fetchMock);
    vi.spyOn(console, "log").mockImplementation(() => undefined);

    const response = await fetchWorker(
      new Request("https://search.pronsh.dev/api/search?q=rust"),
      testEnv(),
    );
    const body = await response.json<{ code: string; available_at: string }>();

    expect(response.status).toBe(503);
    expect(response.headers.get("Retry-After")).toBe("7200");
    expect(body).toEqual({
      code: "scheduled_offline",
      error: "Search is available daily from 12:00 PM to 12:00 AM Pacific Time.",
      available_at: "2026-07-26T19:00:00.000Z",
    });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  test("sends dynamic searches to browsers uncached and fetches them uncached", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const fetchMock = vi
      .fn()
      .mockResolvedValue(
        Response.json({ query: "rust", videos: [] }, { headers: { "x-upstream": "yes" } }),
      );
    vi.stubGlobal("fetch", fetchMock);

    const response = await fetchWorker(
      new Request("https://search.pronsh.dev/api/search?q=rust"),
      testEnv(),
    );

    expect(response.status).toBe(200);
    expect(response.headers.get("x-upstream")).toBe("yes");
    expect(response.headers.get("Cache-Control")).toBe("no-store");
    expect(response.headers.get("CDN-Cache-Control")).toBe("no-store");
    expect(response.headers.get("Cloudflare-CDN-Cache-Control")).toBe("no-store");
    expect(fetchMock).toHaveBeenCalledOnce();
    expect((fetchMock.mock.calls[0][0] as Request).url).toContain(
      "ytsearch-api-raw-staging.fly.dev/api/search?q=rust",
    );
    expect(fetchMock.mock.calls[0][1]).toEqual({ cache: "no-store" });
  });

  test("names the visitor IP to the API only with the proxy key", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const fetchMock = vi.fn().mockImplementation(async () => Response.json({ videos: [] }));
    vi.stubGlobal("fetch", fetchMock);
    // Distinct queries, so the edge cache never answers the second search.
    const visitor = (query: string) =>
      new Request(`https://search.pronsh.dev/api/search?q=${query}`, {
        headers: {
          "cf-connecting-ip": "203.0.113.7",
          "x-ytsearch-client-ip": "198.18.0.1",
          "x-ytsearch-proxy-key": "forged",
        },
      });

    await fetchWorker(visitor("rust"), testEnv({ API_PROXY_KEY: "proxy-secret" }));
    await fetchWorker(visitor("go"), testEnv());

    const [withKey, withoutKey] = fetchMock.mock.calls.map((call) => (call[0] as Request).headers);
    expect(withKey.get("x-ytsearch-client-ip")).toBe("203.0.113.7");
    expect(withKey.get("x-ytsearch-proxy-key")).toBe("proxy-secret");
    expect(withoutKey.get("x-ytsearch-client-ip")).toBeNull();
    expect(withoutKey.get("x-ytsearch-proxy-key")).toBeNull();
  });

  test("also bypasses caches for development-origin search responses", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const fetchMock = vi.fn().mockResolvedValue(Response.json({ query: "rust", videos: [] }));
    vi.stubGlobal("fetch", fetchMock);

    await fetchWorker(
      new Request("https://search.pronsh.dev/api/search?q=rust", {
        headers: { Origin: "http://localhost:5173" },
      }),
      testEnv(),
    );

    expect(fetchMock).toHaveBeenCalledOnce();
    expect(fetchMock.mock.calls[0][1]).toEqual({ cache: "no-store" });
  });

  test("returns normalized availability without provider identifiers", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T17:00:00Z"));
    vi.stubGlobal("fetch", vi.fn());

    const response = await fetchWorker(
      new Request("https://search.pronsh.dev/api/availability"),
      testEnv(),
    );
    const text = await response.text();

    expect(JSON.parse(text)).toMatchObject({
      status: "scheduled_offline",
      search_enabled: false,
      enforced: true,
      schedule_policy: "scheduled",
      schedule_phase: "closed",
      time_zone: "America/Los_Angeles",
    });
    expect(text).not.toContain(TEST_RAW_MACHINE_ID);
    expect(text).not.toContain("fly-token");
  });

  test("starts only the configured Raw machine during prewarm", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json({ state: "stopped" }))
      .mockResolvedValueOnce(Response.json({ ok: true }));
    vi.stubGlobal("fetch", fetchMock);
    const log = vi.spyOn(console, "log").mockImplementation(() => undefined);

    await worker.scheduled(scheduledController("*/5 * * * *", "2026-07-26T18:45:00Z"), testEnv());

    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(String(fetchMock.mock.calls[0]?.[0])).toContain(
      `/apps/ytsearch-raw-production/machines/${TEST_RAW_MACHINE_ID}`,
    );
    expect(String(fetchMock.mock.calls[1]?.[0])).toContain(
      `/apps/ytsearch-raw-production/machines/${TEST_RAW_MACHINE_ID}/start`,
    );
    expect(fetchMock.mock.calls.join(" ")).not.toContain(TEST_RETIRED_RAW_MACHINE_ID);
    expect(log).toHaveBeenCalledWith(expect.stringContaining("raw_search_schedule_started"));
  });

  test("stops the indexer before Raw after midnight", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json({ state: "started" }))
      .mockResolvedValueOnce(Response.json([indexerMachine("started")]))
      .mockResolvedValueOnce(Response.json({ ok: true }));
    vi.stubGlobal("fetch", fetchMock);
    const log = vi.spyOn(console, "log").mockImplementation(() => undefined);

    await worker.scheduled(scheduledController("*/5 * * * *", "2026-07-27T07:00:00Z"), testEnv());

    expect(fetchMock).toHaveBeenCalledTimes(3);
    expect(String(fetchMock.mock.calls[2]?.[0])).toContain(
      "/apps/ytsearch-indexer-raw-production/machines/current-indexer/stop",
    );
    expect(fetchMock.mock.calls[2]?.[1]).toEqual({
      method: "POST",
      headers: { Authorization: "Bearer fly-token" },
      signal: expect.any(AbortSignal),
    });
    expect(fetchMock.mock.calls.join(" ")).not.toContain(
      `/apps/ytsearch-raw-production/machines/${TEST_RAW_MACHINE_ID}/stop`,
    );
    expect(log).toHaveBeenCalledWith(expect.stringContaining("indexer_schedule_stop_requested"));
  });

  test("waits for an indexer stop to finish before stopping Raw", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json({ state: "started" }))
      .mockResolvedValueOnce(Response.json([indexerMachine("stopping")]));
    vi.stubGlobal("fetch", fetchMock);
    const log = vi.spyOn(console, "log").mockImplementation(() => undefined);

    await worker.scheduled(scheduledController("*/5 * * * *", "2026-07-27T07:05:00Z"), testEnv());

    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(fetchMock.mock.calls.some((call) => String(call[0]).endsWith("/stop"))).toBe(false);
    expect(log).toHaveBeenCalledWith(
      expect.stringContaining("raw_search_schedule_stop_deferred_indexer"),
    );
  });

  test("stops Raw after midnight when the indexer is stopped", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json({ state: "started" }))
      .mockResolvedValueOnce(Response.json([indexerMachine("stopped")]))
      .mockResolvedValueOnce(Response.json({ ok: true }));
    vi.stubGlobal("fetch", fetchMock);
    vi.spyOn(console, "log").mockImplementation(() => undefined);

    await worker.scheduled(scheduledController("*/5 * * * *", "2026-07-27T07:00:00Z"), testEnv());

    expect(fetchMock).toHaveBeenCalledTimes(3);
    expect(String(fetchMock.mock.calls[2]?.[0])).toContain(
      `/apps/ytsearch-raw-production/machines/${TEST_RAW_MACHINE_ID}/stop`,
    );
  });

  test("restarts a stopped Raw machine after midnight in always-on mode", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json({ state: "stopped" }))
      .mockResolvedValueOnce(Response.json({ ok: true }));
    vi.stubGlobal("fetch", fetchMock);
    vi.spyOn(console, "log").mockImplementation(() => undefined);

    await worker.scheduled(
      scheduledController("*/5 * * * *", "2026-07-27T07:00:00Z"),
      testEnv({ SEARCH_SCHEDULE_MODE: "always_on" }),
    );

    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(String(fetchMock.mock.calls[1]?.[0])).toContain(
      `/apps/ytsearch-raw-production/machines/${TEST_RAW_MACHINE_ID}/start`,
    );
  });

  test("accepts an indexer wake after midnight in always-on mode", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-27T07:00:00Z"));
    const ack = vi.fn();
    const retry = vi.fn();
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json([indexerMachine("stopped")]))
      .mockResolvedValueOnce(Response.json({ ok: true }));
    vi.stubGlobal("fetch", fetchMock);
    vi.spyOn(console, "log").mockImplementation(() => undefined);

    await worker.queue(
      {
        messages: [{ body: { reason: "scheduled-repair" }, attempts: 1, ack, retry }],
      } as unknown as MessageBatch<WakeMessage>,
      testEnv({ SEARCH_SCHEDULE_MODE: "always_on" }),
    );

    expect(ack).toHaveBeenCalledOnce();
    expect(retry).not.toHaveBeenCalled();
    expect(String(fetchMock.mock.calls[1]?.[0])).toContain(
      "/apps/ytsearch-indexer-raw-production/machines/current-indexer/start",
    );
  });

  test("acknowledges and defers an off-hours indexer wake", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T17:00:00Z"));
    const ack = vi.fn();
    const retry = vi.fn();
    const log = vi.spyOn(console, "log").mockImplementation(() => undefined);
    vi.stubGlobal("fetch", vi.fn());

    await worker.queue(
      {
        messages: [{ body: { reason: "index-request" }, attempts: 1, ack, retry }],
      } as unknown as MessageBatch<WakeMessage>,
      testEnv(),
    );

    expect(ack).toHaveBeenCalledOnce();
    expect(retry).not.toHaveBeenCalled();
    expect(fetch).not.toHaveBeenCalled();
    expect(log).toHaveBeenCalledWith(expect.stringContaining("indexer_wake_deferred"));
  });

  test("resolves and starts the current queue Machine during open hours", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const ack = vi.fn();
    const retry = vi.fn();
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json([indexerMachine("stopped")]))
      .mockResolvedValueOnce(Response.json({ ok: true }));
    vi.stubGlobal("fetch", fetchMock);
    vi.spyOn(console, "log").mockImplementation(() => undefined);

    await worker.queue(
      {
        messages: [{ body: { reason: "index-request" }, attempts: 1, ack, retry }],
      } as unknown as MessageBatch<WakeMessage>,
      testEnv(),
    );

    expect(ack).toHaveBeenCalledOnce();
    expect(retry).not.toHaveBeenCalled();
    expect(String(fetchMock.mock.calls[0]?.[0])).toBe(
      "https://api.machines.dev/v1/apps/ytsearch-indexer-raw-production/machines",
    );
    expect(String(fetchMock.mock.calls[1]?.[0])).toContain(
      "/apps/ytsearch-indexer-raw-production/machines/current-indexer/start",
    );
  });

  test("retries instead of choosing between duplicate queue Machines", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const ack = vi.fn();
    const retry = vi.fn();
    vi.stubGlobal(
      "fetch",
      vi
        .fn()
        .mockResolvedValue(
          Response.json([
            indexerMachine("stopped"),
            indexerMachine("stopped", "duplicate-indexer"),
          ]),
        ),
    );
    vi.spyOn(console, "error").mockImplementation(() => undefined);

    await worker.queue(
      {
        messages: [{ body: { reason: "index-request" }, attempts: 1, ack, retry }],
      } as unknown as MessageBatch<WakeMessage>,
      testEnv(),
    );

    expect(ack).not.toHaveBeenCalled();
    expect(retry).toHaveBeenCalledWith({ delaySeconds: 30 });
  });

  test("ignores a bulk repair Machine that targets Raw", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-26T20:00:00Z"));
    const ack = vi.fn();
    const retry = vi.fn();
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        Response.json([
          indexerMachine("stopped"),
          {
            id: "bulk-repair",
            state: "stopped",
            config: { env: { QUEUE_TARGET_BACKEND: "raw" } },
          },
        ]),
      )
      .mockResolvedValueOnce(Response.json({ ok: true }));
    vi.stubGlobal("fetch", fetchMock);
    vi.spyOn(console, "log").mockImplementation(() => undefined);

    await worker.queue(
      {
        messages: [{ body: { reason: "index-request" }, attempts: 1, ack, retry }],
      } as unknown as MessageBatch<WakeMessage>,
      testEnv(),
    );

    expect(ack).toHaveBeenCalledOnce();
    expect(retry).not.toHaveBeenCalled();
    expect(String(fetchMock.mock.calls[1]?.[0])).toContain(
      "/apps/ytsearch-indexer-raw-production/machines/current-indexer/start",
    );
  });
});

type WakeMessage = {
  reason: "index-request" | "scheduled-repair" | "availability-open";
};

function testEnv(overrides: Record<string, unknown> = {}): Env {
  return {
    INDEX_WAKE_QUEUE: { send: vi.fn().mockResolvedValue(undefined) },
    ASSETS: { fetch: vi.fn().mockResolvedValue(new Response("asset")) },
    PUBLIC_APP_ORIGIN: "https://search.pronsh.dev",
    API_BASE_URL: "https://ytsearch-api-raw-staging.fly.dev",
    INDEX_QUEUE_API_BASE_URL: "https://ytsearch-api-raw-staging.fly.dev",
    FLY_API_BASE_URL: "https://api.machines.dev",
    FLY_APP_NAME: "ytsearch-indexer-raw-production",
    FLY_RAW_SEARCH_APP_NAME: "ytsearch-raw-production",
    FLY_RAW_SEARCH_MACHINE_ID: TEST_RAW_MACHINE_ID,
    RAW_SEARCH_HEALTH_URL: "https://ytsearch-raw-production.fly.dev/health",
    SEARCH_SCHEDULE_MODE: "enforce",
    FLYIO_TOKEN: "fly-token",
    ...overrides,
  } as unknown as Env;
}

function indexerMachine(state: string, id = "current-indexer") {
  return {
    id,
    state,
    config: {
      env: { YTSEARCH_MACHINE_ROLE: "queue-indexer", QUEUE_TARGET_BACKEND: "raw" },
    },
  };
}

function scheduledController(cron: string, instant: string): ScheduledController {
  return {
    cron,
    scheduledTime: new Date(instant).getTime(),
    noRetry: vi.fn(),
  };
}
