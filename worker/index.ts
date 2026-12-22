import * as Effect from "effect/Effect";
import { dashboardApprovalRequest } from "./dashboard-approval";
import { shouldWakeIndexer } from "./wake-policy";
import { errorForAgents } from "./api-error";
import { currentHandle } from "./page-route";
import { pageResponse } from "./pages";
import { upstreamApiBase } from "./upstream-route";
import { requestOriginAllowed } from "./origin-policy";
import { stampClientIp } from "./client-ip";
import { evaluateSearchSchedule, type ScheduleEvaluation } from "../shared/service-schedule";
import {
  type FlyMachine,
  flyMachineStateEffect,
  flyMachinesEffect,
  isStopped,
  startFlyMachineEffect,
  stopFlyMachineEffect,
  type FlyMachineState,
} from "./fly-machine";
import { logEvent, safeError } from "./log";
import type { ReaderLease } from "./reader-lease";
import {
  readerOnDemand,
  scheduleEnforced,
  searchAlwaysOn,
  scheduledOfflineResponse,
  searchAvailabilityEffect,
  rawSearchHealthyEffect,
} from "./search-availability";

export { ReaderLease } from "./reader-lease";

type WorkerEnvironment = Env & {
  DASHBOARD_APPROVAL_PASSKEY?: string;
  DASHBOARD_QUEUE_TOKEN?: string;
};

type WakeMessage = {
  reason: "index-request" | "scheduled-repair" | "availability-open";
};

const QUEUE_INDEXER_ROLE = "queue-indexer";

// Responses identical for every visitor, and how long each Cloudflare location
// may reuse one. Any number of readers then costs the origin one request per
// key and TTL instead of one per visitor. Browsers still get `no-store`.
// The API's per-IP limit, for clients that pace themselves from response headers.
const SEARCH_RATE_LIMIT_POLICY = '"search";q=120;w=60';

/** API routes the reader answers, so a request for one must find it awake. */
const READER_ROUTE = /^\/api\/(?:search|videos\/[^/]+\/transcript)$/;

const EDGE_CACHE_SECONDS: Readonly<Record<string, number>> = {
  "/api/search": 60,
  "/api/availability": 15,
  "/api/index-status": 10,
};

export default {
  fetch: (request, env, ctx): Promise<Response> =>
    Effect.runPromise(fetchEffect(request, env, ctx), { signal: request.signal }),
  queue: (batch, env): Promise<void> => Effect.runPromise(queueEffect(batch, env)),
  scheduled: (controller, env): Promise<void> =>
    Effect.runPromise(scheduledEffect(controller, env)),
} satisfies ExportedHandler<WorkerEnvironment, WakeMessage>;

function fetchEffect(
  request: Request,
  env: WorkerEnvironment,
  ctx: ExecutionContext,
): Effect.Effect<Response, Error> {
  return Effect.gen(function* () {
    const publicAppOrigin = (env as Env & { PUBLIC_APP_ORIGIN?: string }).PUBLIC_APP_ORIGIN;
    const url = new URL(request.url);
    if (!requestOriginAllowed(url, publicAppOrigin)) {
      return new Response("Forbidden", {
        status: 403,
        headers: { "Cache-Control": "no-store" },
      });
    }
    // /api/v1/* is the documented, versioned spelling of the same routes, so it
    // shares their upstream routes and edge-cache entries.
    if (url.pathname.startsWith("/api/v1/"))
      url.pathname = url.pathname.replace("/api/v1/", "/api/");
    const isApiRequest = url.pathname === "/api" || url.pathname.startsWith("/api/");

    if (!isApiRequest) {
      if (opensPage(request)) wakeReader(env, ctx);
      return yield* fromPromise(() =>
        pageResponse(request, url, env, (path, signal) => {
          wakeReader(env, ctx);
          const lookup = new Request(new URL(path, env.API_BASE_URL), { signal });
          stampClientIp(lookup, request, (env as Env & { API_PROXY_KEY?: string }).API_PROXY_KEY);
          return fetch(lookup);
        }),
      );
    }
    // Somebody returned to a page that was already open.
    if (url.pathname === "/api/visits" && request.method === "POST") {
      wakeReader(env, ctx);
      return new Response(null, { status: 204 });
    }
    // Old links and agents keep working after a creator renames their channel.
    const creator = url.searchParams.get("youtuber");
    if (creator && currentHandle(creator) !== creator) {
      url.searchParams.set("youtuber", currentHandle(creator));
    }
    if (url.pathname === "/api/search" && scheduleEnforced(env)) {
      const schedule = evaluateSearchSchedule();
      if (schedule.phase !== "open") {
        yield* Effect.sync(() =>
          logEvent("scheduled_search_blocked", { schedule_phase: schedule.phase }),
        );
        return scheduledOfflineResponse();
      }
    }

    if (url.pathname === "/api/dashboard" || url.pathname.startsWith("/api/dashboard/")) {
      const mapped = yield* fromPromise(() =>
        dashboardApprovalRequest(new Request(url, request), env),
      );
      if (mapped instanceof Response) return mapped;
      const response = yield* apiResponseEffect(mapped, new URL(mapped.url), env, ctx);
      return withBrowserNoStore(response);
    }

    const edgeSeconds = request.method === "GET" ? EDGE_CACHE_SECONDS[url.pathname] : undefined;
    const edgeKey = edgeSeconds ? new Request(url.toString()) : undefined;
    if (edgeKey) {
      const cached = yield* fromPromise(() => caches.default.match(edgeKey));
      if (cached) return withBrowserNoStore(new Response(cached.body, cached));
    }
    if (READER_ROUTE.test(url.pathname)) wakeReader(env, ctx);
    const response = yield* apiResponseEffect(request, url, env, ctx);
    if (url.pathname === "/api/search")
      response.headers.set("RateLimit-Policy", SEARCH_RATE_LIMIT_POLICY);
    if (edgeKey && edgeSeconds && response.status === 200) {
      ctx.waitUntil(
        storeAtEdge(edgeKey, response.clone(), edgeSeconds, url.pathname === "/api/search"),
      );
    }
    return response;
  });
}

