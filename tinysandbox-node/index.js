const native = require('./native.cjs')

const handle = Symbol('tinysandbox.pools')

/// Resources shared by every sandbox constructed with the same instance.
class Pools {
  constructor(capacity = undefined) {
    if (capacity !== undefined && (capacity === null || typeof capacity !== 'object')) {
      throw new TypeError('pool capacity must be an object')
    }
    this[handle] = native.createPools(capacity)
  }
}

class Sandbox extends native.NativeSandbox {
  constructor(options = undefined) {
    super(normalizeOptions(options))
    this._fs = undefined
  }

  get fs() {
    this._fs ??= new SandboxFs(super.fs)
    return this._fs
  }

  setJsGlobal(name, global) {
    return super.setJsGlobal(name, wrapGlobals({ [name]: global })[name])
  }

  extendJsGlobals(globals) {
    return super.extendJsGlobals(wrapGlobals(globals))
  }

  replaceJsGlobals(globals) {
    return super.replaceJsGlobals(wrapGlobals(globals))
  }
}

async function runConformance(vfsFactory) {
  return native.runConformance(async (quota) => native.createJsVfs(wrapVfs(await vfsFactory(quota))))
}

function normalizeOptions(options) {
  if (!options) return options
  const normalized = { ...options }
  if (options.commands) normalized.commands = wrapCommands(options.commands)
  else delete normalized.commands
  if (options.globals) normalized.globals = wrapGlobals(options.globals)
  else delete normalized.globals
  if (options.fetch) normalized.fetch = wrapFetch(options.fetch)
  else delete normalized.fetch
  if (options.mounts) normalized.mounts = wrapMounts(options.mounts)
  else delete normalized.mounts
  if (options.pools) normalized.pools = poolsHandle(options.pools)
  else delete normalized.pools
  return normalized
}

function poolsHandle(pools) {
  const external = pools?.[handle]
  if (!external) throw new TypeError('pools must be a Pools instance')
  return external
}

function wrapMounts(mounts) {
  return Object.fromEntries(
    Object.entries(mounts).map(([name, mount]) => [
      name,
      mount?.type === 'custom' ? { ...mount, vfs: wrapVfs(mount.vfs) } : mount
    ])
  )
}

function wrapCommands(commands) {
  return Object.fromEntries(
    Object.entries(commands).map(([name, command]) => [
      name,
      async (call, nativeContext) => {
        const host = callbackContext(nativeContext)
        try {
          host.throwIfCancelled()
          const commandCall = {
            ...call,
            deadlineMs: host.context.deadlineMs,
            remainingTimeMs: host.context.remainingTimeMs,
            isCancelled: host.context.isCancelled
          }
          Object.defineProperty(commandCall, 'signal', {
            enumerable: true,
            get: () => host.context.signal
          })
          return normalizeCommandOutput(await command(commandCall))
        } catch (err) {
          return {
            exitCode: 1,
            stderr: Buffer.from(`${err?.message ?? err}\n`)
          }
        } finally {
          host.dispose()
        }
      }
    ])
  )
}

function wrapGlobals(globals) {
  return Object.fromEntries(
    Object.entries(globals).map(([name, global]) => {
      // Names are validated by the native layer, which owns the rules.
      if (typeof global !== 'function') throw new TypeError(`global '${name}' must be a function`)
      return [
        name,
        async (args, nativeContext) => {
          const host = callbackContext(nativeContext)
          try {
            host.throwIfCancelled()
            return { valueJson: serializeJsonValue(await global(args, host.context)) }
          } catch (err) {
            return { error: callbackErrorPayload(err) }
          } finally {
            host.dispose()
          }
        }
      ]
    })
  )
}

function wrapFetch(fetch) {
  if (typeof fetch !== 'function') throw new TypeError('fetch must be a function')
  return async (request, nativeContext) => {
    const host = callbackContext(nativeContext)
    try {
      host.throwIfCancelled()
      return { response: normalizeFetchResponse(await fetch(normalizeFetchRequest(request), host.context)) }
    } catch (err) {
      return { error: callbackErrorPayload(err) }
    } finally {
      host.dispose()
    }
  }
}

