import { type LandEvent, type LiveItem, type RepoRecord } from "./api";

export type LiveMessage = { type: "hello"; repo?: string; heads?: Record<string, string>; feed: LandEvent[]; repos?: RepoRecord[] } | { type: "lands"; items: LiveItem[]; repos?: RepoRecord[] };

type Listener = (message: LiveMessage) => void;
type StatusListener = (open: boolean) => void;

const PING_MS = 25000;
const RETRY_MIN_MS = 500;
const RETRY_MAX_MS = 10000;

export class Live {
  private socket: WebSocket | null = null;
  private listeners = new Set<Listener>();
  private statusListeners = new Set<StatusListener>();
  private retry = RETRY_MIN_MS;
  private ping: ReturnType<typeof setInterval> | null = null;
  private closed = false;
  last: LiveMessage | null = null;
  hello: LiveMessage | null = null;
  open = false;

  constructor(private path: string) {
    this.connect();
  }

  private connect(): void {
    if (this.closed) return;
    const url = (location.protocol === "https:" ? "wss://" : "ws://") + location.host + this.path;
    const socket = new WebSocket(url);
    this.socket = socket;
    socket.onopen = () => {
      this.retry = RETRY_MIN_MS;
      this.setOpen(true);
      this.ping = setInterval(() => socket.readyState === WebSocket.OPEN && socket.send("ping"), PING_MS);
    };
    socket.onmessage = (event) => {
      if (typeof event.data !== "string" || event.data === "pong") return;
      const message = JSON.parse(event.data) as LiveMessage;
      if (message.type === "hello") this.hello = message;
      this.last = message;
      for (const listener of this.listeners) listener(message);
    };
    socket.onclose = () => {
      if (this.ping) clearInterval(this.ping);
      this.setOpen(false);
      if (this.closed) return;
      setTimeout(() => this.connect(), this.retry);
      this.retry = Math.min(this.retry * 2, RETRY_MAX_MS);
    };
  }

  private setOpen(open: boolean): void {
    this.open = open;
    for (const listener of this.statusListeners) listener(open);
  }

  on(listener: Listener): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  onStatus(listener: StatusListener): () => void {
    this.statusListeners.add(listener);
    listener(this.open);
    return () => this.statusListeners.delete(listener);
  }

  close(): void {
    this.closed = true;
    this.socket?.close();
  }
}

export class Rate {
  private samples: [number, number][] = [];
  constructor(private windowMs = 10000) {}
  add(count: number): void {
    this.samples.push([Date.now(), count]);
  }
  perSecond(): number {
    const cutoff = Date.now() - this.windowMs;
    while (this.samples.length > 0 && this.samples[0][0] < cutoff) this.samples.shift();
    return this.samples.reduce((sum, [, count]) => sum + count, 0) / (this.windowMs / 1000);
  }
}