function apiResponseEffect(
  request: Request,
  url: URL,
  env: Env,
  ctx: ExecutionContext,
): Effect.Effect<Response, Error> {
  return Effect.gen(function* () {
    if (request.method === "GET" && url.pathname === "/api/availability") {
      const current = yield* searchAvailabilityEffect(env, new Date(), readerHealthyEffect(env));
      return Response.json(current, { headers: { "Cache-Control": "no-store" } });
    }

    const upstreamUrl = new URL(
      url.pathname + url.search,
      upstreamApiBase(url.pathname, env.API_BASE_URL, env.INDEX_QUEUE_API_BASE_URL),
    );
    const upstreamRequest = new Request(upstreamUrl, request);
    stampClientIp(
      upstreamRequest,
      request,
      (env as Env & { API_PROXY_KEY?: string }).API_PROXY_KEY,
    );
    const dynamicSearch = request.method === "GET" && url.pathname === "/api/search";
    const upstreamResponse = yield* fromPromise(() =>
      fetch(upstreamRequest, dynamicSearch ? { cache: "no-store" } : undefined),
    );
    // The API waited for the reader and gave up: the lease may be wrong about it.
    if (upstreamResponse.status === 502 || upstreamResponse.status === 504)
      inBackground(ctx, readerLease(env)?.settle());
    if (shouldWakeIndexer(request.method, url.pathname, upstreamResponse.ok)) {
      yield* fromPromise(() => env.INDEX_WAKE_QUEUE.send({ reason: "index-request" }));
    }
    const response = yield* fromPromise(() => errorForAgents(upstreamResponse));
    return dynamicSearch ? withBrowserNoStore(response) : response;
  });
}

function readerLease(env: Env): DurableObjectStub<ReaderLease> | undefined {
  // Created beside the Worker and Fly's sjc region, whoever visits first.
  return readerOnDemand(env)
    ? env.READER_LEASE.getByName("reader", { locationHint: "wnam" })
    : undefined;
}

// Never awaited: an awake reader must not cost a search anything, and the API
// waits for one that is still resuming.
function wakeReader(env: Env, ctx: ExecutionContext): void {
  inBackground(ctx, readerLease(env)?.wake());
}

function inBackground(ctx: ExecutionContext, work: PromiseLike<void> | undefined): void {
  if (!work) return;
  const logged = async () => {
    try {
      await work;
    } catch (error) {
      logEvent("reader_lease_failed", { error: safeError(error) });
    }
  };
  ctx.waitUntil(logged());
}

function readerHealthyEffect(env: Env): Effect.Effect<boolean> {
  const lease = readerLease(env);
  const probe = rawSearchHealthyEffect(env);
  if (!lease) return probe;
  return fromPromise(() => lease.resting()).pipe(
    Effect.catch(() => Effect.succeed(false)),
    Effect.flatMap((resting) => (resting ? Effect.succeed(true) : probe)),
  );
}

/** A person navigating, as opposed to a prefetch, an asset or a script. */
function opensPage(request: Request): boolean {
  return (
    request.headers.get("Sec-Fetch-Dest") === "document" &&
    !request.headers.get("Sec-Purpose")?.includes("prefetch")
  );
}

