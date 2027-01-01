import { CHUNK_SIZE, type Session, type Status } from './protocol'

export class RequestError extends Error {
  constructor(readonly status: number, message: string) {
    super(message)
  }
}

export async function request(path: string, init: RequestInit = {}) {
  const response = await fetch(`/api${path}`, { ...init, referrerPolicy: 'no-referrer' })
  if (!response.ok) {
    const payload = await response.json().catch(() => ({}))
    throw new RequestError(response.status, payload.error || `Request failed (${response.status}).`)
  }
  return response
}

export const ownerHeaders = (session: Session) => ({ Authorization: `Bearer ${session.owner}` })

export function fingerprint(file: File, signal: AbortSignal, onProgress: (bytes: number) => void) {
  return new Promise<{ hashes: string[], contentId: string }>((resolve, reject) => {
    signal.throwIfAborted()
    const worker = new Worker(new URL('./hash.worker.ts', import.meta.url), { type: 'module' })
    const dispose = () => {
      signal.removeEventListener('abort', abort)
      worker.terminate()
    }
    const abort = () => { dispose(); reject(signal.reason) }
    signal.addEventListener('abort', abort, { once: true })
    worker.onerror = () => { dispose(); reject(new Error('Unable to prepare the file.')) }
    worker.onmessage = ({ data }) => {
      if ('prepared' in data) {
        onProgress(data.prepared)
        return
      }
      dispose()
      if ('error' in data) reject(new Error(data.error))
      else resolve(data)
    }
    worker.postMessage(file)
  })
}

function wait(ms: number, signal: AbortSignal) {
  return new Promise<void>((resolve, reject) => {
    signal.throwIfAborted()
    const timer = setTimeout(() => {
      signal.removeEventListener('abort', abort)
      resolve()
    }, ms)
    const abort = () => { clearTimeout(timer); reject(signal.reason) }
    signal.addEventListener('abort', abort, { once: true })
  })
}

export async function putChunk(session: Session, index: number, chunk: Blob, signal: AbortSignal) {
  for (let attempt = 0; ; attempt++) {
    try {
      await request(`/transfers/${session.id}/chunks/${index}`, {
        method: 'PUT',
        headers: ownerHeaders(session),
        body: chunk,
        signal: AbortSignal.any([signal, AbortSignal.timeout(190_000)]),
      })
      return attempt > 0
    } catch (error) {
      signal.throwIfAborted()
      const transient = !(error instanceof RequestError) || [408, 429, 502, 503, 504].includes(error.status)
      if (!transient || attempt === 4) throw error
      await wait(300 * 2 ** attempt + Math.random() * 100, signal)
    }
  }
}

export function nextConcurrency(current: number, speed: number, previous: number, retried: boolean) {
  if (retried || (previous > 0 && speed < previous * 0.75)) return Math.max(1, current - 1)
  if (previous === 0 || speed > previous * 1.1) return Math.min(3, current + 1)
  return current
}

export async function sendMissing(
  file: File, session: Session, status: Status, signal: AbortSignal,
  onConfirmed: (bytes: number) => void,
) {
  const confirmed = new Set(status.confirmed)
  const missing = Array.from({ length: Math.ceil(file.size / CHUNK_SIZE) }, (_, i) => i)
    .filter(i => !confirmed.has(i))
  let total = status.confirmed_bytes
  let concurrency = 2
  let speed = 0
  const stop = new AbortController()
  const active = AbortSignal.any([signal, stop.signal])
  onConfirmed(total)
  for (let cursor = 0; cursor < missing.length;) {
    const batch = missing.slice(cursor, cursor + concurrency)
    const started = performance.now()
    try {
      const completed = await Promise.all(batch.map(async index => {
        const chunk = file.slice(index * CHUNK_SIZE, (index + 1) * CHUNK_SIZE)
        const retried = await putChunk(session, index, chunk, active)
        total += chunk.size
        onConfirmed(total)
        return { size: chunk.size, retried }
      }))
      const measured = completed.reduce((sum, chunk) => sum + chunk.size, 0) / Math.max(1, performance.now() - started)
      concurrency = nextConcurrency(concurrency, measured, speed, completed.some(chunk => chunk.retried))
      speed = measured
      cursor += batch.length
    } catch (error) {
      stop.abort()
      throw error
    }
  }
}

export async function exclusive<T>(id: string, action: () => Promise<T>) {
  if (!navigator.locks) return action()
  return navigator.locks.request(`parcel:${id}`, { ifAvailable: true }, lock => {
    if (!lock) throw new Error('This transfer is already open in another tab.')
    return action()
  })
}
