import { Readable } from 'node:stream'

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ofetch } from 'ofetch'

import {
  fetchBackendWithRenderWakeupRetry,
  readBackendProxyBody,
} from '../../../../server/utils/backend-proxy-fetch'
import { createBackendWakeupState } from '../../../../server/utils/backend-wakeup'

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

function platformRateLimitResponse(): Response {
  return new Response('Too Many Requests', {
    status: 429,
    headers: { 'content-type': 'text/plain; charset=utf-8' },
  })
}

function installOfetch(fakeFetch: typeof globalThis.fetch): void {
  const fetchInstance = ofetch.create({}, { fetch: fakeFetch })
  vi.stubGlobal('$fetch', fetchInstance)
}

describe('fetchBackendWithRenderWakeupRetry with real ofetch', () => {
  beforeEach(() => {
    vi.useFakeTimers()
  })

  afterEach(() => {
    vi.useRealTimers()
    vi.unstubAllGlobals()
  })

  it('preserves the automatic ofetch retry for an eligible non-429 failure', async () => {
    const requestedUrls: string[] = []
    const fakeFetch = vi.fn(async (request: RequestInfo | URL) => {
      requestedUrls.push(String(request))
      if (requestedUrls.length === 1) {
        return jsonResponse(503, { status: 'unavailable' })
      }

      return jsonResponse(200, { status: 'ok' })
    })
    installOfetch(fakeFetch as typeof globalThis.fetch)

    const responsePromise = fetchBackendWithRenderWakeupRetry(
      'https://backend.example/api/v1/items',
      'https://backend.example/api/v1',
      {
        method: 'GET',
        headers: new Headers({ accept: 'application/json' }),
      },
    )
    await vi.runAllTimersAsync()
    const response = await responsePromise

    expect(requestedUrls).toEqual([
      'https://backend.example/api/v1/items',
      'https://backend.example/api/v1/items',
    ])
    expect(response.status).toBe(200)
  })

  it('does not retry or probe for a JSON 429 without rate-limit headers', async () => {
    const requestedUrls: string[] = []
    const fakeFetch = vi.fn(async (request: RequestInfo | URL) => {
      requestedUrls.push(String(request))
      return jsonResponse(429, {
        error: {
          code: 'RATE_LIMITED',
          message: 'Rate limit exceeded',
        },
      })
    })
    installOfetch(fakeFetch as typeof globalThis.fetch)

    await expect(fetchBackendWithRenderWakeupRetry(
      'https://backend.example/api/v1/items',
      'https://backend.example/api/v1',
      {
        method: 'GET',
        headers: new Headers({ accept: 'application/json' }),
      },
    )).rejects.toMatchObject({
      response: {
        status: 429,
      },
    })

    expect(requestedUrls).toEqual([
      'https://backend.example/api/v1/items',
    ])
  })

  it('uses one readiness cycle and reuses it for later fallback candidates', async () => {
    const requestedUrls: string[] = []
    const attemptsByUrl = new Map<string, number>()
    const fakeFetch = vi.fn(async (request: RequestInfo | URL) => {
      const url = String(request)
      requestedUrls.push(url)
      const attempt = (attemptsByUrl.get(url) ?? 0) + 1
      attemptsByUrl.set(url, attempt)

      if (url === 'https://backend.example/health' || url === 'https://backend.example/api/v1/health') {
        return jsonResponse(200, { status: 'ok' })
      }

      if (attempt === 1) {
        return platformRateLimitResponse()
      }

      return jsonResponse(200, { status: 'ok' })
    })
    installOfetch(fakeFetch as typeof globalThis.fetch)
    const wakeupState = createBackendWakeupState()
    const requestOptions = {
      method: 'GET' as const,
      headers: new Headers({ accept: 'application/json' }),
    }

    const firstCandidatePromise = fetchBackendWithRenderWakeupRetry(
      'https://backend.example/api/v1/items',
      'https://backend.example/api/v1',
      requestOptions,
      wakeupState,
    )
    await vi.runAllTimersAsync()
    await firstCandidatePromise

    const fallbackCandidatePromise = fetchBackendWithRenderWakeupRetry(
      'https://backup.example/api/v1/items',
      'https://backup.example/api/v1',
      requestOptions,
      wakeupState,
    )
    await vi.runAllTimersAsync()
    await fallbackCandidatePromise

    expect(requestedUrls).toEqual([
      'https://backend.example/api/v1/items',
      'https://backend.example/health',
      'https://backend.example/api/v1/items',
      'https://backup.example/api/v1/items',
      'https://backup.example/api/v1/items',
    ])
  })

  it('does not replay a non-idempotent request after an ambiguous wakeup failure', async () => {
    const requestedUrls: string[] = []
    const fakeFetch = vi.fn(async (request: RequestInfo | URL) => {
      const url = String(request)
      requestedUrls.push(url)
      if (url.endsWith('/items')) {
        throw new TypeError('fetch failed')
      }
      return jsonResponse(200, { status: 'ok' })
    })
    installOfetch(fakeFetch as typeof globalThis.fetch)

    // No response came back (timeout/network): the backend may already
    // have processed this POST, so replaying it could duplicate the effect.
    await expect(fetchBackendWithRenderWakeupRetry(
      'https://backend.example/api/v1/items',
      'https://backend.example/api/v1',
      {
        method: 'POST',
        headers: new Headers({ accept: 'application/json' }),
        body: '{}',
      },
    )).rejects.toThrow()

    expect(requestedUrls).toEqual([
      'https://backend.example/api/v1/items',
    ])
  })

  it('replays a non-idempotent request after a wakeup response the edge produced', async () => {
    const requestedUrls: string[] = []
    let itemsAttempts = 0
    const fakeFetch = vi.fn(async (request: RequestInfo | URL) => {
      const url = String(request)
      requestedUrls.push(url)
      if (url === 'https://backend.example/health' || url === 'https://backend.example/api/v1/health') {
        return jsonResponse(200, { status: 'ok' })
      }
      itemsAttempts += 1
      if (itemsAttempts === 1) {
        return platformRateLimitResponse()
      }
      return jsonResponse(200, { status: 'ok' })
    })
    installOfetch(fakeFetch as typeof globalThis.fetch)

    const responsePromise = fetchBackendWithRenderWakeupRetry(
      'https://backend.example/api/v1/items',
      'https://backend.example/api/v1',
      {
        method: 'POST',
        headers: new Headers({ accept: 'application/json' }),
        body: '{}',
      },
    )
    await vi.runAllTimersAsync()
    const response = await responsePromise

    expect(response.status).toBe(200)
    expect(requestedUrls).toEqual([
      'https://backend.example/api/v1/items',
      'https://backend.example/health',
      'https://backend.example/api/v1/items',
    ])
  })

  it('shares one health probe across concurrent wakeup waits', async () => {
    const requestedUrls: string[] = []
    const attemptsByUrl = new Map<string, number>()
    const fakeFetch = vi.fn(async (request: RequestInfo | URL) => {
      const url = String(request)
      requestedUrls.push(url)
      const attempt = (attemptsByUrl.get(url) ?? 0) + 1
      attemptsByUrl.set(url, attempt)

      if (url === 'https://backend.example/health' || url === 'https://backend.example/api/v1/health') {
        return jsonResponse(200, { status: 'ok' })
      }

      if (attempt === 1) {
        return platformRateLimitResponse()
      }

      return jsonResponse(200, { status: 'ok' })
    })
    installOfetch(fakeFetch as typeof globalThis.fetch)

    const options = {
      method: 'GET' as const,
      headers: new Headers({ accept: 'application/json' }),
    }
    const first = fetchBackendWithRenderWakeupRetry(
      'https://backend.example/api/v1/items-a',
      'https://backend.example/api/v1',
      options,
    )
    const second = fetchBackendWithRenderWakeupRetry(
      'https://backend.example/api/v1/items-b',
      'https://backend.example/api/v1',
      options,
    )
    await vi.runAllTimersAsync()
    await Promise.all([first, second])

    const healthCalls = requestedUrls.filter(url =>
      url.endsWith('/health'),
    )
    expect(healthCalls).toEqual(['https://backend.example/health'])
  })

  it('does not let ofetch internally retry a failed health probe', async () => {
    const requestedUrls: string[] = []
    const originalAttempts: string[] = []
    const healthAttempts: string[] = []
    const fakeFetch = vi.fn(async (request: RequestInfo | URL) => {
      const url = String(request)
      requestedUrls.push(url)

      if (url === 'https://backend.example/api/v1/items') {
        originalAttempts.push(url)
        if (originalAttempts.length === 1) {
          return platformRateLimitResponse()
        }

        return jsonResponse(200, { status: 'ok' })
      }

      if (url === 'https://backend.example/health' || url === 'https://backend.example/api/v1/health') {
        const rawHealthCalls = healthAttempts.filter((value) => value === 'https://backend.example/health').length
        healthAttempts.push(url)
        if (url === 'https://backend.example/health' && rawHealthCalls === 0) {
          throw new TypeError('fetch failed')
        }

        if (url === 'https://backend.example/health') {
          return jsonResponse(200, { status: 'ok' })
        }

        return jsonResponse(503, { status: 'unavailable' })
      }

      throw new Error(`Unexpected URL: ${url}`)
    })
    installOfetch(fakeFetch as typeof globalThis.fetch)

    const responsePromise = fetchBackendWithRenderWakeupRetry(
      'https://backend.example/api/v1/items',
      'https://backend.example/api/v1',
      {
        method: 'GET',
        headers: new Headers({ accept: 'application/json' }),
      },
    )
    await vi.runAllTimersAsync()
    const response = await responsePromise

    expect(requestedUrls).toEqual([
      'https://backend.example/api/v1/items',
      'https://backend.example/health',
      'https://backend.example/api/v1/health',
      'https://backend.example/health',
      'https://backend.example/api/v1/items',
    ])
    expect(response.status).toBe(200)
  })
})

