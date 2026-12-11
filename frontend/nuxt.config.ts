// https://nuxt.com/docs/api/configuration/nuxt-config

import tailwindcss from "@tailwindcss/vite";

// nuxt.config.ts is loaded by jiti BEFORE Nuxt registers its aliases, so the
// `~~` / `~` specifiers that work everywhere else in the project do not resolve
// here. A relative path works in Node, Bun and in the Cloudflare build alike.
import { contentSecurityPolicy } from "./shared/utils/csp";

const isDev = process.env.NODE_ENV !== "production";

export default defineNuxtConfig({
  compatibilityDate: '2025-07-15',
  devtools: { enabled: true },
  experimental: {
    staticRoutes: true,
  },
  css: ['~/assets/css/main.css'],

  vite: {
    plugins: [
      tailwindcss(),
    ],
  },

  modules: ['@pinia/nuxt', 'pinia-plugin-persistedstate/nuxt', '@nuxtjs/i18n', '@vite-pwa/nuxt', 'nuxt-security', '@vee-validate/nuxt', 'nuxt-charts', '@vueuse/nuxt'],

  app: {
    head: {
      title: "App Rust Nuxt Boilerplate - A production-ready Rust (Actix Web) + Nuxt 4 boilerplate with authentication, authorization, admin panel, and modern developer experience. Clone, configure, and ship.",
      meta: [
        { charset: "utf-8" },
        { name: "viewport", content: "width=device-width, initial-scale=1" },
        { name: "description", content: "A production-ready Rust (Actix Web) + Nuxt 4 boilerplate with authentication, authorization, admin panel, and modern developer experience. Clone, configure, and ship." },
        { name: "robots", content: "noindex, nofollow" }, // keep off search engines
        { name: "theme-color", content: "#FF6F00" },
      ],
    },
    // pageTransition: { name: 'fade', mode: 'out-in' },
  },

  pwa: {
    registerType: 'autoUpdate',
    manifest: {
      id: '/?source=pwa',
      name: 'App Rust Nuxt Boilerplate',
      short_name: 'App Rust Nuxt Boilerplate',
      description: 'A production-ready Rust (Actix Web) + Nuxt 4 boilerplate with authentication, authorization, admin panel, and modern developer experience. Clone, configure, and ship.',
      start_url: '/?source=twa',
      scope: '/',
      display: 'standalone',
      background_color: '#0A0A0F',
      theme_color: '#00E5FF',
      categories: ['saas', 'monitoring', 'industrial'],
      icons: [
        // regular icons
        { src: '/pwa-icon-192.png', sizes: '192x192', type: 'image/png' },
        { src: '/pwa-icon-512.png', sizes: '512x512', type: 'image/png' },
        // maskable icon required for high-quality install UI
        { src: '/pwa-maskable-512.png', sizes: '512x512', type: 'image/png', purpose: 'maskable' },
      ],
      screenshots: [
        { src: '/screenshot-1.webp', sizes: '1280x720', type: 'image/webp' },
        { src: '/screenshot-2.webp', sizes: '1280x720', type: 'image/webp' },
      ],
    },
    workbox: {
      runtimeCaching: [
        // Example: cache game assets
        {
          urlPattern: /\.(?:png|jpg|jpeg|webp|gif|svg|mp3|wav|ogg|mp4|webm|glb|gltf|bin|ttf|woff2)$/,
          handler: 'CacheFirst',
          options: {
            cacheName: 'assets-cache',
            expiration: { maxEntries: 200, maxAgeSeconds: 60 * 60 * 24 * 30 }, // 30 days
          },
        },
      ],
    },
    devOptions: {
      enabled: false,
    },
  },

security: {
    headers: {
      // Assigning this key REPLACES the whole policy nuxt-security would
      // otherwise build, so the full directive set (including the ones the
      // default provides, such as base-uri and object-src) comes from the
      // shared module and is covered by unit tests.
      contentSecurityPolicy: contentSecurityPolicy(isDev),
    },
    // CSRF disabled at Nitro level for API proxy routes via routeRules above.
    // The Actix backend has its own HMAC-SHA256 CSRF protection (CsrfProtection
    // middleware) with token rotation, expiry, and grace period.
    csrf: true,
  },

// -- Runtime Config
  runtimeConfig: {
    // Server-only (private)
    backendApiBase: process.env.NUXT_BACKEND_API_BASE || process.env.BACKEND_API_BASE || "http://localhost:8080/api/v1",
    // Never read the API key at build time: the value would bake into the
    // server bundle. The proxy resolves it from the runtime environment
    // (process env / Worker bindings) on every request instead.
    backendApiKey: "",
    // Public (exposed to client) - NEVER put secrets here
    public: {
      // @ts-ignore
      apiBase: "/api/v1", // Always use relative URL for proxy (recommended)
      // @ts-ignore
      wsBase: process.env.NUXT_PUBLIC_WS_BASE || "ws://localhost:8080/api/v1",
      // @ts-ignore
      cdnUrl: process.env.NUXT_PUBLIC_CDN_URL || "https://cdn.rust-nuxt-boilerplate.com",
      // @ts-ignore
      stripeKey: process.env.NUXT_PUBLIC_STRIPE_KEY || "",
      // @ts-ignore
      appName: process.env.NUXT_PUBLIC_APP_NAME || "App Rust Nuxt Boilerplate",
      // @ts-ignore
      // ─────────────────────────────────────────────────────────────
      // SECURITY_AUDIT.md I8 / S14:
      //   Direct backend URL for client-side (CSR) requests. Bypasses
      //   the Nitro /api/v1 reverse proxy.
      //
      //   ┌─ Risks when set ──────────────────────────────────────┐
      //   │ • Bakes the backend URL into the client bundle.       │
      //   │ • Exposes deployment topology to anyone (curl, DNS).   │
      //   │ • Skips Nitro's auth/cookie mapping (csrf cookies, safe │  │
      //   │   headers, request_id correlation).                    │  │
      //   └────────────────────────────────────────────────────────┘  │
      //
      //   Leave empty (default) unless you have a deliberate reason
      //   (e.g. public demo where the backend is also CDN-fronted).
      //   In production-like environments the server plugin at
      //   server/plugins/security-check.ts clears a configured value
      //   (secure default → Nitro proxy) unless NUXT_ALLOW_DIRECT_API=true.
      //   Docs: see SECURITY_AUDIT.md and docs/.env.example.
      // ------------------------------------------------------------
      apiDirectBase: process.env.NUXT_PUBLIC_API_BASE || "",
    },
  },

  i18n: {
    locales: [
      {
        code: "en",
        iso: "en-US",
        name: "English",
        flag: "🇺🇸",
        files: [
          "en.json",
          "en/common.json",
          "en/auth.json",
          "en/landing.json",
          "en/portal.json",
          "en/seed.json",
          "en/authorization.json",
          "en/admin-audit.json",
          "en/admin-modules.json",
          "en/admin-permissions.json",
          "en/admin-roles.json",
          "en/admin-resources.json",
        ],
      },
      {
        code: "es",
        iso: "es-ES",
        name: "Español",
        flag: "🇪🇸",
        files: [
          "es.json",
          "es/common.json",
          "es/auth.json",
          "es/landing.json",
          "es/seed.json",
          "es/authorization.json",
          "es/admin-audit.json",
          "es/admin-modules.json",
          "es/admin-permissions.json",
          "es/admin-roles.json",
          "es/admin-resources.json",
          "es/portal.json",
        ],
      },
      {
        code: "pt-BR",
        iso: "pt-BR",
        name: "Português Brasil",
        flag: "🇧🇷",
        files: [
          "pt-BR.json",
          "pt-BR/common.json",
          "pt-BR/auth.json",
          "pt-BR/landing.json",
          "pt-BR/portal.json",
          "pt-BR/seed.json",
          "pt-BR/authorization.json",
          "pt-BR/admin-audit.json",
          "pt-BR/admin-modules.json",
          "pt-BR/admin-permissions.json",
          "pt-BR/admin-roles.json",
          "pt-BR/admin-resources.json",
          "pt-BR/portal-modules.json",
        ],
      },
      {
        code: "pt",
        iso: "pt-BR",
        name: "Português",
        flag: "🇧🇷",
        files: [
          "pt-BR.json",
          "pt-BR/common.json",
          "pt-BR/auth.json",
          "pt-BR/landing.json",
          "pt-BR/portal.json",
          "pt-BR/seed.json",
          "pt-BR/authorization.json",
          "pt-BR/admin-audit.json",
          "pt-BR/admin-modules.json",
          "pt-BR/admin-permissions.json",
          "pt-BR/admin-roles.json",
          "pt-BR/admin-resources.json",
          "pt-BR/portal-modules.json",
        ],
      },
    ],
    defaultLocale: "pt-BR",
    strategy: "prefix_except_default",
    lazy: true,
    detectBrowserLanguage: {
      useCookie: true,
      cookieKey: "i18n_redirected",
      redirectOn: "root",
    },
  },

  nitro: {
    preset: "cloudflare_module",
    cloudflare: {
      deployConfig: true,
      nodeCompat: true
    },
    compressPublicAssets: true,
    routeRules: {
      // Backend API proxies — never cache
      '/api/v1/**': {
        security: {
          // CSRF stays off: the backend owns the HMAC CSRF scheme. The edge
          // rate limiter is on for `/auth/**` (login, register, refresh,
          // reset) so the backend's 10/min-per-IP lockout is enforced at the
          // edge too — a longer edge window would let attackers race a second
          // request after the lockout ticked over.
          rateLimiter: true,
          csrf: false,
        },
        // nuxt-csurf reads `csurf` from route rules (NOT security.csrf)
        csurf: false,
      },
      // Public marketing pages — Stale-While-Revalidate (ISR)
      // Pages revalidated in background; visitors always get a fast cached version
      '/': { swr: 60 },           // Home: revalidate every 60s
      '/about': { swr: 3600 },    // About: revalidate every 1h
      '/contact': { swr: 3600 },  // Contact: revalidate every 1h
      '/how-work': { swr: 3600 }, // How it works: revalidate every 1h
      '/terms': { swr: 86400 },   // Terms: revalidate daily
      '/privacy': { swr: 86400 }, // Privacy: revalidate daily
      // Authenticated areas — MUST be explicitly uncached (no ISR / no SWR)
      // These routes serve per-user data and must never be cached at the edge.
      '/portal/**': { swr: false, cache: false, headers: { 'cache-control': 'no-store, no-cache, must-revalidate, private' } },
      '/admin/**': { swr: false, cache: false, headers: { 'cache-control': 'no-store, no-cache, must-revalidate, private' } },
      '/auth/**': { swr: false, cache: false, headers: { 'cache-control': 'no-store, no-cache, must-revalidate, private' } },
    },
  },

  ssr: true,
});