function withBrowserNoStore(response: Response): Response {
  response.headers.set("Cache-Control", "no-store");
  response.headers.set("CDN-Cache-Control", "no-store");
  response.headers.set("Cloudflare-CDN-Cache-Control", "no-store");
  return response;
}

// Runs after the response is sent. A stored search is marked `edge_cached`, so
// a later hit reports itself as cached instead of repeating the original
// search time as if it had just been measured.
async function storeAtEdge(
  key: Request,
  response: Response,
  seconds: number,
  markSearch: boolean,
): Promise<void> {
  const search = markSearch ? await response.json<Record<string, unknown>>() : undefined;
  // A hybrid search answered lexically is a fallback while semantic search wakes or
  // is busy. Storing it would keep serving keyword results after hybrid is back.
  const asked = new URL(key.url).searchParams.get("mode");
  if (search && asked && asked !== "lexical" && search.mode !== asked) return;
  const body = search ? JSON.stringify({ ...search, edge_cached: true }) : response.body;
  const stored = new Response(body, response);
  stored.headers.set("Cache-Control", `public, max-age=${seconds}`);
  stored.headers.delete("CDN-Cache-Control");
  stored.headers.delete("Cloudflare-CDN-Cache-Control");
  stored.headers.delete("Set-Cookie");
  await caches.default.put(key, stored);
}

function queueEffect(batch: MessageBatch<WakeMessage>, env: Env): Effect.Effect<void> {
  return Effect.forEach(
    batch.messages,
    (message) =>
      Effect.gen(function* () {
        const schedule = evaluateSearchSchedule();
        if (scheduleEnforced(env) && schedule.phase !== "open") {
          yield* Effect.sync(() => {
            logEvent("indexer_wake_deferred", {
              reason: message.body.reason,
              schedule_phase: schedule.phase,
            });
            message.ack();
          });
          return;
        }
        yield* startIndexerEffect(env);
        yield* Effect.sync(() => message.ack());
      }).pipe(
        Effect.catch((error) =>
          Effect.sync(() => {
            // eslint-disable-next-line no-console -- Workers structured log event.
            console.error(
              JSON.stringify({
                event: "indexer_wake_failed",
                reason: message.body.reason,
                attempt: message.attempts,
                error: error.message,
              }),
            );
            message.retry({ delaySeconds: retryDelaySeconds(message.attempts) });
          }),
        ),
      ),
    { concurrency: 1, discard: true },
  );
}

function scheduledEffect(controller: ScheduledController, env: Env): Effect.Effect<void, Error> {
  if (controller.cron === "17 * * * *") {
    return Effect.gen(function* () {
      yield* fromPromise(() => env.INDEX_WAKE_QUEUE.send({ reason: "scheduled-repair" }));
      yield* Effect.sync(() =>
        logEvent("indexer_repair_wake_enqueued", {
          cron: controller.cron,
          scheduled_time: controller.scheduledTime,
        }),
      );
    });
  }
  return reconcileSearchMachineEffect(env, new Date(controller.scheduledTime));
}

function startIndexerEffect(env: Env): Effect.Effect<void, Error> {
  return Effect.gen(function* () {
    const machine = yield* queueIndexerMachineEffect(env);
    if (!machine)
      return yield* Effect.fail(new Error("No Raw queue indexer Machine is configured"));
    const state = machine.state ?? "unknown";
    if (state === "started" || state === "starting") return;
    if (!isStopped(machine))
      return yield* Effect.fail(new Error(`Queue indexer cannot start from state: ${state}`));
    yield* startFlyMachineEffect(env, env.FLY_APP_NAME, machine.id);
    yield* Effect.sync(() => logEvent("indexer_woken", { machine_id: machine.id }));
  });
}

function retryDelaySeconds(attempts: number): number {
  return Math.min(30 * 2 ** Math.max(0, attempts - 1), 3_600);
}

