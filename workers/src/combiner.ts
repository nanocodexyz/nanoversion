import { type Answer, decodeAnswers, encodeCalls, encodeWants } from "./codec";
import { type Context } from "./engine";
import { type Pending, type SharedCache } from "./objects";
import { DICTIONARY_REF, RefOverlay } from "./refs";
import { type Bucket, type Call, type Engines, type Held, type Lookaside, newContext, run, unavailable } from "./steps";
import { Histogram, type LandTiming } from "./timing";

export const BATCH_CALLS_MAX = 512;
export const BATCH_WAIT_MS = 2;
export const PIPELINE_BATCHES_MAX = 8;
export const ROUND_PATH = "/v1/edge/round";
export const TRAIN_PATH = "/v1/edge/train";
export const TRAIN_BYTES_PATH = "/v1/edge/train-bytes";
export const ADOPT_PATH = "/v1/edge/adopt";
export const TRAIN_RETRY_MS = 60_000;
export const TRAIN_CLASS_BYTES = 699_050;
export const TRAIN_CLASS_SAMPLES_MAX = 2048;
export const CREATED_GENERATION_MAX = 4096;

export interface RepoStorage {
  writeBatch(objects: Pending[], refs: Map<string, Uint8Array>, generation: number): Promise<void>;
  readIndexed: Lookaside;
  mirror(changes: Map<string, Uint8Array>): void;
  stored?(id: string): boolean;
}

export interface Seed {
  id: string;
  bytes: Uint8Array;
}

export interface Batched {
  startedMs: number;
  computedMs: number;
  doneMs: number;
  calls: number;
}

export interface Sink {
  settle(entry: Queued, answer: Answer, batched: Batched | null): void;
}

export interface Queued extends Call {
  seeds: Seed[];
  queuedMs: number;
  sink: Sink;
  slot: number;
}

export interface Timed {
  answer: Answer;
  timing: LandTiming | null;
}

export function landTiming(entry: Queued, batched: Batched | null): LandTiming | null {
  if (batched === null) return null;
  return { queueMs: batched.startedMs - entry.queuedMs, computeMs: batched.computedMs - batched.startedMs, durableMs: batched.doneMs - entry.queuedMs, batch: batched.calls };
}

interface Promised extends Queued {
  resolve: ((timed: Timed) => void) | null;
}

const PROMISED: Sink = {
  settle(entry: Queued, answer: Answer, batched: Batched | null): void {
    const promised = entry as Promised;
    const resolve = promised.resolve;
    promised.resolve = null;
    resolve?.({ answer, timing: landTiming(entry, batched) });
  },
};

class BatchSink implements Sink {
  readonly results: Timed[];
  private left: number;
  constructor(
    calls: number,
    private resolve: (results: Timed[]) => void,
  ) {
    this.results = new Array<Timed>(calls);
    this.left = calls;
  }
  settle(entry: Queued, answer: Answer, batched: Batched | null): void {
    this.results[entry.slot] = { answer, timing: landTiming(entry, batched) };
    this.left--;
    if (this.left === 0) this.resolve(this.results);
  }
}

const NO_SEEDS: Seed[] = [];
const CLASS_BLOB = 0;
const CLASS_OTHER = 1;

export class Recent {
  private current = new Set<string>();
  private previous = new Set<string>();
  constructor(readonly generationMax: number) {
    if (!(generationMax > 0)) throw new Error("recent generation max must be positive");
  }
  add(id: string): void {
    if (this.current.size >= this.generationMax) {
      this.previous = this.current;
      this.current = new Set();
    }
    this.current.add(id);
  }
  has(id: string): boolean {
    return this.current.has(id) || this.previous.has(id);
  }
}

export class Combiner {
  readonly totals = {
    calls: 0,
    batches: 0,
    batchMax: 0,
    rounds: 0,
    chased: 0,
    fetched: 0,
    storeReads: 0,
    put: 0,
    putBytes: 0,
    putMs: 0,
    packs: 0,
    packObjects: 0,
    storeReadMs: 0,
    stepMs: 0,
    commitWaitMs: 0,
    refWrites: 0,
    failedBatches: 0,
    computeMs: 0,
    computeMsMax: 0,
    pipelinedMax: 0,
    trained: 0,
  };
  readonly histograms = { queue: new Histogram(), compute: new Histogram(), commit: new Histogram(), durable: new Histogram() };
  readonly speculative: Map<string, Uint8Array>;
  readonly inflight = new Map<string, Uint8Array>();
  readonly held: Held = {
    get: (id) => this.inflight.get(id),
    has: (id) => this.inflight.has(id),
  };
  onPublish: ((changes: Map<string, Uint8Array>, batch: Call[], answers: Answer[], objects: Pending[]) => void) | null = null;
  onSamples: ((samples: [string, number][]) => void) | null = null;
  trainer: ((ids: string[]) => void) | null = null;
  private trained: Uint8Array | null = null;
  private queue: Queued[] = [];
  private draining = false;
  private batchWake: (() => void) | null = null;
  private chain: Promise<void> = Promise.resolve();
  private commits = new Set<Promise<void>>();
  private generation = 0;
  private created = new Recent(CREATED_GENERATION_MAX);
  private samples = { bytes: [0, 0], counts: [0, 0], ids: [] as string[], requested: false, requestedMs: 0 };

