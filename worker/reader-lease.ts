import { DurableObject } from "cloudflare:workers";
import * as Effect from "effect/Effect";
import {
  flyMachinesEffect,
  isStopped,
  startFlyMachineEffect,
  suspendFlyMachineEffect,
  waitForFlyMachineEffect,
} from "./fly-machine";
import { logEvent, safeError } from "./log";
import { readerIdleSecondsEffect } from "./search-availability";

/** How long the reader stays up after the last visit or search. */
const HOLD_MS = 10 * 60_000;
/** Work the lease cannot see, such as a snapshot download, must have ended this long ago. */
const IDLE_SECONDS = 60;
/** A reader that is resuming answers searches before Fly's proxy routes health checks to it. */
const RESUMING_MS = 20_000;
/** A cold boot reaches `started` well within this; the index then warms for minutes. */
const WAKE_BUDGET_MS = 60_000;

type Lease = {
  readonly asleep: boolean;
  /** When `asleep` last changed. */
  readonly since: number;
  readonly awakeUntil: number;
};

/**
 * Decides when the reader Machine sleeps. One object owns every wake and every
 * suspend, so a visitor who arrives while it is being put to sleep is never
 * left waiting for a reader that nobody will start.
 *
 * `asleep` is stored before Fly is asked to suspend, and cleared only after Fly
 * reports `started`, so a lost request or a restart of this object costs one
 * needless start call. What others do to the Machine, `settle` finds and repairs.
 */
export class ReaderLease extends DurableObject<Env> {
  #lease: Lease = this.ctx.storage.kv.get<Lease>("lease") ?? {
    asleep: false,
    since: 0,
    awakeUntil: 0,
  };
  #waking?: Promise<void>;
  /** Kept after a failed wake, so a reader that will not start is not called ready. */
  #wakingSince?: number;
  #sleeping?: Promise<void>;
  #settling?: Promise<void>;

  /** Somebody is here: keep the reader up, and resolve once it is running. */
  async wake(): Promise<void> {
    const awakeUntil = Date.now() + HOLD_MS;
    if (awakeUntil - this.#lease.awakeUntil > HOLD_MS / 10) this.#save({ awakeUntil });
    if (this.#lease.asleep) await this.#resume();
  }

  /**
   * True when a search sent now will be answered although the reader cannot be
   * asked: it is asleep, or was until a moment ago.
   */
  resting(): boolean {
    const since = this.#wakingSince ?? (this.#lease.asleep ? Date.now() : this.#lease.since);
    return Date.now() - since < RESUMING_MS;
  }

  /** Compares the lease with the Machine, repairs it, and suspends an unneeded reader. */
  settle(): Promise<void> {
    this.#settling ??= this.#settle().finally(() => (this.#settling = undefined));
    return this.#settling;
  }

  async #settle(): Promise<void> {
    if (this.#waking || this.#sleeping) return;
    const readers = await Effect.runPromise(
      flyMachinesEffect(this.env, this.env.FLY_RAW_SEARCH_APP_NAME),
    );
    const { asleep } = this.#lease;
    const state = readers.find(({ id }) => id === this.env.FLY_RAW_SEARCH_MACHINE_ID)?.state;
    switch (state) {
      case "started": {
        if (asleep) this.#save({ asleep: false });
        // A second running reader means a release is in progress.
        const alone = readers.every(
          (machine) => machine.id === this.env.FLY_RAW_SEARCH_MACHINE_ID || isStopped(machine),
        );
        if (alone && Date.now() >= this.#lease.awakeUntil && (await this.#idle())) this.#suspend();
        return this.#sleeping;
      }
      case "suspended":
        if (!asleep) this.#save({ asleep: true });
        if (Date.now() < this.#lease.awakeUntil) await this.#resume();
        return;
      case "stopped":
        // Its memory is gone and a cold boot takes minutes, so nobody should wait for it.
        if (!asleep) this.#save({ asleep: true });
        await this.#resume();
        return;
      default:
        logEvent("reader_settle_waits", { machine_state: state ?? "missing" });
    }
  }

  async #idle(): Promise<boolean> {
    const indexers = await Effect.runPromise(flyMachinesEffect(this.env, this.env.FLY_APP_NAME));
    if (!indexers.every(isStopped)) return false;
    const seconds = await Effect.runPromise(readerIdleSecondsEffect(this.env));
    return seconds !== undefined && seconds >= IDLE_SECONDS;
  }

  #suspend(): void {
    // A visitor may have arrived during the checks. Nothing runs between this
    // and the store, and nothing reaches Fly before the store is durable.
    if (Date.now() < this.#lease.awakeUntil) return;
    this.#save({ asleep: true });
    const { FLY_RAW_SEARCH_APP_NAME: app, FLY_RAW_SEARCH_MACHINE_ID: machine } = this.env;
    this.#sleeping = Effect.runPromise(
      suspendFlyMachineEffect(this.env, app, machine).pipe(
        Effect.andThen(waitForFlyMachineEffect(this.env, app, machine, "suspended", 60)),
      ),
    )
      .then(() => logEvent("reader_suspended", {}))
      .catch((error) => logEvent("reader_suspend_failed", { error: safeError(error) }))
      .finally(() => (this.#sleeping = undefined));
  }

  #resume(): Promise<void> {
    this.#waking ??= this.#start().finally(() => (this.#waking = undefined));
    return this.#waking;
  }

  async #start(): Promise<void> {
    const started = Date.now();
    this.#wakingSince ??= started;
    // Fly refuses to start a Machine that is still suspending.
    await this.#sleeping;
    const { FLY_RAW_SEARCH_APP_NAME: app, FLY_RAW_SEARCH_MACHINE_ID: machine } = this.env;
    // The start call may fail because the Machine is already running, so only
    // the state decides. (`Effect.ignore` would bundle Effect's 15 KB logger.)
    const attempt = startFlyMachineEffect(this.env, app, machine).pipe(
      Effect.catch(() => Effect.void),
      Effect.andThen(waitForFlyMachineEffect(this.env, app, machine, "started", 2)),
    );
    for (;;) {
      try {
        await Effect.runPromise(attempt);
        break;
      } catch (error) {
        if (Date.now() - started > WAKE_BUDGET_MS) throw error;
        await new Promise((resolve) => setTimeout(resolve, 500));
      }
    }
    this.#save({ asleep: false });
    this.#wakingSince = undefined;
    logEvent("reader_woken", { wake_ms: Date.now() - started });
  }

  #save(change: { asleep: boolean } | { awakeUntil: number }): void {
    const since = "asleep" in change ? Date.now() : this.#lease.since;
    this.#lease = { ...this.#lease, since, ...change };
    this.ctx.storage.kv.put("lease", this.#lease);
  }
}
