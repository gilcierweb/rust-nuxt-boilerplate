import {
  createError,
  readRawBody,
  setResponseHeader,
  setResponseStatus,
  type H3Event,
} from 'h3'

import {
  BackendHealthProbeExhaustedError,
  createBackendWakeupState,
  isBackendHealthProbeExhaustedError,
  isRenderWakeupError,
  waitForBackendHealthShared,
  type BackendWakeupState,
} from '~~/server/utils/backend-wakeup'

export const BACKEND_REQUEST_MAX_ATTEMPTS = 3

// A cold host boots in tens of seconds and holds the request while it does.
// Aborting early kills the request that would have waited for the boot.
export const BACKEND_COLD_START_TIMEOUT_MS = 90_000

export const BACKEND_PROBE_TIMEOUT_MS = 10_000

// Some edges (Render fronts its free services with a Cloudflare challenge)
// drop requests that present no browser identity, so the wake request never
// reaches the host and the host never boots. The default UA is therefore a
// plain browser string, which any ordinary server ignores.
const BACKEND_BROWSER_USER_AGENT =
  'Mozilla/5.0 (X11; Linux x86_64; rv:158.0) Gecko/20100101 Firefox/158.0'

function withWakeupIdentity(headers: Headers): Headers {
  const next = new Headers(headers)
  if (!next.get('user-agent')) {
    next.set('user-agent', BACKEND_BROWSER_USER_AGENT)
  }
  return next
}

export const BACKEND_FETCH_RETRY_STATUS_CODES = [
  408,
  409,
  425,
  500,
  502,
  503,
  504,
] as const

/**
 * Methods that can be replayed safely: repeating them has the same effect
 * as issuing them once. POST/PATCH are excluded everywhere below.
 */
const IDEMPOTENT_METHODS: ReadonlySet<string> = new Set([
  'GET',
  'HEAD',
  'PUT',
  'DELETE',
  'OPTIONS',
])

function isIdempotentMethod(method: string): boolean {
  return IDEMPOTENT_METHODS.has(method)
}

export type BackendFetchMethod =
  | 'GET'
  | 'HEAD'
  | 'PATCH'
  | 'POST'
  | 'PUT'
  | 'DELETE'
  | 'CONNECT'
  | 'OPTIONS'
  | 'TRACE'

export interface BackendFetchOptions {
  method: BackendFetchMethod
  headers: Headers
  body?: unknown
  credentials?: RequestCredentials
  ignoreResponseError?: boolean
  retry?: number
  retryStatusCodes?: readonly number[]
  timeout?: number
}

export interface BackendRawResponse<T = unknown> {
  status: number
  statusText: string
  headers: Headers
  _data: T
}

export interface BackendRequestContext {
  method: string
  path: string
  backendApiBase?: string
}

export interface BackendUnavailableResponse {
  error: {
    code: 'BACKEND_UNAVAILABLE'
    message: string
    backendUrl?: string
  }
}

function backendHealthUrls(backendApiBase: string): string[] {
  const normalizedBase = backendApiBase.replace(/\/+$/, '')

  // Probe both health bases so a cold Render instance is detected as soon
  // as the process is up (raw liveness, fast) while still allowing the
  // versioned readiness endpoint (DB + Redis) to gate full readiness.
  // The raw liveness endpoint is tried first because it returns 200 the
  // moment the process boots, before dependencies are connected.
  if (/\/api\/v\d+$/i.test(normalizedBase)) {
    const hostRoot = normalizedBase.replace(/\/api\/v\d+$/i, '')
    return [...new Set([`${hostRoot}/health`, `${normalizedBase}/health`])]
  }

  return [`${normalizedBase}/health`]
}

async function fetchBackendRaw<T>(
  targetUrl: string,
  options: BackendFetchOptions,
): Promise<BackendRawResponse<T>> {
  // Replay safety: ofetch's automatic retry must never re-send a
  // non-idempotent request after an ambiguous failure (the backend may
  // already have processed it). Idempotent methods keep the default.
  const retry =
    options.retry ?? (isIdempotentMethod(options.method) ? undefined : 0)
  const response = await $fetch.raw<T>(targetUrl, {
    method: options.method,
    headers: options.headers,
    body: options.body as BodyInit | undefined,
    redirect: 'manual',
    credentials: options.credentials ?? 'include',
    ignoreResponseError: options.ignoreResponseError,
    ...(retry === undefined ? {} : { retry }),
    ...(options.timeout === undefined ? {} : { timeout: options.timeout }),
    retryStatusCodes: options.retryStatusCodes
      ? [...options.retryStatusCodes]
      : [...BACKEND_FETCH_RETRY_STATUS_CODES],
  })

  return response as BackendRawResponse<T>
}

