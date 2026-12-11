import { isAdminPath, isAuthPage, isPublicRoute } from "~/utils/auth-routes";
import { noticeTarget } from "~/utils/flash-notice";

/**
 * Detect if the route contains "undefined" as a path segment (e.g., /admin/audit-logs/undefined)
 * This catches malformed navigations before they reach components.
 */
function hasUndefinedSegment(path: string): string | null {
  const segments = path.split('/').filter(Boolean)
  const undefinedIndex = segments.findIndex((s) => s === 'undefined')
  if (undefinedIndex === -1) return null
  // Return the resource name (segment before "undefined") for proper redirect
  return segments[undefinedIndex - 1] ?? null
}

export default defineNuxtRouteMiddleware(async (to) => {
  const nuxtApp = useNuxtApp();
  // The type generation of this project does not resolve the @pinia/nuxt
  // augmentation, so the instance is read through a narrow cast.
  const authStore = useAuthStore((nuxtApp as unknown as { $pinia?: Parameters<typeof useAuthStore>[0] }).$pinia);
  const localePath = useLocalePath();
  const isPublic = isPublicRoute(to.path);
  const authPage = isAuthPage(to.path);
  const isAdminRoute = isAdminPath(to.path);

  // BLOCK: intercept any route containing "undefined" as a path segment
  // This prevents `/admin/resource/undefined` navigations that were causing
  // spurious SSR requests and prefetches.
  const undefinedResource = hasUndefinedSegment(to.path)
  if (undefinedResource) {
    const redirectMap: Record<string, string> = {
      'audit-logs': localePath('/admin/audit-logs'),
      'roles': localePath('/admin/roles'),
      'users': localePath('/admin/users'),
    }
    return navigateTo(redirectMap[undefinedResource] ?? localePath('/admin/dashboard'), { redirectCode: 302 })
  }

  // Ignore paths Vue Router did not match (static assets, dev probes):
  // an unmatched path is never an auth decision. A matched route whose
  // path merely ends in an extension-like segment still goes through
  // the checks below.
  if (to.matched.length === 0 || to.path.startsWith("/_nuxt/")) {
    return;
  }

  // ... rest of existing middleware

  // The refresh cookie is scoped to /api/v1/auth, so a page navigation
  // request usually carries no refresh cookie at all and the server
  // cannot establish (or refute) a session. That is not proof of being
  // logged out: the client bootstrap calls the session endpoint, where
  // the cookie path matches. Defer the redirect decisions to the client
  // in that case instead of bouncing a valid session to /auth/login.
  let deferToClient = false;

  if (import.meta.server) {
    const event = useRequestEvent();
    const cookieHeader = event?.node?.req?.headers?.cookie;
    const hasRefreshToken = cookieHeader?.includes("refresh_token") ?? false;

    if ((!isPublic || authPage) && hasRefreshToken && event) {
      try {
        const requestFetch = useRequestFetch();
        const header = event.node.req.headers.cookie;
        await authStore.fetchSessionSSR(event, requestFetch, header);
      } catch (error: any) {
        // Only clear auth on authentication errors (401/403)
        // Network blips, rate limits, server errors should NOT log out the user
        const statusCode = error?.statusCode || error?.response?.status;
        if (statusCode === 401 || statusCode === 403) {
          authStore._clear();
        }
        authStore.isInitialized = true;
      }
    } else if (!isPublic) {
      authStore._clear();
      // Uninitialized when nothing usable arrived: the client bootstrap
      // (needsBootstrap checks isInitialized) must still run and fetch
      // the session where the scoped cookie path matches.
      authStore.isInitialized = hasRefreshToken;
      deferToClient = !hasRefreshToken;
    }
  } else {
    if (!isPublic) {
      const needsBootstrap =
        !authStore.isInitialized ||
        (authStore.hasSession && !authStore.user) ||
        (authStore.hasSession && !authStore.accessToken);

      if (needsBootstrap) {
        try {
          await authStore.bootstrapSession();
        } catch {
          authStore._clear();
          authStore.isInitialized = true;
        }
      }
    }
  }

  const isLoggedIn = authStore.isAuthenticated || authStore.hasActiveSession;
  const isAdmin = authStore.isAdmin;

  if (!deferToClient && !isLoggedIn && !isPublic) {
    authStore.setReturnUrl(to.fullPath);
    return navigateTo(localePath("/auth/login"));
  }

  if (!deferToClient && isLoggedIn && authPage) {
    return navigateTo(isAdmin ? localePath("/admin/dashboard") : localePath("/portal"));
  }

  if (!deferToClient && isLoggedIn && isAdminRoute && !isAdmin) {
    // The operator asked for a screen their authority does not open. The
    // redirect carries the notice so the portal can say so: a silent bounce
    // reads as a broken link. The target is the dashboard the portal index
    // forwards to, not the index itself, so the notice crosses one hop
    // instead of dying on the second one.
    return navigateTo(noticeTarget('forbidden', localePath('/portal/dashboard')))
  }
});