function reconcileSearchMachineEffect(env: Env, now: Date): Effect.Effect<void> {
  const schedule = evaluateSearchSchedule(now);
  return Effect.gen(function* () {
    const lease = readerLease(env);
    if (lease) {
      yield* fromPromise(() => lease.settle());
      return;
    }
    const state = yield* flyMachineStateEffect(
      env,
      env.FLY_RAW_SEARCH_APP_NAME,
      env.FLY_RAW_SEARCH_MACHINE_ID,
    );
    if (searchAlwaysOn(env)) {
      yield* Effect.sync(() =>
        logEvent("raw_search_always_on_reconciled", {
          schedule_phase: schedule.phase,
          machine_state: state,
          desired_state: "started",
        }),
      );
      yield* ensureSearchMachineStartedEffect(env, state, schedule.phase);
      return;
    }

    if (!scheduleEnforced(env)) {
      yield* Effect.sync(() =>
        logEvent("raw_search_schedule_mode_invalid", {
          configured_mode: env.SEARCH_SCHEDULE_MODE,
          schedule_phase: schedule.phase,
          machine_state: state,
        }),
      );
      return;
    }

    if (schedule.phase !== "closed") {
      yield* ensureSearchMachineStartedEffect(env, state, schedule.phase);
      if (
        schedule.phase === "open" &&
        schedule.localMinuteOfDay < 12 * 60 + 15 &&
        (yield* rawSearchHealthyEffect(env))
      ) {
        yield* fromPromise(() => env.INDEX_WAKE_QUEUE.send({ reason: "availability-open" }));
      }
      return;
    }

    if (state !== "started" && state !== "starting") return;
    const indexer = yield* queueIndexerMachineEffect(env);
    const indexerState = indexer?.state ?? "stopped";
    if (indexer && (indexerState === "started" || indexerState === "starting")) {
      yield* Effect.sync(() =>
        logEvent("indexer_schedule_stop_requested", {
          schedule_phase: schedule.phase,
          machine_id: indexer.id,
          indexer_state: indexerState,
        }),
      );
      yield* stopFlyMachineEffect(env, env.FLY_APP_NAME, indexer.id);
      yield* Effect.sync(() =>
        logEvent("indexer_schedule_stop_accepted", {
          schedule_phase: schedule.phase,
          machine_id: indexer.id,
        }),
      );
      return;
    }
    if (indexer && !isStopped(indexer)) {
      yield* Effect.sync(() =>
        logEvent("raw_search_schedule_stop_deferred_indexer", {
          schedule_phase: schedule.phase,
          machine_state: state,
          indexer_state: indexerState,
        }),
      );
      return;
    }
    yield* Effect.sync(() =>
      logEvent("raw_search_schedule_stop_requested", {
        schedule_phase: schedule.phase,
        machine_state: state,
      }),
    );
    yield* stopFlyMachineEffect(env, env.FLY_RAW_SEARCH_APP_NAME, env.FLY_RAW_SEARCH_MACHINE_ID);
    yield* Effect.sync(() =>
      logEvent("raw_search_schedule_stopped", { schedule_phase: schedule.phase }),
    );
  }).pipe(
    Effect.catch((error) =>
      Effect.sync(() =>
        logEvent("raw_search_schedule_degraded", {
          schedule_phase: schedule.phase,
          error: safeError(error),
        }),
      ),
    ),
  );
}

function queueIndexerMachineEffect(env: Env): Effect.Effect<FlyMachine | undefined, Error> {
  return Effect.gen(function* () {
    const machines = (yield* flyMachinesEffect(env, env.FLY_APP_NAME)).filter(
      (machine) =>
        machine.config?.env?.YTSEARCH_MACHINE_ROLE === QUEUE_INDEXER_ROLE &&
        machine.config.env.QUEUE_TARGET_BACKEND === "raw",
    );
    if (machines.length > 1) {
      return yield* Effect.fail(
        new Error(`Expected one Raw queue indexer Machine, found ${machines.length}`),
      );
    }
    return machines[0];
  });
}

function ensureSearchMachineStartedEffect(
  env: Env,
  state: FlyMachineState,
  schedulePhase: ScheduleEvaluation["phase"],
): Effect.Effect<void, Error> {
  return Effect.gen(function* () {
    if (state === "started" || state === "starting") {
      if (state === "started" && (yield* rawSearchHealthyEffect(env))) {
        yield* Effect.sync(() =>
          logEvent("raw_search_schedule_ready", { schedule_phase: schedulePhase }),
        );
      }
      return;
    }
    yield* Effect.sync(() =>
      logEvent("raw_search_schedule_start_requested", {
        schedule_phase: schedulePhase,
        machine_state: state,
      }),
    );
    yield* startFlyMachineEffect(env, env.FLY_RAW_SEARCH_APP_NAME, env.FLY_RAW_SEARCH_MACHINE_ID);
    yield* Effect.sync(() =>
      logEvent("raw_search_schedule_started", { schedule_phase: schedulePhase }),
    );
  });
}

function fromPromise<A>(operation: () => PromiseLike<A>): Effect.Effect<A, Error> {
  return Effect.tryPromise({
    try: operation,
    catch: asError,
  });
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}
