import type {
  CommandTiming,
  DirEntryJs,
  ExecResult,
  FileStat,
  NativeSandbox,
  OpenModeJs,
  SandboxFs,
  SandboxStats,
  VfsStatsJs
} from './native'

export type {
  CommandTiming,
  DirEntryJs,
  ExecResult,
  FileStat,
  OpenModeJs,
  SandboxFs,
  SandboxStats,
  VfsStatsJs
}

// The facade adapts callback arguments and return values at the native boundary.
export interface Sandbox extends Omit<NativeSandbox, 'setJsGlobal' | 'extendJsGlobals' | 'replaceJsGlobals'> {}
export declare class Sandbox {
  constructor(options?: SandboxOptions | null)
  get fs(): SandboxFs
  stats(): Promise<SandboxStats>
  /**
   * Binds one host function, replacing any global under that exact name.
   * Visible to `js` commands that start after the call returns; one already
   * running keeps the set it started with.
   */
  setJsGlobal(name: string, global: JsGlobal): void
  /**
   * Adds host functions to the ones already bound, replacing any that share an
   * exact name and leaving the rest untouched.
   */
  extendJsGlobals(globals: Record<string, JsGlobal>): void
  /**
   * Replaces every host global with this set, dropping the ones it does not
   * name, including globals bound in the constructor. The set is validated
   * before it lands, so a rejected one leaves the live globals untouched.
   */
  replaceJsGlobals(globals: Record<string, JsGlobal>): void
  /** Removes a host global, reporting whether it was bound. */
  removeJsGlobal(name: string): boolean
  /** The names currently bound as host globals, in sorted order. */
  jsGlobalNames(): Array<string>
}

/**
 * Resources shared by every sandbox constructed with the same instance:
 * guest worker threads, open handles, and blocking filesystem dispatch.
 *
 * `LimitsOptions` bounds one execution; this bounds what executions contend
 * for across sandboxes. Sandboxes built without a `Pools` share one
 * process-wide default, so a host isolating tenants from each other should
 * give each tenant its own instance.
 */
export declare class Pools {
  constructor(capacity?: PoolCapacityOptions | null)
}

export interface PoolCapacityOptions {
  /** Concurrent `jq` guests. Each holds an OS thread while it evaluates. */
  jqWorkers?: number
  /** Concurrent `js` guests. Each holds an OS thread while it evaluates. */
  jsWorkers?: number
  /** Concurrent blocking VFS operations dispatched to the blocking pool. */
  blockingVfsWorkers?: number
  /** Open file handles held at once across every sharing sandbox. */
  openFiles?: number
  /** Threads that release handles a cancelled execution abandoned. */
  cleanupThreads?: number
}

export interface SandboxOptions {
  limits?: LimitsOptions
  /** Resources shared with every other sandbox built from the same instance. */
  pools?: Pools
  env?: Record<string, string>
  cwd?: string
  persistSession?: boolean
  commands?: Record<string, JsCommand>
  /**
   * Commands removed after registration; e.g. ["jq"] to disable the jq command.
   * Naming a command that is not registered throws, so a typo cannot leave the
   * capability enabled.
   */
  disabledCommands?: Array<string>
  /**
   * Host functions bound into the sandboxed JavaScript global scope. Each key
   * is a dotted path: `search` becomes `globalThis.search`, `tools.search`
   * becomes `globalThis.tools.search`.
   */
  globals?: Record<string, JsGlobal>
  jsPrelude?: string
  fetch?: JsFetch
  /** Static top-level filesystem mounts. Replaces the default in-memory workspace when present. */
  mounts?: Record<string, MountOptions>
}

export type MountOptions =
  | ({ type: 'memory' } & MemoryVfsOptions)
  | ({ type: 'local' } & LocalVfsOptions)
  | ({ type: 's3' } & S3VfsOptions)
  | { type: 'custom', vfs: JsVfs }

export interface MemoryVfsOptions {
  /** Storage limits. Unset fields are unlimited. */
  quota?: VfsQuotaOptions
}

export interface VfsQuotaOptions {
  maxBytes?: number
  maxFiles?: number
  maxFileSize?: number
}

/**
 * Backs the sandbox filesystem with a directory on the host (Unix only).
 *
 * Paths within the mount resolve strictly beneath the root: `..` is clamped at
 * the virtual sandbox root and symlinks are never followed. The directory must exist and
 * should be dedicated to the sandbox; existing regular files and directories
 * are visible inside and count toward the quota.
 */
