<template>
  <div class="space-y-6">
    <div class="flex items-center gap-3">
      <NuxtLink :to="localePath('/')" class="flex items-center gap-3">
        <span class="text-primary">
          <svg width="32" height="32" viewBox="0 0 34 34" fill="none" xmlns="http://www.w3.org/2000/svg">
            <rect width="34" height="34" rx="8.5" fill="currentColor" fill-opacity="0.15" />
            <path d="M10 23L16.8 11H18.4L25 23H21.8L17.6 15.3L13.2 23H10Z" fill="currentColor" />
          </svg>
        </span>
        <h2 class="text-xl font-bold text-base-content">{{ $t('common.appName') }}</h2>
      </NuxtLink>
    </div>

    <div>
      <h3 class="mb-1.5 text-2xl font-semibold text-base-content">{{ $t('auth.magicLink.verifyTitle') }}</h3>
      <p class="text-base-content/80">{{ $t('auth.magicLink.verifyDescription') }}</p>
    </div>

    <AppAlert
      v-if="errorMsg"
      tone="error"
      variant="soft"
      :message="errorMsg"
      :dismissible="false"
      class="text-sm"
    />

    <AppAlert
      v-if="successMsg"
      tone="success"
      variant="soft"
      :message="successMsg"
      :dismissible="false"
      class="text-sm"
    />

    <div v-if="isLoading" class="flex flex-col items-center gap-4">
      <span class="icon-[tabler--loader-2] size-10 animate-spin text-primary"></span>
      <p class="text-base-content/80">{{ $t('auth.magicLink.verifying') }}</p>
    </div>

    <div v-else class="space-y-4">
      <template v-if="pendingConfirmation">
        <p class="text-center text-base-content/80">
          {{ $t('auth.magicLink.confirmDescription') }}
        </p>
        <button
          type="button"
          class="btn btn-lg btn-primary btn-gradient btn-block"
          :disabled="isSubmitting"
          @click="confirmSignIn"
        >
          {{ $t('auth.magicLink.confirmButton') }}
        </button>
      </template>

      <p class="text-center text-base-content/80">
        {{ $t('auth.magicLink.tryAgain') }}
        <NuxtLink :to="localePath('/auth/magic-link')" class="link link-animated link-primary font-normal">
          {{ $t('auth.magicLink.requestNew') }}
        </NuxtLink>
      </p>

      <p class="text-center text-base-content/80">
        {{ $t('auth.login.backToLogin') }}
        <NuxtLink :to="localePath('/auth/login')" class="link link-animated link-primary font-normal">
          {{ $t('auth.login.submit') }}
        </NuxtLink>
      </p>
    </div>
  </div>
</template>

<script setup lang="ts">
import { onMounted } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { useAuthStore } from '~/stores/auth'
import { mapAuthError } from '~/utils/auth-errors'

definePageMeta({
  layout: 'auth',
})

const { t } = useI18n()
const route = useRoute()
const router = useRouter()
const localePath = useLocalePath()
const authStore = useAuthStore()

const isLoading = ref(true)
const errorMsg = ref('')
const successMsg = ref('')
const pendingConfirmation = ref(false)
const isSubmitting = ref(false)

const { token, consume: consumeToken } = useAuthTokenFromQuery('token', route, router)

async function confirmSignIn() {
  if (!token || isSubmitting.value) return
  isSubmitting.value = true
  isLoading.value = true
  pendingConfirmation.value = false
  // Seed the CSRF cookie so the verify POST carries the double-submit pair
  // the backend requires; the session GET sets it even with no live session.
  const { $api } = useNuxtApp()
  await $api('/auth/session').catch(() => {})
  try {
    await authStore.verifyMagicLink(token)
    // Redirect succeeded — keep isLoading=true so the fallback block stays
    // hidden during the navigation transition.
    await router.push(localePath('/admin/dashboard'))
  } catch (err: any) {
    errorMsg.value = mapAuthError(err, t, 'auth.magicLink.invalid')
    isLoading.value = false
    isSubmitting.value = false
    // A 403 means CSRF rejected the request before the handler consumed
    // the single-use token, so the visitor may confirm again.
    const status = err?.statusCode ?? err?.response?.status ?? err?.status
    if (status === 403) {
      pendingConfirmation.value = true
    }
  }
}

onMounted(async () => {
  // Wait for auth initialization to avoid race conditions
  if (!authStore.isInitialized) {
    try {
      await authStore.bootstrapSession()
    } catch {
      // Ignore bootstrap errors
    }
  }

  // If already authenticated, redirect immediately without showing error
  if (authStore.isAuthenticated || authStore.hasActiveSession) {
    await router.push(localePath('/admin/dashboard'))
    return
  }

  if (!token) {
    errorMsg.value = t('auth.magicLink.invalid')
    isLoading.value = false
    return
  }
  // The magic link is single-use, so its token must not stay in the address bar.
  consumeToken()

  // Do not consume the token automatically: a link forwarded to someone
  // else must not sign *them* in as the mailbox owner. The visitor
  // confirms explicitly before the verify POST is sent.
  pendingConfirmation.value = true
  isLoading.value = false
})
</script>