describe('readBackendProxyBody', () => {
  // h3's readRawBody is the reader under test: the fake carries the
  // method/headers a real Node request has. (Iterating node.req
  // directly is what the previous implementation did, and under
  // Nitro/srvx that stream is already drained when the handler runs.)
  function fakeEvent(chunks: Buffer[], headers: Record<string, string> = {}) {
    const req = Readable.from(chunks) as Readable & {
      method?: string
      headers?: Record<string, string>
    }
    req.method = 'POST'
    // readRawBody only reads the stream when a length (or chunked
    // transfer) is declared, like a real Node request.
    const total = chunks.reduce((sum, chunk) => sum + chunk.byteLength, 0)
    req.headers = { 'content-length': String(total), ...headers }
    return { method: 'POST', node: { req } }
  }

  it('rejects a body larger than the limit', async () => {
    const event = fakeEvent([Buffer.from('12345'), Buffer.from('67890')])

    await expect(
      readBackendProxyBody(event as never, 8),
    ).rejects.toMatchObject({ statusCode: 413 })
  })

  it('rejects on the declared content-length before reading', async () => {
    const event = fakeEvent([Buffer.from('abc')], { 'content-length': '999' })

    await expect(
      readBackendProxyBody(event as never, 8),
    ).rejects.toMatchObject({ statusCode: 413 })
  })

  it('concatenates a body within the limit', async () => {
    const event = fakeEvent([Buffer.from('abc'), Buffer.from('de')])

    const body = await readBackendProxyBody(event as never, 8)

    expect(body?.toString()).toBe('abcde')
  })
})
