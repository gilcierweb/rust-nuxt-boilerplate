import { describe, expect, it, vi } from 'vitest'

// The shared setup replaces `vue` and `pinia` with shims for the utility
// tests. A store test needs the real reactive state and the real store.
vi.unmock('vue')
vi.unmock('pinia')

import { createPinia, setActivePinia } from 'pinia'

const meCalls: string[] = []
const apiCalls: Array<{ endpoint: string; options?: unknown }> = []

// The payload of GET /auth/me answers flat: the subject, its roles, its
// capabilities and the presentation role code. There is no nested user key.
const mePayload = {
  id: 'user-1',
  email: 'admin@example.com',
  roles: ['ADMIN'],
  permissions: ['users:read', 'roles:update'],
  role: 1,
}

// The auto-imports the store resolves from the global scope, the same shape
// the shared setup uses for the components.
const globalScope = globalThis as any
globalScope.useNuxtApp = () => ({
  $api: async (endpoint: string, options?: unknown) => {
    meCalls.push(endpoint)
    apiCalls.push({ endpoint, options })
    if (endpoint === '/auth/me') return mePayload
    return {}
  },
})
globalScope.useLocalePath = () => (path: string) => path
globalScope.navigateTo = async () => {}

import { useAuthStore } from '@/app/stores/auth'

function freshStore() {
  setActivePinia(createPinia())
  return useAuthStore()
}

describe('auth store confirmation resend', () => {
  it('posts the address to the resend-confirmation endpoint', async () => {
    const store = freshStore()
    apiCalls.length = 0

    await store.resendConfirmation('new-user@example.com')

    expect(apiCalls).toEqual([
      {
        endpoint: '/auth/resend-confirmation',
        options: { method: 'POST', body: { email: 'new-user@example.com' } },
      },
    ])
  })
})

describe('auth store logout', () => {
  it('clears cached page data so the next subject cannot inherit it', async () => {
    const clearNuxtData = vi.fn()
    ;(globalThis as any).clearNuxtData = clearNuxtData

    const store = freshStore()
    await store.logout()

    expect(clearNuxtData).toHaveBeenCalledTimes(1)
  })
})

describe('auth store session loss', () => {
  it('clears cached page data when the session state is cleared, not only on logout', () => {
    const clearNuxtData = vi.fn()
    ;(globalThis as any).clearNuxtData = clearNuxtData

    const store = freshStore()
    store._clear()

    expect(clearNuxtData).toHaveBeenCalledTimes(1)
  })
})

describe('auth store capabilities', () => {
  it('reads the subject from the auth me endpoint, not the dead users me', async () => {
    const store = freshStore()
    meCalls.length = 0

    await store.fetchMe()

    expect(meCalls).toEqual(['/auth/me'])
  })

  it('carries the identity, the roles and the capability list of the flat payload', async () => {
    const store = freshStore()

    await store.fetchMe()

    expect(store.user?.id).toBe('user-1')
    expect(store.user?.email).toBe('admin@example.com')
    expect(store.user?.roles).toEqual(['ADMIN'])
    expect(store.user?.permissions).toEqual(['users:read', 'roles:update'])
    expect(store.user?.role).toBe(1)
  })

  it('answers the admin check whatever the case of the role name', () => {
    const store = freshStore()

    store.user = {
      id: 'user-1',
      email: 'admin@example.com',
      profile_id: 'profile-1',
      roles: ['ADMIN'],
      is_otp_enabled: false,
    }
    expect(store.isAdmin).toBe(true)

    store.user = {
      id: 'user-1',
      email: 'admin@example.com',
      profile_id: 'profile-1',
      roles: ['admin'],
      is_otp_enabled: false,
    }
    expect(store.isAdmin).toBe(true)

    store.user = {
      id: 'user-1',
      email: 'admin@example.com',
      profile_id: 'profile-1',
      roles: ['manager'],
      is_otp_enabled: false,
    }
    expect(store.isAdmin).toBe(false)
  })
})

describe('auth store SSR session', () => {
  it('forwards the rotated refresh cookies to the outer response', async () => {
    const store = freshStore()
    const appendHeader = vi.fn()
    const event = {
      context: {} as Record<string, unknown>,
      node: { res: { appendHeader } },
    }
    const headers = new Headers()
    headers.append('set-cookie', 'refresh_token=rotated; Path=/; HttpOnly')
    headers.append(
      'set-cookie',
      'refresh_token=; Path=/api/v1/auth; Max-Age=0; HttpOnly',
    )
    const sessionPayload = {
      access_token: 'access-1',
      token_type: 'Bearer',
      expires_in: 3600,
      user: {
        id: 'user-1',
        email: 'user06@example.com',
        profile_id: 'profile-1',
        is_otp_enabled: false,
        roles: ['customer'],
        permissions: [],
      },
    }
    const raw = vi.fn(async () => ({ _data: sessionPayload, headers }))
    const requestFetch = { raw }

    await store.fetchSessionSSR(
      event as never,
      requestFetch as never,
      'refresh_token=spent',
    )

    // The backend rotates the refresh cookie on every session answer. The
    // in-process SSR fetch answers on a subrequest event, so without copying
    // the headers to the outer response the browser keeps the spent cookie
    // and the backend revokes the family as reuse on the next request.
    expect(appendHeader).toHaveBeenCalledWith(
      'set-cookie',
      'refresh_token=rotated; Path=/; HttpOnly',
    )
    expect(appendHeader).toHaveBeenCalledWith(
      'set-cookie',
      'refresh_token=; Path=/api/v1/auth; Max-Age=0; HttpOnly',
    )
    expect(store.accessToken).toBe('access-1')
    expect(event.context.authAccessToken).toBe('access-1')

    // Route middleware can run more than once per SSR request. A repeat
    // must reuse the first answer instead of replaying the original
    // cookie, which the backend has already rotated away: the replay
    // reads as reuse and revokes the whole session family.
    await store.fetchSessionSSR(
      event as never,
      requestFetch as never,
      'refresh_token=spent',
    )

    expect(raw).toHaveBeenCalledTimes(1)
    expect(store.accessToken).toBe('access-1')
  })
})
