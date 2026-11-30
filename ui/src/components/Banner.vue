<template>
  <v-alert
    v-if="banner && !dismissed"
    :type="banner.severity ?? undefined"
    :title="banner.title ?? undefined"
    :closable="banner.dismissible"
    role="status"
    variant="tonal"
    class="admin-banner"
    data-testid="admin-banner"
    @click:close="dismiss"
  >
    <div class="banner-message" v-html="sanitizedMessage"></div>
  </v-alert>
</template>

<script setup lang="ts">
import DOMPurify from 'dompurify';
import { computed, ref, watch } from 'vue';
import { isBannerDismissed, rememberBannerDismissed, renderBannerMarkdown } from '../common/banner';
import { README_SANITIZE_CONFIG } from '../common/sanitize';
import { settingsService } from '../services';
import { isSuccess } from '../services/api';
import { useStore } from '../store/store';
import type { Banner } from '../types/settings';

const store = useStore();
const banner = ref<Banner | null>(null);
const dismissed = ref(false);

const sanitizedMessage = computed(() =>
  DOMPurify.sanitize(renderBannerMarkdown(banner.value?.message ?? ''), README_SANITIZE_CONFIG),
);

function dismiss() {
  if (!banner.value) return;
  dismissed.value = true;
  rememberBannerDismissed(banner.value);
}

// With auth_required the banner is only served to logged in users, so it is
// loaded again whenever the user logs in or out. A response that arrives
// after a newer request started is dropped.
watch(
  () => store.loggedInUser,
  async (_user, _previous, onCleanup) => {
    let stale = false;
    onCleanup(() => {
      stale = true;
    });
    const result = await settingsService.getBanner();
    if (stale) return;
    banner.value = isSuccess(result) ? result.data : null;
    dismissed.value =
      banner.value !== null && banner.value.dismissible && isBannerDismissed(banner.value);
  },
  { immediate: true },
);
</script>

<style scoped>
.admin-banner {
  /* Match the page container's 16px side padding, so the banner aligns
     with the crate stat cards instead of the container edge. */
  width: calc(100% - 32px);
  max-width: calc(var(--kellnr-page-width) - 32px);
  margin: 24px auto 16px;
}

@media (max-width: 600px) {
  .admin-banner {
    margin-top: 16px;
  }
}

.banner-message :deep(p:last-child) {
  margin-bottom: 0;
}
</style>
