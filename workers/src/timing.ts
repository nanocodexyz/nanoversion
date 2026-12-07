export const HISTOGRAM_BUCKETS = 17;
export const SERVER_TIMING_HEADER = "server-timing";
export const LANE_HEADER = "x-nv-lane";

export interface LandTiming {
  queueMs: number;
  computeMs: number;
  durableMs: number;
  batch: number;
}

export function bucketBound(bucket: number): number {
  if (!(Number.isInteger(bucket) && bucket >= 0 && bucket < HISTOGRAM_BUCKETS)) throw new Error("bucket within HISTOGRAM_BUCKETS");
  return bucket === HISTOGRAM_BUCKETS - 1 ? Infinity : 2 ** bucket;
}

const BUCKET_BOUNDS = Array.from({ length: HISTOGRAM_BUCKETS }, (_, bucket) => bucketBound(bucket));

export class Histogram {
  readonly counts = new Array<number>(HISTOGRAM_BUCKETS).fill(0);
  sumMs = 0;
  maxMs = 0;

  add(ms: number): void {
    this.addTimes(ms, 1);
  }

  addTimes(ms: number, times: number): void {
    const value = ms > 0 ? ms : 0;
    let bucket = 0;
    while (value > BUCKET_BOUNDS[bucket]) bucket++;
    this.counts[bucket] += times;
    this.sumMs += value * times;
    if (value > this.maxMs) this.maxMs = value;
  }

  lines(name: string): string[] {
    const out = this.counts.map((count, bucket) => name + "_le_" + (bucket === HISTOGRAM_BUCKETS - 1 ? "inf" : bucketBound(bucket)) + " " + count);
    out.push(name + "_sum " + Math.round(this.sumMs), name + "_max " + Math.round(this.maxMs));
    return out;
  }
}

export function serverTiming(phases: Record<string, number>): string {
  return Object.entries(phases)
    .map(([name, ms]) => name + ";dur=" + Math.round(ms * 10) / 10)
    .join(", ");
}