export async function fetchBackendWithRenderWakeupRetry<T = unknown>(
  targetUrl: string,
  backendApiBase: string,
  options: BackendFetchOptions,
  wakeupState: BackendWakeupState = createBackendWakeupState(),
): Promise<BackendRawResponse<T>> {
  let originalAttempt = 0

  while (originalAttempt < BACKEND_REQUEST_MAX_ATTEMPTS) {
    originalAttempt += 1

    try {
      return await fetchBackendRaw<T>(targetUrl, {
        ...options,
        headers: withWakeupIdentity(options.headers),
        timeout: options.timeout ?? BACKEND_COLD_START_TIMEOUT_MS,
      })
    } catch (error) {
      if (!isRenderWakeupError(error)) {
        throw error
      }

      // Ambiguous failure (no response at all: timeout or network error):
      // the backend may already have processed this request, so only
      // idempotent methods may be replayed after the wake-up. A wake-up
      // *response* from the edge proves the request never reached the app,
      // and any method may safely go again.
      const ambiguous = (error as { response?: unknown })?.response === undefined
      if (ambiguous && !isIdempotentMethod(options.method)) {
        throw error
      }

      if (originalAttempt >= BACKEND_REQUEST_MAX_ATTEMPTS) {
        throw error
      }

      if (!wakeupState.healthReady) {
        const healthUrls = backendHealthUrls(backendApiBase)
        await waitForBackendHealthShared(
          async () => {
            let lastResponse: BackendRawResponse<unknown> | undefined
            let lastError: unknown
            for (const healthUrl of healthUrls) {
              try {
                const response = await fetchBackendRaw<unknown>(
                  healthUrl,
                  {
                    method: 'GET',
                    headers: new Headers({
                      accept: 'text/html',
                      'user-agent': BACKEND_BROWSER_USER_AGENT,
                    }),
                    credentials: 'omit',
                    ignoreResponseError: true,
                    retry: 0,
                    retryStatusCodes: [],
                    timeout: BACKEND_PROBE_TIMEOUT_MS,
                  },
                )
                if (response.status === 200) {
                  return response
                }
                lastResponse = response
              } catch (probeError) {
                lastError = probeError
              }
            }
            if (lastResponse) {
              return lastResponse
            }
            throw (lastError instanceof Error
              ? lastError
              : new Error('Backend health probe failed'))
          },
          { budget: wakeupState.healthBudget },
        )
        wakeupState.healthReady = true
      }
    }
  }

  throw new Error('Backend request attempts exhausted')
}

export function mapBackendWakeupExhaustion(
  event: H3Event,
  error: unknown,
  context: BackendRequestContext,
): BackendUnavailableResponse | null {
  if (
    !isRenderWakeupError(error)
    && !isBackendHealthProbeExhaustedError(error)
  ) {
    return null
  }

  console.warn(
    '[proxy] Render backend did not become ready:',
    JSON.stringify({
      event: 'backend_proxy.render_wakeup_timeout',
      method: context.method,
      path: context.path,
      backendApiBase: context.backendApiBase,
    }),
  )
  setResponseStatus(event, 503)
  setResponseHeader(event, 'content-type', 'application/json')
  setResponseHeader(event, 'retry-after', 30)

  return {
    error: {
      code: 'BACKEND_UNAVAILABLE',
      message: 'Backend API unavailable',
    },
  }
}

/**
 * Largest request body the proxy buffers in memory before forwarding.
 * Aligned with the nginx edge cap (`client_max_body_size 100m`): anything
 * larger is already refused there in nginx-fronted deployments, and the
 * frontend proxy must not be the unbounded path around it.
 */
export const BACKEND_PROXY_MAX_BODY_BYTES = 100 * 1024 * 1024

/**
 * Read a proxy request body with a hard size bound. The Node request
 * stream is counted as it arrives, so an oversized (or chunked, hence
 * undeclared) body is refused with 413 instead of being buffered whole.
 * Runtimes without a Node request stream fall back to `readRawBody` plus
 * a length check.
 */
export async function readBackendProxyBody(
  event: H3Event,
  maxBytes: number = BACKEND_PROXY_MAX_BODY_BYTES,
): Promise<Buffer | undefined> {
  const payloadTooLarge = () =>
    createError({ statusCode: 413, statusMessage: 'Payload Too Large' })

  const preset = (event as unknown as { _requestBody?: unknown })._requestBody
  if (Buffer.isBuffer(preset)) {
    if (preset.byteLength > maxBytes) {
      throw payloadTooLarge()
    }
    return preset
  }

  const req = (event as unknown as { node?: { req?: unknown } }).node?.req as
    | AsyncIterable<Buffer | string>
    | undefined
  if (req && typeof req[Symbol.asyncIterator] === 'function') {
    const chunks: Buffer[] = []
    let total = 0
    for await (const chunk of req) {
      const buffer = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
      total += buffer.byteLength
      if (total > maxBytes) {
        throw payloadTooLarge()
      }
      chunks.push(buffer)
    }
    return total === 0 ? undefined : Buffer.concat(chunks, total)
  }

  const body = await readRawBody(event, false)
  if (body && body.byteLength > maxBytes) {
    throw payloadTooLarge()
  }
  return body
}
