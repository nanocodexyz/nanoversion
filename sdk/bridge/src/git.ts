import { spawn } from "node:child_process";
import type { FileKind } from "./codec.ts";

export class GitError extends Error {
  readonly args: string[];
  readonly exitCode: number;
  readonly stderr: string;

  constructor(message: string, opts: { args: string[]; exitCode: number; stderr: string }) {
    super(message);
    this.name = "GitError";
    this.args = opts.args;
    this.exitCode = opts.exitCode;
    this.stderr = opts.stderr;
  }
}

export interface GitRef {
  name: string;
  sha: string;
}

export interface GitCommitMeta {
  sha: string;
  parents: string[];
  authorName: string;
  authorEmail: string;
  authorTimeSec: number;
  committerName: string;
  committerEmail: string;
  committerTimeSec: number;
  message: string;
}

export interface GitTreeFile {
  path: string;
  mode: string;
  kind: FileKind;
  sha: string;
}

export type GitDiffEntry =
  | { op: "put"; path: string; mode: string; kind: FileKind; sha: string }
  | { op: "delete"; path: string };

export interface GitMktreeEntry {
  mode: string;
  type: "blob" | "tree";
  sha: string;
  name: string;
}

export interface GitCommitTreeOptions {
  treeSha: string;
  parents: string[];
  authorName: string;
  authorEmail: string;
  authorDate: string;
  committerName?: string;
  committerEmail?: string;
  committerDate?: string;
  message: string;
}

export interface GitPushOptions {
  force?: boolean;
  forceWithLease?: string;
}

export interface GitRepoOptions {
  gitDir: string;
  gitBinary?: string;
  env?: Record<string, string | undefined>;
}

const ZERO_SHA = "0000000000000000000000000000000000000000";
const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder("utf-8", { fatal: false });

export function fileKindToGitMode(kind: FileKind): string {
  if (kind === "exec") return "100755";
  if (kind === "link") return "120000";
  return "100644";
}

export function gitModeToFileKind(mode: string): FileKind {
  if (mode === "100755") return "exec";
  if (mode === "120000") return "link";
  if (mode === "100644" || mode === "100664") return "file";
  throw new Error(`unsupported git file mode: ${mode}`);
}

function concatUint8(chunks: Uint8Array[]): Uint8Array {
  let total = 0;
  for (const chunk of chunks) total += chunk.length;
  const out = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.length;
  }
  return out;
}

interface ExecResult {
  exitCode: number;
  stdout: Uint8Array;
  stderr: string;
}

export class GitRepo {
  readonly gitDir: string;
  private readonly gitBinary: string;
  private readonly baseEnv: Record<string, string | undefined>;

  constructor(options: GitRepoOptions | string) {
    const opts = typeof options === "string" ? { gitDir: options } : options;
    this.gitDir = opts.gitDir;
    this.gitBinary = opts.gitBinary ?? "git";
    this.baseEnv = opts.env ?? {};
  }

  private execRaw(
    args: string[],
    opts?: { stdin?: Uint8Array; env?: Record<string, string | undefined> },
  ): Promise<ExecResult> {
    const fullArgs = ["-C", this.gitDir, ...args];
    const env: Record<string, string | undefined> = {
      ...process.env,
      GIT_TERMINAL_PROMPT: "0",
      ...this.baseEnv,
      ...opts?.env,
    };

    return new Promise((resolve, reject) => {
      const child = spawn(this.gitBinary, fullArgs, {
        env,
        stdio: ["pipe", "pipe", "pipe"],
      });

      const stdoutChunks: Uint8Array[] = [];
      const stderrChunks: Uint8Array[] = [];

      child.stdout.on("data", (chunk: Buffer | Uint8Array) => {
        stdoutChunks.push(chunk instanceof Uint8Array ? chunk : new Uint8Array(chunk));
      });
      child.stderr.on("data", (chunk: Buffer | Uint8Array) => {
        stderrChunks.push(chunk instanceof Uint8Array ? chunk : new Uint8Array(chunk));
      });
      child.on("error", (err) => {
        reject(err);
      });
      child.on("close", (code) => {
        resolve({
          exitCode: code ?? 1,
          stdout: concatUint8(stdoutChunks),
          stderr: textDecoder.decode(concatUint8(stderrChunks)),
        });
      });

      if (opts?.stdin !== undefined && opts.stdin.length > 0) {
        child.stdin.write(opts.stdin);
      }
      child.stdin.end();
    });
  }