export interface LocalVfsOptions {
  /** Existing host directory that becomes this mount's root. */
  root: string
  /** Storage limits. Unset fields are unlimited. */
  quota?: VfsQuotaOptions
}

/**
 * Exposes one S3 bucket/key prefix as a read-write mount root.
 *
 * Region and credentials use the AWS SDK default provider chains when they
 * are omitted. Endpoint and path-style overrides support compatible services.
 *
 * S3 has no partial-object update, so a writable handle stages its contents
 * and lands them as one object operation when the handle closes. Writes become
 * visible to other handles and other readers at that point, not before.
 */
export interface S3VfsOptions {
  /** Bucket containing the exposed objects. */
  bucket: string
  /** Key prefix exposed at the mount root. Leading/trailing slashes are normalized. */
  prefix?: string
  /**
   * Rejects every write and path mutation with EACCES. Defaults to false.
   *
   * Credentials remain the enforcing boundary; this only stops the mount from
   * issuing mutating requests with a client that would accept them.
   */
  readOnly?: boolean
  /**
   * Ceiling on bytes staged in memory to modify an existing object, 32 MiB by
   * default. Modifying an object reads it, applies the writes, and puts it
   * back, so its whole body is held in memory. Longer objects fail with EFBIG
   * and must be rewritten instead. Zero removes the limit. Forward-only writes
   * that replace an object stream through a multipart upload and ignore it.
   */
  maxEditBytes?: number
  /**
   * Allows renaming a directory by copying and deleting every key beneath it,
   * enabled by default. S3 has no atomic directory rename: it costs two
   * requests per key, and an interrupted rename leaves keys under both
   * prefixes. When false, renaming a directory fails with EXDEV.
   */
  directoryRename?: boolean
  /**
   * Guards writes with If-Match and If-None-Match preconditions so a concurrent
   * replacement fails instead of being silently overwritten. Enabled by
   * default; disable only for a service that rejects conditional writes.
   */
  conditionalWrites?: boolean
  /** AWS region override. */
  region?: string
  /** S3-compatible service endpoint override. */
  endpointUrl?: string
  /** Force path-style bucket addressing. */
  forcePathStyle?: boolean
  /** Explicit credentials; omit to use the AWS SDK default provider chain. */
  credentials?: {
    accessKeyId: string
    secretAccessKey: string
    sessionToken?: string
  }
}

export interface LimitsOptions {
  /** Milliseconds; must be finite and non-negative. */
  wallTimeMs?: number
  /** Byte counts must be non-negative integers at or below Number.MAX_SAFE_INTEGER. */
  stdoutBytes?: number
  stderrBytes?: number
  maxCommands?: number
  /** Maximum source bytes admitted before shell parsing (default 1 MiB). */
  shellInputBytes?: number
  /** Maximum bytes materialized by whole-file and host command input/output operations (default 8 MiB). */
  hostInputBytes?: number
  /** Maximum simultaneously open files per exec (default 1024). */
  maxOpenFiles?: number
  /** Maximum normalized path depth (default and hard ceiling 256). */
  maxPathDepth?: number
  /** Maximum bytes retained by tail (default 8 MiB). */
  tailInputBytes?: number
  sortInputBytes?: number
  /** Maximum total bytes accepted by jq across stdin and file operands. */
  jqInputBytes?: number
  /** Maximum jq guest linear memory in bytes (default 64 MiB). */
  jqMemoryBytes?: number
  wasmMemoryBytes?: number
  fetchResponseBytes?: number
}

/** Trusted host callback; buffered input and output are capped by hostInputBytes.
 * Already-running callbacks may outlive an exec timeout. */
export type JsCommand = (call: CommandCall) => Promise<CommandOutput> | CommandOutput

export interface HostContext {
  /** Aborts when this callback settles, its deadline expires, or its execution is cancelled. */
  readonly signal: AbortSignal
  /** Approximate Unix timestamp for display; use remainingTimeMs for monotonic budgeting. */
  readonly deadlineMs: number | null
  remainingTimeMs(): number | null
  /** Also refreshes the signal synchronously, useful for cooperative CPU loops. */
  isCancelled(): boolean
}

export interface CommandCall extends HostContext {
  args: Array<string>
  env: Record<string, string>
  cwd: string
  stdin: Buffer
}

export interface CommandOutput {
  exitCode?: number
  stdout?: Buffer | Uint8Array | string
  stderr?: Buffer | Uint8Array | string
}

/** Host function bound into the JavaScript global scope, invoked asynchronously as await name(args). */
export type JsGlobal = (args: unknown, context: HostContext) => Promise<JsonValue> | JsonValue

