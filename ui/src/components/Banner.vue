<template>
  <v-alert
    v-if="show"
    :type="severity"
    :title="title"
    :closable="dismissible"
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
import { computed, onMounted, ref } from 'vue';
import { bannerStorageKey, renderBannerMarkdown } from '../common/banner';
import { README_SANITIZE_CONFIG } from '../common/sanitize';
import { settingsService } from '../services';
import { isSuccess } from '../services/api';
import type { Banner } from '../types/settings';

const banner = ref<Banner | null>(null);
const dismissed = ref(false);

const show = computed(() => banner.value?.enabled === true && !dismissed.value);
const title = computed(() => banner.value?.title ?? undefined);
const severity = computed(() => banner.value?.severity ?? undefined);
const dismissible = computed(() => banner.value?.dismissible === true);
const sanitizedMessage = computed(() =>
  DOMPurify.sanitize(renderBannerMarkdown(banner.value?.message ?? ''), README_SANITIZE_CONFIG),
);

function dismiss() {
  if (!banner.value) return;
  dismissed.value = true;
  if (banner.value.dismissible) {
    localStorage.setItem(
      bannerStorageKey(banner.value.title, banner.value.message, banner.value.severity),
      '1',
    );
  }
}

onMounted(async () => {
  const result = await settingsService.getBanner();
  if (isSuccess(result)) {
    banner.value = result.data;
    if (
      result.data.dismissible &&
      localStorage.getItem(
        bannerStorageKey(result.data.title, result.data.message, result.data.severity),
      )
    ) {
      dismissed.value = true;
    }
  }
});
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
