import { type Answer, decodeAnswers, encodeCalls } from "./codec";
import { type Context } from "./engine";
import { type ObjectCache } from "./objects";
import { DurableRefs, RefOverlay } from "./refs";
import { type Bucket, type Call, type Engines, flush, newContext, run, unavailable } from "./steps";

export const BATCH_CALLS_MAX = 128;
export const ROUND_PATH = "/v1/edge/round";
export const REF_KEY_PREFIX = "ref/";

export interface RefStorage {
  put(entries: Record<string, Uint8Array>): Promise<void>;
}

interface Queued extends Call {
  resolve(answer: Answer): void;
}

export class Combiner {
  readonly totals = { calls: 0, batches: 0, batchMax: 0, rounds: 0, fetched: 0, put: 0, refWrites: 0, failedBatches: 0 };
  private queue: Queued[] = [];
  private draining = false;

  constructor(
    private engines: Engines,
    private bucket: Bucket,
    private storage: RefStorage,
    readonly refs: Map<string, Uint8Array>,
    readonly cache: ObjectCache,
    readonly repo: string,
  ) {}

  read(call: Call): Promise<Answer> {
    const context = newContext(this.repo, this.cache, new RefOverlay(new DurableRefs(this.refs)));
    return run(this.engines, this.bucket, context, call);
  }

  submit(call: Call): Promise<Answer> {
    return new Promise<Answer>((resolve) => {
      this.queue.push({ ...call, resolve });
      if (!this.draining) void this.drain();
    });
  }

  private async drain(): Promise<void> {
    this.draining = true;
    try {
      while (this.queue.length > 0) await this.combine(this.queue.splice(0, BATCH_CALLS_MAX));
    } finally {
      this.draining = false;
    }
  }

  private async combine(batch: Queued[]): Promise<void> {
    const overlay = new RefOverlay(new DurableRefs(this.refs));
    const context = newContext(this.repo, this.cache, overlay);
    let answers: Answer[] = [];
    try {
      const round = await run(this.engines, this.bucket, context, { method: "POST", target: ROUND_PATH, body: encodeCalls(batch) });
      answers = round.status === 200 ? decodeAnswers(round.body) : batch.map(() => round);
      if (answers.length !== batch.length) throw new Error("round answered " + answers.length + " of " + batch.length + " calls");
      await flush(this.bucket, context);
      await this.publish(overlay);
    } catch (error) {
      this.totals.failedBatches++;
      answers = batch.map(() => unavailable(this.engines, "edge batch failed: " + String(error)));
    }
    this.account(context, batch.length);
    batch.forEach((call, index) => call.resolve(answers[index]));
  }

  private async publish(overlay: RefOverlay): Promise<void> {
    if (overlay.changes.size === 0) return;
    const entries: Record<string, Uint8Array> = {};
    for (const [name, hash] of overlay.changes) entries[REF_KEY_PREFIX + name] = hash;
    await this.storage.put(entries);
    for (const [name, hash] of overlay.changes) this.refs.set(name, hash);
    this.totals.refWrites++;
  }

  private account(context: Context, calls: number): void {
    this.totals.calls += calls;
    this.totals.batches++;
    this.totals.batchMax = Math.max(this.totals.batchMax, calls);
    this.totals.rounds += context.counters.rounds;
    this.totals.fetched += context.counters.fetched;
    this.totals.put += context.counters.put;
  }

  stats(): string {
    const lines = Object.entries(this.totals).map(([key, value]) => "repo_" + key + " " + value);
    lines.push("repo_refs " + this.refs.size, "repo_cache_objects " + this.cache.size, "repo_cache_bytes " + this.cache.bytesHeld);
    lines.push("repo_cache_hits " + this.cache.hits, "repo_cache_misses " + this.cache.misses);
    return lines.join("\n") + "\n";
  }
}