export type JsonValue =
  | null
  | boolean
  | number
  | string
  | Array<JsonValue>
  | { [key: string]: JsonValue }

/** Host transport used by sandboxed JavaScript fetch(). */
export type JsFetch = (request: FetchRequest, context: HostContext) => Promise<FetchResponse> | FetchResponse

export interface FetchRequest {
  url: string
  method: string
  headers: Array<[string, string]>
  body: Buffer | null
}

export interface FetchResponse {
  status: number
  headers?: Array<[string, string]>
  body?: Buffer | string
}

export interface JsVfs {
  stat(request: VfsRequest): Promise<VfsResponse> | VfsResponse
  readdir(request: VfsRequest): Promise<Array<DirEntryJs> | VfsResponse> | Array<DirEntryJs> | VfsResponse
  mkdir(request: VfsRequest): Promise<VfsResponse | void> | VfsResponse | void
  rename(request: VfsRequest): Promise<VfsResponse | void> | VfsResponse | void
  unlink(request: VfsRequest): Promise<VfsResponse | void> | VfsResponse | void
  rmdir(request: VfsRequest): Promise<VfsResponse | void> | VfsResponse | void
  open(request: VfsRequest): Promise<number | VfsResponse> | number | VfsResponse
  readAt(request: VfsRequest): Promise<Buffer | VfsResponse> | Buffer | VfsResponse
  writeAt(request: VfsRequest): Promise<number | VfsResponse> | number | VfsResponse
  truncate(request: VfsRequest): Promise<VfsResponse | void> | VfsResponse | void
  close(request: VfsRequest): Promise<VfsResponse | void> | VfsResponse | void
  /** Discard staged writes and consume the handle; defaults to close when omitted. */
  abort?(request: VfsRequest): Promise<VfsResponse | void> | VfsResponse | void
  stats?(request: VfsRequest): Promise<VfsResponse> | VfsResponse
}

export interface VfsRequest {
  path?: string
  from?: string
  to?: string
  mode?: OpenModeJs
  handle?: number
  /** Handle, offset, and len values must be safe JS integers. */
  offset?: number
  len?: number
  data?: Buffer
}

export interface VfsResponse {
  fileType?: 'file' | 'directory'
  len?: number
  entries?: Array<DirEntryJs>
  handle?: number
  bytesRead?: number
  bytesWritten?: number
  data?: Buffer
  usedBytes?: number
  fileCount?: number
  error?: VfsCallbackError
}

export interface VfsCallbackError {
  /** Unknown codes are treated as EINVAL by the native adapter. */
  code?: VfsErrno
  message?: string
}

export type VfsErrno =
  | 'EBADF'
  | 'EBUSY'
  | 'EXDEV'
  | 'EACCES'
  | 'EEXIST'
  | 'EFBIG'
  | 'EIO'
  | 'EINVAL'
  | 'EISDIR'
  | 'ENOENT'
  | 'ENOSPC'
  | 'ENOTDIR'
  | 'ENOTEMPTY'

/**
 * Prompt chunks for agent system prompts. Each chunk is a short,
 * self-contained block describing one part of the sandbox; pick the chunks
 * that match your sandbox configuration and join them with blank lines.
 *
 * Skip `fetch` when no fetch handler is set, and add `globals(names)` when
 * host globals are registered. Include exactly one of `sessionEphemeral` or
 * `sessionPersistent` depending on the `persistSession` option.
 */
export declare const prompts: {
  /** What the environment is and its hard boundaries. */
  readonly overview: string
  /** The supported shell subset and what fails to parse. */
  readonly shell: string
  /** The available commands (the `js` command is introduced by `js`). */
  readonly builtins: string
  /** The supported jq CLI subset. */
  readonly jq: string
  /** The `js` command and its Node-compatible runtime, including the fs API. */
  readonly js: string
  /** Host globals bound into sandboxed JavaScript, listing the given names. */
  readonly globals: (names?: readonly string[]) => string
  /** The fetch capability inside sandboxed JavaScript. */
  readonly fetch: string
  /** Session behavior with the default per-exec cwd/env reset. */
  readonly sessionEphemeral: string
  /** Session behavior when `persistSession` is enabled. */
  readonly sessionPersistent: string
}

export declare function runConformance(
  vfsFactory: (quota: VfsQuota) => JsVfs | Promise<JsVfs>
): Promise<{ ok: true; snapshots: 'unsupported' }>

export interface VfsQuota {
  maxBytes: number
  maxFiles: number
  maxFileSize: number
}