  private async exec(
    args: string[],
    opts?: { stdin?: Uint8Array; env?: Record<string, string | undefined> },
  ): Promise<Uint8Array> {
    const res = await this.execRaw(args, opts);
    if (res.exitCode !== 0) {
      throw new GitError(
        `git ${args.join(" ")} failed (exit ${res.exitCode}): ${res.stderr.trim()}`,
        { args, exitCode: res.exitCode, stderr: res.stderr },
      );
    }
    return res.stdout;
  }

  async revParse(ref: string): Promise<string | null> {
    const res = await this.execRaw(["rev-parse", "--verify", "--quiet", ref]);
    if (res.exitCode !== 0) return null;
    const sha = textDecoder.decode(res.stdout).trim();
    return sha.length > 0 ? sha : null;
  }

  async revParseCommit(ref: string): Promise<string | null> {
    return this.revParse(`${ref}^{commit}`);
  }

  async showRef(pattern?: string): Promise<GitRef[]> {
    const args = ["show-ref"];
    if (pattern) args.push(pattern);
    const res = await this.execRaw(args);
    if (res.exitCode === 1 && res.stdout.length === 0) return [];
    if (res.exitCode !== 0) {
      throw new GitError(`git show-ref failed: ${res.stderr.trim()}`, {
        args,
        exitCode: res.exitCode,
        stderr: res.stderr,
      });
    }
    const text = textDecoder.decode(res.stdout).trim();
    if (!text) return [];
    return text.split("\n").map((line) => {
      const space = line.indexOf(" ");
      return { sha: line.slice(0, space), name: line.slice(space + 1) };
    });
  }

  async forEachRef(prefix?: string): Promise<GitRef[]> {
    const args = ["for-each-ref", "--format=%(objectname)%00%(refname)"];
    if (prefix) args.push(prefix);
    const stdout = await this.exec(args);
    const text = textDecoder.decode(stdout);
    if (!text) return [];
    const refs: GitRef[] = [];
    for (const line of text.split("\n")) {
      if (!line) continue;
      const nul = line.indexOf("\0");
      if (nul < 0) continue;
      refs.push({ sha: line.slice(0, nul), name: line.slice(nul + 1) });
    }
    return refs;
  }

  async isAncestor(ancestor: string, descendant: string): Promise<boolean> {
    const res = await this.execRaw(["merge-base", "--is-ancestor", ancestor, descendant]);
    if (res.exitCode === 0) return true;
    if (res.exitCode === 1) return false;
    throw new GitError(`git merge-base --is-ancestor failed: ${res.stderr.trim()}`, {
      args: ["merge-base", "--is-ancestor", ancestor, descendant],
      exitCode: res.exitCode,
      stderr: res.stderr,
    });
  }

  async mergeBase(a: string, b: string): Promise<string | null> {
    const res = await this.execRaw(["merge-base", a, b]);
    if (res.exitCode === 1) return null;
    if (res.exitCode !== 0) {
      throw new GitError(`git merge-base failed: ${res.stderr.trim()}`, {
        args: ["merge-base", a, b],
        exitCode: res.exitCode,
        stderr: res.stderr,
      });
    }
    const sha = textDecoder.decode(res.stdout).trim();
    return sha || null;
  }

  private parseCommitRecord(record: string): GitCommitMeta {
    const fields: string[] = [];
    let start = 0;
    for (let i = 0; i < 8; i++) {
      const sep = record.indexOf("\x1f", start);
      if (sep < 0) {
        throw new Error(`malformed git commit record: expected 9 fields`);
      }
      fields.push(record.slice(start, sep));
      start = sep + 1;
    }
    const message = record.slice(start);
    const parentsRaw = fields[1]!.trim();
    return {
      sha: fields[0]!,
      parents: parentsRaw ? parentsRaw.split(" ") : [],
      authorName: fields[2]!,
      authorEmail: fields[3]!,
      authorTimeSec: Number.parseInt(fields[4]!, 10) || 0,
      committerName: fields[5]!,
      committerEmail: fields[6]!,
      committerTimeSec: Number.parseInt(fields[7]!, 10) || 0,
      message,
    };
  }