function callbackContext(native) {
  let controller = null
  let subscribed = false
  let active = true
  let abortedReason = null

  const abortWith = (reason) => {
    if (abortedReason === null) abortedReason = reason
    if (controller && !controller.signal.aborted) controller.abort(reason)
  }
  const abortCancelled = () => abortWith(new DOMException('Host callback cancelled', 'AbortError'))

  const isCancelled = () => {
    if (native.isCancelled()) abortCancelled()
    return abortedReason !== null
  }

  const getSignal = () => {
    if (controller === null) {
      controller = new AbortController()
      if (abortedReason !== null) {
        controller.abort(abortedReason)
      } else if (native.isCancelled()) {
        abortCancelled()
      }
    }
    if (!subscribed && active && !controller.signal.aborted) {
      subscribed = true
      // Subscribe lazily to the Rust invocation's cancellation state only when
      // the callback actually accesses `context.signal`. Disposing resolves
      // this subscription after settlement; no independent timer survives.
      native.cancelled().then((cancelled) => { if (active && cancelled) abortCancelled() })
    }
    return controller.signal
  }

  return {
    context: Object.freeze({
      get signal() {
        return getSignal()
      },
      deadlineMs: native.deadlineMs ?? null,
      remainingTimeMs: () => {
        isCancelled()
        return native.remainingTimeMs() ?? null
      },
      isCancelled
    }),
    throwIfCancelled: () => {
      if (native.isCancelled()) {
        abortCancelled()
        throw abortedReason
      }
    },
    dispose: () => {
      active = false
      if (subscribed) native.dispose()
      abortWith(new DOMException('Host callback completed', 'AbortError'))
    }
  }
}

function wrapVfs(vfs) {
  const operations = [...vfsOperations, ...['stats', 'abort'].filter((name) => typeof vfs[name] === 'function')]
  if (vfs.abort !== undefined && typeof vfs.abort !== 'function') {
    throw new TypeError('vfs.abort must be a function when supplied')
  }
  return Object.fromEntries(operations.map((name) => [
    name,
    async (request) => {
      try {
        return normalizeVfsResponse(name, await vfs[name](request))
      } catch (err) {
        return { error: errorPayload(err) }
      }
    }
  ]))
}

function serializeJsonValue(value) {
  if (value === null) return 'null'
  const kind = typeof value
  if (kind === 'boolean' || kind === 'string') return JSON.stringify(value)
  if (kind === 'number') {
    if (Number.isFinite(value)) return JSON.stringify(value)
    throw new TypeError('host global return value must contain only finite numbers')
  }
  validateJsonValue(value, new Set())
  return JSON.stringify(value)
}

function validateJsonValue(value, seen) {
  if (value === null) return
  if (typeof value === 'string' || typeof value === 'boolean') return
  if (typeof value === 'number') {
    if (Number.isFinite(value)) return
    throw new TypeError('host global return value must contain only finite numbers')
  }
  if (Array.isArray(value)) {
    if (seen.has(value)) throw new TypeError('host global return value must not contain cycles')
    seen.add(value)
    for (const item of value) validateJsonValue(item, seen)
    seen.delete(value)
    return
  }
  if (typeof value === 'object') {
    const proto = Object.getPrototypeOf(value)
    if (proto !== Object.prototype && proto !== null) {
      throw new TypeError('host global return value must contain only JSON objects, arrays, and scalars')
    }
    if (seen.has(value)) throw new TypeError('host global return value must not contain cycles')
    seen.add(value)
    for (const item of Object.values(value)) validateJsonValue(item, seen)
    seen.delete(value)
    return
  }
  throw new TypeError('host global return value must be JSON-serializable')
}

function normalizeFetchRequest(request) {
  return {
    url: request.url,
    method: request.method,
    headers: normalizeHeaderPairs(request.headers ?? []),
    body: request.body == null ? null : Buffer.from(request.body)
  }
}

function normalizeFetchResponse(response) {
  if (!response || typeof response !== 'object') {
    throw new TypeError('fetch handler must return a response object')
  }
  return {
    status: response.status,
    headers: response.headers === undefined ? undefined : normalizeHeaderPairs(response.headers),
    body: normalizeFetchBody(response.body)
  }
}

function normalizeHeaderPairs(headers) {
  if (!Array.isArray(headers)) throw new TypeError('headers must be an array of [name, value] pairs')
  return headers.map((pair) => {
    if (!Array.isArray(pair) || pair.length !== 2) {
      throw new TypeError('headers must be an array of [name, value] pairs')
    }
    const [name, value] = pair
    if (typeof name !== 'string' || typeof value !== 'string') {
      throw new TypeError('header names and values must be strings')
    }
    return [name, value]
  })
}

