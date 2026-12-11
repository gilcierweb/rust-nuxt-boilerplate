import {
  createError,
  getRequestURL,
} from 'h3'
import { resolveAccessTokenForProxy } from '~~/server/utils/auth'
import {
  BACKEND_PROXY_MAX_BODY_BYTES,
  fetchBackendWithRenderWakeupRetry,
  mapBackendWakeupExhaustion,
  readBackendProxyBody,
  type BackendFetchMethod,
} from '~~/server/utils/backend-proxy-fetch'
import { createBackendWakeupState } from '~~/server/utils/backend-wakeup'
import {
  applyProxyResponse,
  createForwardHeaders,
  requireBackendProxyConfig,
} from '~~/server/utils/proxy'

/** First path segments the SPA legitimately proxies to the backend. */
const PROXIED_FIRST_SEGMENTS = new Set(['auth', 'admin', 'profile', 'health'])

export default defineEventHandler(async (event) => {
  const { backendApiBases, backendApiKey } = requireBackendProxyConfig(event)
  const backendApiBase = backendApiBases[0]
  if (!backendApiBase) {
    throw createError({
      statusCode: 500,
      statusMessage: 'Backend proxy is not configured',
    })
  }
  const path = event.context.params?.path || ''

  // The catch-all segment must stay inside /api/v1 once decoded: a dot
  // segment (raw or %2e%2e) would let URL normalization walk the target
  // back out of the prefix (e.g. to /health or /metrics on the backend).
  for (const segment of path.split('/')) {
    let decoded = segment
    try {
      decoded = decodeURIComponent(segment)
    } catch {
      throw createError({ statusCode: 400, statusMessage: 'Invalid path' })
    }
    if (
      decoded === '..' ||
      decoded === '.' ||
      decoded.includes('/') ||
      decoded.includes('\\')
    ) {
      throw createError({ statusCode: 400, statusMessage: 'Invalid path' })
    }
  }

  // Route allowlist: this proxy injects the backend API key into every
  // forwarded request, so it may only reach the endpoints the SPA
  // legitimately calls. API-key-only surfaces (metrics, docs) stay
  // unreachable through the frontend for unauthenticated visitors.
  const firstSegment = path.split('/')[0]?.toLowerCase() ?? ''
  if (!PROXIED_FIRST_SEGMENTS.has(firstSegment)) {
    throw createError({ statusCode: 404, statusMessage: 'Not Found' })
  }

  const requestUrl = getRequestURL(event)
  const targetUrl = `${backendApiBase}/${path}${requestUrl.search}`
  const accessToken = await resolveAccessTokenForProxy(event)

  const headers = createForwardHeaders(
    event,
    backendApiKey,
    [
      'authorization',
      'accept',
      'accept-language',
      'content-type',
      'cookie',
      'user-agent',
      'csrf-token',
    ],
    accessToken,
    {
      filterCookies: true,
      allowedCookiePrefixes: [
        'refresh_token',
        'csrf',
      ],
    },
  )

  const method = (event.method || 'GET') as BackendFetchMethod
  const body = ['GET', 'HEAD'].includes(method)
    ? undefined
    : await readBackendProxyBody(event, BACKEND_PROXY_MAX_BODY_BYTES)

  const wakeupState = createBackendWakeupState()

  try {
    const response = await fetchBackendWithRenderWakeupRetry(
      targetUrl,
      backendApiBase,
      {
        method,
        headers,
        body,
      },
      wakeupState,
    )

    return applyProxyResponse(
      event,
      response as unknown as Parameters<typeof applyProxyResponse>[1],
    )
  } catch (error: any) {
    const response = error?.response
    const unavailableResponse = mapBackendWakeupExhaustion(
      event,
      error,
      { method, path, backendApiBase },
    )
    if (unavailableResponse) {
      return unavailableResponse
    }

    if (!response) {
      // Unexpected error shape (no response) — log for debugging and rethrow.
      // The cause could be a network error (ECONNREFUSED, ENOTFOUND, abort),
      // a JSON parse error, or an unhandled throw inside ofetch. We log the
      // error name, message and any hint fields so the operator can diagnose
      // quickly without enabling verbose logging.
      const errorName = error?.name ?? 'UnknownError'
      const errorMessage = error?.message ?? String(error)
      const errorCode = error?.code ?? error?.cause?.code ?? null
      console.error(
        '[proxy] request error without response:',
        JSON.stringify({
          name: errorName,
          message: errorMessage,
          code: errorCode,
          method,
          path,
        }),
      )
      // The client gets one generic message: the detail of an unauthenticated
      // 502 (the fetch error names the internal backend origin and path) is
      // topology disclosure, exactly the leak `app/utils/auth-errors.ts`
      // guards on the auth path. The diagnostics stay in the server log,
      // where the operator can see them.
      throw createError({
        statusCode: 502,
        statusMessage: 'Backend API unavailable',
        data: {
          reason: 'BACKEND_UNAVAILABLE',
        },
      })
    }

    const errorData = applyProxyResponse(event, response)

    // Ensure error response has proper structure with error.message
    if (errorData && typeof errorData === 'object' && (errorData as any).error) {
      return errorData
    }

    // Fallback to structured error response
    return {
      error: {
        code: 'ERROR',
        message: response.statusText || 'Request failed',
      },
    }
  }
})