  async readCommit(sha: string): Promise<GitCommitMeta> {
    const format = "%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%cn%x1f%ce%x1f%ct%x1f%B";
    const stdout = await this.exec(["log", "-n", "1", "-z", `--format=${format}`, sha]);
    const text = textDecoder.decode(stdout);
    const nul = text.indexOf("\0");
    const record = nul >= 0 ? text.slice(0, nul) : text;
    return this.parseCommitRecord(record);
  }

  async logRange(
    fromExclusive: string | null,
    toInclusive: string,
    opts?: { firstParent?: boolean },
  ): Promise<GitCommitMeta[]> {
    const format = "%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%cn%x1f%ce%x1f%ct%x1f%B";
    const range = fromExclusive ? `${fromExclusive}..${toInclusive}` : toInclusive;
    const args = ["log", "--reverse", "-z", `--format=${format}`];
    if (opts?.firstParent ?? true) {
      args.push("--first-parent");
    } else {
      args.push("--topo-order");
    }
    args.push(range);

    const stdout = await this.exec(args);
    if (stdout.length === 0) return [];
    const text = textDecoder.decode(stdout);
    const records = text.split("\0");
    const commits: GitCommitMeta[] = [];
    for (const rec of records) {
      if (!rec) continue;
      commits.push(this.parseCommitRecord(rec));
    }
    return commits;
  }

  async lsTree(rev: string): Promise<GitTreeFile[]> {
    const stdout = await this.exec(["ls-tree", "-r", "-z", rev]);
    if (stdout.length === 0) return [];
    const text = textDecoder.decode(stdout);
    const entries = text.split("\0");
    const files: GitTreeFile[] = [];
    for (const entry of entries) {
      if (!entry) continue;
      const tab = entry.indexOf("\t");
      if (tab < 0) continue;
      const header = entry.slice(0, tab);
      const path = entry.slice(tab + 1);
      const parts = header.split(" ");
      const mode = parts[0]!;
      const type = parts[1]!;
      const sha = parts[2]!;
      if (type !== "blob" || mode === "160000") continue;
      files.push({
        path,
        mode,
        kind: gitModeToFileKind(mode),
        sha,
      });
    }
    return files;
  }

  async diffTree(fromSha: string | null, toSha: string): Promise<GitDiffEntry[]> {
    if (fromSha === null) {
      const files = await this.lsTree(toSha);
      return files.map((file) => ({
        op: "put" as const,
        path: file.path,
        mode: file.mode,
        kind: file.kind,
        sha: file.sha,
      }));
    }

    const stdout = await this.exec([
      "diff-tree",
      "-r",
      "--no-renames",
      "--no-commit-id",
      "-z",
      fromSha,
      toSha,
    ]);
    if (stdout.length === 0) return [];
    const text = textDecoder.decode(stdout);
    const tokens = text.split("\0");
    const changes: GitDiffEntry[] = [];
    let index = 0;
    while (index < tokens.length) {
      const meta = tokens[index]!;
      if (!meta) {
        index++;
        continue;
      }
      const path = tokens[index + 1];
      if (path === undefined) break;
      index += 2;

      const trimmed = meta.startsWith(":") ? meta.slice(1) : meta;
      const parts = trimmed.split(" ");
      const oldMode = parts[0]!;
      const newMode = parts[1]!;
      const newSha = parts[3]!;
      const status = parts[4]!;

      if (status === "D") {
        if (oldMode === "160000") continue;
        changes.push({ op: "delete", path });
      } else if (status === "A" || status === "M" || status === "T") {
        if (newMode === "160000") {
          if (oldMode !== "000000" && oldMode !== "160000") {
            changes.push({ op: "delete", path });
          }
          continue;
        }
        changes.push({
          op: "put",
          path,
          mode: newMode,
          kind: gitModeToFileKind(newMode),
          sha: newSha,
        });
      }
    }
    return changes;
  }