  constructor(
    private engines: Engines,
    private bucket: Bucket,
    private storage: RepoStorage,
    readonly published: Map<string, Uint8Array>,
    readonly cache: SharedCache,
    readonly repo: string,
  ) {
    this.speculative = new Map(published);
  }

  dictionary(): Uint8Array | null {
    return this.published.get(DICTIONARY_REF) ?? null;
  }

  isIdle(): boolean {
    return this.queue.length === 0 && !this.draining && this.commits.size === 0;
  }

  read(call: Call): Promise<Answer> {
    const context = newContext(this.repo, this.cache, new RefOverlay(this.published));
    context.index = this.storage.readIndexed;
    context.skipRecomputable = true;
    return run(this.engines, this.bucket, context, call);
  }

  submit(call: Call, seeds: Seed[] = NO_SEEDS): Promise<Answer> {
    return this.submitTimed(call, seeds).then((timed) => timed.answer);
  }

  submitTimed(call: Call, seeds: Seed[] = NO_SEEDS): Promise<Timed> {
    const entry: Promised = { method: call.method, target: call.target, body: call.body, seeds, queuedMs: performance.now(), sink: PROMISED, slot: 0, resolve: null };
    const promise = new Promise<Timed>((resolve) => {
      entry.resolve = resolve;
    });
    this.queue.push(entry);
    this.kick();
    return promise;
  }

  enqueue(method: string, target: string, body: Uint8Array, sink: Sink, slot: number): void {
    this.queue.push({ method, target, body, seeds: NO_SEEDS, queuedMs: performance.now(), sink, slot });
    this.kick();
  }

  submitBatch(method: string, target: string, bodies: Uint8Array[]): Promise<Timed[]> {
    if (bodies.length === 0) return Promise.resolve([]);
    const queuedMs = performance.now();
    let resolveAll: ((results: Timed[]) => void) | null = null;
    const promise = new Promise<Timed[]>((resolve) => {
      resolveAll = resolve;
    });
    const sink = new BatchSink(bodies.length, resolveAll!);
    for (let slot = 0; slot < bodies.length; slot++) this.queue.push({ method, target, body: bodies[slot], seeds: NO_SEEDS, queuedMs, sink, slot });
    this.kick();
    return promise;
  }

  private kick(): void {
    if (this.batchWake !== null && this.queue.length >= BATCH_CALLS_MAX) this.batchWake();
    if (!this.draining) void this.drain();
  }

  adopt(dictionary: Uint8Array, objects: Seed[] = []): void {
    for (const object of objects) this.cache.set(object.id, object.bytes);
    if (this.dictionary() !== null) return;
    this.published.set(DICTIONARY_REF, dictionary);
    this.speculative.set(DICTIONARY_REF, dictionary);
  }

  sample(objects: [string, number][]): void {
    if (this.dictionary() !== null || this.samples.requested) return;
    if (this.onSamples !== null) {
      if (objects.length > 0) this.onSamples(objects);
      return;
    }
    for (const [id, bytes] of objects) {
      const kind = id.startsWith("blob/") ? CLASS_BLOB : CLASS_OTHER;
      if (this.samples.bytes[kind] >= TRAIN_CLASS_BYTES || this.samples.counts[kind] >= TRAIN_CLASS_SAMPLES_MAX) continue;
      this.samples.ids.push(id);
      this.samples.bytes[kind] += bytes;
      this.samples.counts[kind]++;
    }
    if (this.trainReady() && !this.draining) void this.drain();
  }

  wantsSamples(): boolean {
    const full = (kind: number): boolean => this.samples.bytes[kind] >= TRAIN_CLASS_BYTES || this.samples.counts[kind] >= TRAIN_CLASS_SAMPLES_MAX;
    return this.dictionary() === null && !this.samples.requested && !(full(CLASS_BLOB) && full(CLASS_OTHER));
  }

