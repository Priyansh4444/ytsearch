import * as Effect from "effect/Effect";
import {
  evaluateSearchSchedule,
  nextPublicOpening,
  type ScheduleEvaluation,
} from "../shared/service-schedule";

export type SearchAvailabilityStatus =
  | "scheduled_offline"
  | "prewarming"
  | "ready"
  | "starting"
  | "degraded";

export type SearchAvailability = {
  status: SearchAvailabilityStatus;
  search_enabled: boolean;
  enforced: boolean;
  schedule_policy: "always_on" | "scheduled" | "observe";
  schedule_phase: ScheduleEvaluation["phase"];
  time_zone: "America/Los_Angeles";
  daily_window: {
    opens: "12:00";
    closes: "00:00";
    label: "12:00 PM–12:00 AM Pacific Time";
  };
  next_transition_at: string;
};

type AvailabilityEnvironment = {
  SEARCH_SCHEDULE_MODE?: string;
  RAW_SEARCH_HEALTH_URL: string;
};

export function scheduleEnforced(env: AvailabilityEnvironment): boolean {
  return env.SEARCH_SCHEDULE_MODE === "enforce";
}

export function searchAlwaysOn(env: AvailabilityEnvironment): boolean {
  return env.SEARCH_SCHEDULE_MODE === "always_on";
}

/** The reader sleeps while nobody uses it and wakes when somebody arrives. */
export function readerOnDemand(env: AvailabilityEnvironment): boolean {
  return env.SEARCH_SCHEDULE_MODE === "on_demand";
}

function schedulePolicy(env: AvailabilityEnvironment): SearchAvailability["schedule_policy"] {
  if (scheduleEnforced(env)) return "scheduled";
  // Visitors can always search, so a sleeping reader is not theirs to know about.
  if (searchAlwaysOn(env) || readerOnDemand(env)) return "always_on";
  return "observe";
}

export const searchAvailabilityEffect = (
  env: AvailabilityEnvironment,
  now = new Date(),
  readerHealthy = rawSearchHealthyEffect(env),
): Effect.Effect<SearchAvailability> =>
  Effect.gen(function* () {
    const schedule = evaluateSearchSchedule(now);
    const enforced = scheduleEnforced(env);
    const policy = schedulePolicy(env);
    if (enforced && schedule.phase !== "open") {
      return availability(
        schedule.phase === "prewarm" ? "prewarming" : "scheduled_offline",
        false,
        enforced,
        policy,
        schedule,
      );
    }

    const healthy = yield* readerHealthy;
    const status = healthy ? "ready" : schedule.phase === "open" ? "starting" : "degraded";
    return availability(status, healthy, enforced, policy, schedule);
  });

export function scheduledOfflineResponse(now = new Date()): Response {
  const availableAt = nextPublicOpening(now);
  const retryAfter = Math.max(
    1,
    Math.ceil((new Date(availableAt).getTime() - now.getTime()) / 1_000),
  );
  return Response.json(
    {
      code: "scheduled_offline",
      error: "Search is available daily from 12:00 PM to 12:00 AM Pacific Time.",
      available_at: availableAt,
    },
    {
      status: 503,
      headers: {
        "Cache-Control": "no-store",
        "Retry-After": String(retryAfter),
      },
    },
  );
}

export const rawSearchHealthyEffect = (env: AvailabilityEnvironment): Effect.Effect<boolean> =>
  readerHealthEffect(env).pipe(Effect.map((response) => response?.ok ?? false));

/** Undefined when the reader is unhealthy or too old to report it. */
export const readerIdleSecondsEffect = (
  env: AvailabilityEnvironment,
): Effect.Effect<number | undefined> =>
  readerHealthEffect(env).pipe(
    Effect.flatMap((response) =>
      response?.ok
        ? Effect.tryPromise(() => response.json<{ idle_seconds?: unknown }>())
        : Effect.succeed({ idle_seconds: undefined }),
    ),
    Effect.map(({ idle_seconds: idle }) => (typeof idle === "number" ? idle : undefined)),
    Effect.catch(() => Effect.succeed(undefined)),
  );

const readerHealthEffect = (env: AvailabilityEnvironment): Effect.Effect<Response | undefined> =>
  Effect.tryPromise((signal) =>
    fetch(env.RAW_SEARCH_HEALTH_URL, { headers: { Accept: "application/json" }, signal }),
  ).pipe(
    Effect.timeout("2 seconds"),
    Effect.catch(() => Effect.succeed(undefined)),
  );

function availability(
  status: SearchAvailabilityStatus,
  searchEnabled: boolean,
  enforced: boolean,
  policy: SearchAvailability["schedule_policy"],
  schedule: ScheduleEvaluation,
): SearchAvailability {
  return {
    status,
    search_enabled: searchEnabled,
    enforced,
    schedule_policy: policy,
    schedule_phase: schedule.phase,
    time_zone: "America/Los_Angeles",
    daily_window: {
      opens: "12:00",
      closes: "00:00",
      label: "12:00 PM–12:00 AM Pacific Time",
    },
    next_transition_at: schedule.nextTransitionAt,
  };
}