  async catFileBlob(sha: string): Promise<Uint8Array> {
    return this.exec(["cat-file", "blob", sha]);
  }

  async catFileBatch(shas: string[]): Promise<Map<string, Uint8Array>> {
    const result = new Map<string, Uint8Array>();
    const unique = Array.from(new Set(shas));
    if (unique.length === 0) return result;

    const stdin = textEncoder.encode(unique.join("\n") + "\n");
    const stdout = await this.exec(["cat-file", "--batch"], { stdin });

    let offset = 0;
    for (const wanted of unique) {
      let newline = offset;
      while (newline < stdout.length && stdout[newline] !== 0x0a) {
        newline++;
      }
      if (newline >= stdout.length) {
        throw new Error(`unexpected EOF parsing git cat-file --batch for ${wanted}`);
      }
      const header = textDecoder.decode(stdout.subarray(offset, newline));
      offset = newline + 1;
      const parts = header.split(" ");
      if (parts[1] === "missing") {
        throw new Error(`git blob missing: ${wanted}`);
      }
      const size = Number.parseInt(parts[2]!, 10);
      if (!Number.isInteger(size) || size < 0 || offset + size > stdout.length) {
        throw new Error(`invalid git cat-file --batch size for ${wanted}: ${header}`);
      }
      result.set(wanted, stdout.slice(offset, offset + size));
      offset += size + 1; // skip trailing LF
    }

    return result;
  }

  async hashObject(bytes: Uint8Array): Promise<string> {
    const stdout = await this.exec(["hash-object", "-w", "--stdin"], { stdin: bytes });
    return textDecoder.decode(stdout).trim();
  }

  async mktree(entries: GitMktreeEntry[]): Promise<string> {
    if (entries.length === 0) {
      const stdout = await this.exec(["mktree", "-z"], { stdin: new Uint8Array(0) });
      return textDecoder.decode(stdout).trim();
    }
    const payload = entries
      .map((entry) => `${entry.mode} ${entry.type} ${entry.sha}\t${entry.name}\0`)
      .join("");
    const stdout = await this.exec(["mktree", "-z"], { stdin: textEncoder.encode(payload) });
    return textDecoder.decode(stdout).trim();
  }

  async commitTree(opts: GitCommitTreeOptions): Promise<string> {
    const args = ["commit-tree", opts.treeSha];
    for (const parent of opts.parents) {
      args.push("-p", parent);
    }
    const env: Record<string, string> = {
      GIT_AUTHOR_NAME: opts.authorName,
      GIT_AUTHOR_EMAIL: opts.authorEmail,
      GIT_AUTHOR_DATE: opts.authorDate,
      GIT_COMMITTER_NAME: opts.committerName ?? opts.authorName,
      GIT_COMMITTER_EMAIL: opts.committerEmail ?? opts.authorEmail,
      GIT_COMMITTER_DATE: opts.committerDate ?? opts.authorDate,
    };
    const stdout = await this.exec(args, {
      stdin: textEncoder.encode(opts.message),
      env,
    });
    return textDecoder.decode(stdout).trim();
  }

  async updateRef(refName: string, newSha: string, oldSha?: string | null): Promise<void> {
    const args = ["update-ref", refName, newSha];
    if (oldSha === null) {
      args.push(ZERO_SHA);
    } else if (oldSha !== undefined) {
      args.push(oldSha);
    }
    await this.exec(args);
  }

  async fetch(remote: string, refspec?: string): Promise<void> {
    const args = ["fetch", remote];
    if (refspec) args.push(refspec);
    await this.exec(args);
  }

  async push(remote: string, refspec: string, opts?: GitPushOptions): Promise<void> {
    const args = ["push"];
    if (opts?.forceWithLease) {
      args.push(`--force-with-lease=${opts.forceWithLease}`);
    } else if (opts?.force) {
      args.push("--force");
    }
    args.push(remote, refspec);
    await this.exec(args);
  }
}