  private trainReady(): boolean {
    const full = (kind: number): boolean => this.samples.bytes[kind] >= TRAIN_CLASS_BYTES || this.samples.counts[kind] >= TRAIN_CLASS_SAMPLES_MAX;
    const retry = this.trainer !== null && Date.now() - this.samples.requestedMs > TRAIN_RETRY_MS;
    return this.dictionary() === null && (!this.samples.requested || retry) && full(CLASS_BLOB) && full(CLASS_OTHER);
  }

  offerTrained(dictionary: Uint8Array): void {
    if (this.dictionary() !== null) return;
    this.trained = dictionary;
    if (!this.draining) void this.drain();
  }

  async trainOffline(ids: string[], engines: Engines = this.engines): Promise<void> {
    if (this.dictionary() !== null || ids.length === 0 || !this.isIdle()) return;
    const context = newContext(this.repo, this.cache, new RefOverlay(this.published));
    context.index = this.storage.readIndexed;
    context.skipRecomputable = true;
    const answer = await run(engines, this.bucket, context, { method: "POST", target: TRAIN_BYTES_PATH, body: encodeWants(ids) });
    if (answer.status === 200 && answer.body.length > 0) this.offerTrained(answer.body);
  }

  async settled(): Promise<void> {
    while (this.draining || this.commits.size > 0) {
      await Promise.all([...this.commits]);
      await new Promise((resolve) => setTimeout(resolve, 0));
    }
  }

  private async drain(): Promise<void> {
    this.draining = true;
    try {
      while (this.queue.length > 0 || this.trainReady() || this.trained !== null) {
        while (this.commits.size >= PIPELINE_BATCHES_MAX) await Promise.race(this.commits);
        if (this.queue.length > 0) {
          if (this.queue.length < BATCH_CALLS_MAX) await this.waitForBatch();
          const batch = this.queue.splice(0, BATCH_CALLS_MAX);
          await this.combine(batch, ROUND_PATH, encodeCalls(batch));
          continue;
        }
        if (this.trained !== null) {
          const trained = this.trained;
          this.trained = null;
          if (this.dictionary() === null) await this.combine([], ADOPT_PATH, trained);
          continue;
        }
        if (this.trainReady()) {
          this.samples.requested = true;
          this.samples.requestedMs = Date.now();
          this.trainer?.([...this.samples.ids]);
          continue;
        }
      }
    } finally {
      this.draining = false;
    }
  }