function normalizeFetchBody(body) {
  if (body === undefined || body === null) return undefined
  if (typeof body === 'string') return Buffer.from(body, 'utf8')
  return Buffer.from(body)
}

function normalizeCommandOutput(output = {}) {
  return {
    exitCode: output.exitCode ?? 0,
    stdout: output.stdout ? Buffer.from(output.stdout) : undefined,
    stderr: output.stderr ? Buffer.from(output.stderr) : undefined
  }
}

function normalizeVfsResponse(name, response) {
  if (response === undefined || response === null) return {}
  if (response.error) return response
  if (Buffer.isBuffer(response)) return { data: response, bytesRead: response.length }
  if (Array.isArray(response)) return { entries: response }
  if (typeof response === 'number') {
    if (name === 'open') return { handle: response }
    if (name === 'writeAt') return { bytesWritten: response }
  }
  return response
}

function errorPayload(err) {
  return {
    code: normalizeErrnoCode(err?.code),
    message: err?.message ?? String(err)
  }
}

function callbackErrorPayload(err) {
  return {
    code: typeof err?.code === 'string' ? err.code : undefined,
    message: err?.message ?? String(err)
  }
}

function normalizeErrnoCode(code) {
  return errnos.includes(code) ? code : 'EINVAL'
}

const vfsOperations = [
  'stat',
  'readdir',
  'mkdir',
  'rename',
  'unlink',
  'rmdir',
  'open',
  'readAt',
  'writeAt',
  'truncate',
  'close'
]

const errnos = [
  'EBADF',
  'EBUSY',
  'EXDEV',
  'EACCES',
  'EEXIST',
  'EFBIG',
  'EIO',
  'EINVAL',
  'EISDIR',
  'ENOENT',
  'ENOSPC',
  'ENOTDIR',
  'ENOTEMPTY'
]

class SandboxFs {
  constructor(inner) {
    this.inner = inner
  }

  stat(path) {
    return decorateFsPromise(this.inner.stat(path))
  }

  readdir(path) {
    return decorateFsPromise(this.inner.readdir(path))
  }

  mkdir(path) {
    return decorateFsPromise(this.inner.mkdir(path))
  }

  rename(from, to) {
    return decorateFsPromise(this.inner.rename(from, to))
  }

  unlink(path) {
    return decorateFsPromise(this.inner.unlink(path))
  }

  rmdir(path) {
    return decorateFsPromise(this.inner.rmdir(path))
  }

  readFile(path) {
    return decorateFsPromise(this.inner.readFile(path))
  }

  writeFile(path, data) {
    return decorateFsPromise(this.inner.writeFile(path, data))
  }

  appendFile(path, data) {
    return decorateFsPromise(this.inner.appendFile(path, data))
  }

  open(path, mode) {
    return decorateFsPromise(this.inner.open(path, mode))
  }

  readAt(handle, offset, len) {
    return decorateFsPromise(this.inner.readAt(handle, offset, len))
  }

  writeAt(handle, offset, data) {
    return decorateFsPromise(this.inner.writeAt(handle, offset, data))
  }

  truncate(handle, len) {
    return decorateFsPromise(this.inner.truncate(handle, len))
  }

  close(handle) {
    return decorateFsPromise(this.inner.close(handle))
  }

  abort(handle) {
    return decorateFsPromise(this.inner.abort(handle))
  }
}

async function decorateFsPromise(promise) {
  try {
    return await promise
  } catch (err) {
    if (!err || typeof err !== 'object') throw err
    err.code = normalizeNativeErrno(err)
    throw err
  }
}

function normalizeNativeErrno(err) {
  if (errnos.includes(err.code)) return err.code
  const [prefix] = String(err.message ?? '').split(':', 1)
  return errnos.includes(prefix) ? prefix : 'EINVAL'
}

const prompts = Object.freeze({
  overview: native.PROMPT_OVERVIEW,
  shell: native.PROMPT_SHELL,
  builtins: native.PROMPT_BUILTINS,
  jq: native.PROMPT_JQ,
  js: native.PROMPT_JS,
  globals: (names = []) => native.promptGlobals([...names]),
  fetch: native.PROMPT_FETCH,
  sessionEphemeral: native.PROMPT_SESSION_EPHEMERAL,
  sessionPersistent: native.PROMPT_SESSION_PERSISTENT
})

exports.Sandbox = Sandbox
exports.Pools = Pools
exports.runConformance = runConformance
exports.prompts = prompts