  private waitForBatch(): Promise<void> {
    if (this.queue.length >= BATCH_CALLS_MAX) return Promise.resolve();
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        this.batchWake = null;
        resolve();
      }, BATCH_WAIT_MS);
      this.batchWake = () => {
        clearTimeout(timer);
        this.batchWake = null;
        resolve();
      };
    });
  }

  private async combine(batch: Queued[], target: string, body: Uint8Array): Promise<void> {
    const generation = this.generation;
    const overlay = new RefOverlay(this.speculative);
    const context = newContext(this.repo, this.cache, overlay, this.held);
    context.index = this.storage.readIndexed;
    context.skipRecomputable = true;
    const written = new Map<string, Pending>();
    context.fresh = this.created;
    for (const call of batch) {
      for (const seed of call.seeds) {
        if (context.fetched.has(seed.id)) continue;
        context.fetched.set(seed.id, seed.bytes);
        this.remember(seed.id);
        if (this.held.has(seed.id) || this.storage.stored?.(seed.id) === true) continue;
        written.set(seed.id, seed);
        this.cache.set(seed.id, seed.bytes);
      }
    }
    const started = performance.now();
    let answers: Answer[];
    try {
      const answer = await run(this.engines, this.bucket, context, { method: "POST", target, body });
      if ((target === TRAIN_PATH || target === ADOPT_PATH) && answer.status !== 200) throw new Error(target + " answered " + answer.status);
      answers = target !== ROUND_PATH ? [] : answer.status === 200 ? decodeAnswers(answer.body) : batch.map(() => answer);
      if (answers.length !== batch.length) throw new Error("round answered " + answers.length + " of " + batch.length + " calls");
    } catch (error) {
      this.account(context, batch.length, started);
      this.fail(generation);
      this.resolveFailed(batch, error);
      return;
    }
    this.account(context, batch.length, started);
    const computed = performance.now();
    if (generation !== this.generation) {
      this.resolveFailed(batch, "an earlier batch failed");
      return;
    }
    for (const object of context.pending.values()) {
      if (object.id.startsWith("changeset/")) this.remember(object.id);
      if (written.has(object.id) || this.held.has(object.id) || this.storage.stored?.(object.id) === true) continue;
      written.set(object.id, object);
    }
    const objects = [...written.values()];
    for (const object of objects) this.inflight.set(object.id, object.bytes);
    for (const [name, hash] of overlay.changes) this.speculative.set(name, hash);
    if ((target === TRAIN_PATH || target === ADOPT_PATH) && overlay.changes.size === 0) this.samples.requested = false;
    const flushed = this.writeBatch(objects, overlay.changes, generation);
    const previous = this.chain;
    const commit = (async () => {
      const waited = Date.now();
      await previous;
      await flushed;
      this.totals.commitWaitMs += Date.now() - waited;
      if (generation !== this.generation) throw new Error("an earlier batch failed");
      if (overlay.changes.size > 0) {
        for (const [name, hash] of overlay.changes) this.published.set(name, hash);
        this.totals.refWrites++;
        if (overlay.changes.has(DICTIONARY_REF)) this.totals.trained++;
      }
      for (const object of objects) {
        this.cache.set(object.id, object.bytes);
        this.inflight.delete(object.id);
      }
      if (overlay.changes.size > 0) this.storage.mirror(overlay.changes);
      if (overlay.changes.size > 0) this.onPublish?.(overlay.changes, batch, answers, objects);
      if (this.dictionary() === null && !this.samples.requested) this.sample(objects.filter((object) => object.id.startsWith("blob/") || object.id.startsWith("tree/")).map((object) => [object.id, object.bytes.length]));
    })();
    this.chain = commit.catch(() => {});
    const tracked = commit.then(
      () => {
        const done = performance.now();
        const batched: Batched = { startedMs: started, computedMs: computed, doneMs: done, calls: batch.length };
        this.histograms.compute.addTimes(computed - started, batch.length);
        this.histograms.commit.addTimes(done - computed, batch.length);
        for (let index = 0; index < batch.length; index++) {
          const call = batch[index];
          this.histograms.queue.add(started - call.queuedMs);
          this.histograms.durable.add(done - call.queuedMs);
          call.sink.settle(call, answers[index], batched);
        }
      },
      (error) => {
        this.fail(generation);
        this.resolveFailed(batch, error);
      },
    );
    this.commits.add(tracked);
    this.totals.pipelinedMax = Math.max(this.totals.pipelinedMax, this.commits.size);
    void tracked.finally(() => this.commits.delete(tracked));
  }

  private async writeBatch(objects: Pending[], refs: Map<string, Uint8Array>, generation: number): Promise<void> {
    if (objects.length === 0 && refs.size === 0) return;
    const started = Date.now();
    await this.storage.writeBatch(objects, refs, generation);
    this.totals.putMs += Date.now() - started;
    this.totals.put++;
    this.totals.packs++;
    this.totals.packObjects += objects.length;
    for (const object of objects) this.totals.putBytes += object.bytes.length;
  }

  private remember(id: string): void {
    this.created.add(id);
  }

  private resolveFailed(batch: Queued[], error: unknown): void {
    console.error("edge batch of " + batch.length + " calls failed in " + this.repo + ": " + String(error));
    const answer = unavailable(this.engines, "edge batch failed: " + String(error));
    for (const call of batch) call.sink.settle(call, answer, null);
  }

  private fail(generation: number): void {
    if (generation !== this.generation) return;
    this.generation++;
    this.totals.failedBatches++;
    this.speculative.clear();
    for (const [name, hash] of this.published) this.speculative.set(name, hash);
    this.inflight.clear();
    this.samples.requested = false;
    this.engines().reset();
  }

  private account(context: Context, calls: number, started: number): void {
    this.totals.computeMs += performance.now() - started;
    this.totals.computeMsMax = Math.max(this.totals.computeMsMax, performance.now() - started);
    this.totals.calls += calls;
    this.totals.batches++;
    this.totals.batchMax = Math.max(this.totals.batchMax, calls);
    this.totals.rounds += context.counters.rounds;
    this.totals.chased += context.counters.chased;
    this.totals.fetched += context.counters.fetched;
    this.totals.storeReads += context.counters.storeReads;
    this.totals.storeReadMs += context.counters.storeReadMs;
    this.totals.stepMs += context.counters.stepMs;
  }

  object(id: string): Uint8Array | undefined {
    return this.held.get(id) ?? this.cache.get(id);
  }

  stats(): string {
    const lines = Object.entries(this.totals).map(([key, value]) => "repo_" + key + " " + Math.round(value));
    lines.push("repo_refs " + this.published.size, "repo_cache_objects_max " + this.cache.size, "repo_cache_bytes_max " + this.cache.bytesHeld);
    for (const [phase, histogram] of Object.entries(this.histograms)) lines.push(...histogram.lines("repo_land_" + phase + "_ms"));
    lines.push("repo_cache_hits " + this.cache.hits, "repo_cache_misses " + this.cache.misses, "repo_dictionary " + (this.dictionary() === null ? 0 : 1));
    return lines.join("\n") + "\n";
  }
}
