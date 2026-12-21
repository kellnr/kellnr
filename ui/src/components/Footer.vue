<template>
  <!-- Not an "app" footer: it ends the page instead of covering its bottom -->
  <v-footer class="footer-container">
    <div class="footer-content">
      <!-- Brand and Version -->
      <div class="brand-section">
        <v-icon icon="mdi-package-variant-closed" class="brand-icon" size="small" />
        <span class="brand-name">
          <span class="brand-bracket">&lt;</span><span class="brand-lifetime">'</span><span class="brand-kellnr">k</span><span class="brand-bracket">&gt;</span>
        </span>
        <span class="version-text">v{{ version }}</span>
        <a
          v-if="update"
          :href="update.changelog_url"
          target="_blank"
          rel="noopener noreferrer"
          class="update-link"
          data-testid="footer-update-link"
          :title="updateLabel"
          :aria-label="updateLabel"
        >
          <v-icon icon="mdi-arrow-up-circle" size="small" />
          <span>v{{ update.version }}<span class="update-text"> available</span></span>
        </a>
      </div>

      <!-- Links -->
      <div class="links-section">
        <a
          v-for="(link, index) in links"
          :key="index"
          :href="link.url"
          target="_blank"
          rel="noopener noreferrer"
          class="footer-link"
        >
          <v-icon :icon="link.icon" size="small" />
          <span class="link-text">{{ link.text }}</span>
        </a>
        <a
          v-if="sponsorLinksEnabled"
          href="https://kellnr.io/sponsor"
          target="_blank"
          rel="noopener noreferrer"
          class="footer-link sponsor-link"
          data-testid="footer-sponsor-link"
        >
          <v-icon icon="mdi-heart" size="small" />
          <span class="link-text">Sponsor</span>
        </a>
      </div>
    </div>
  </v-footer>
</template>

<script setup lang="ts">
import { computed, ref, onMounted } from "vue";
import { settingsService } from "../services";
import { isSuccess } from "../services/api";
import type { AvailableUpdate } from "../types/settings";

// Version state
const version = ref("");

// A newer release, only set if the server knows one
const update = ref<AvailableUpdate | null>(null);
const updateLabel = computed(() =>
  update.value ? `Kellnr ${update.value.version} is available. Open the changelog.` : ""
);

// Hidden until the server confirms, so a failed request never shows the link
const sponsorLinksEnabled = ref(false);

// Links configuration
const links = [
  {
    text: "kellnr.io",
    icon: "mdi-web",
    url: "https://kellnr.io/"
  },
  {
    text: "Docs",
    icon: "mdi-book-open-page-variant",
    url: "https://kellnr.io/documentation"
  },
  {
    text: "GitHub",
    icon: "mdi-github",
    url: "https://github.com/kellnr/kellnr"
  }
];

onMounted(async () => {
  const [versionResult, sponsorResult] = await Promise.all([
    settingsService.getVersion(),
    settingsService.getSponsorLinksEnabled(),
  ]);
  if (isSuccess(versionResult)) {
    version.value = versionResult.data.version;
    update.value = versionResult.data.update ?? null;
  }
  if (isSuccess(sponsorResult)) {
    sponsorLinksEnabled.value = sponsorResult.data.enabled;
  }
});
</script>

<style scoped>
.footer-container {
  background: rgba(var(--v-theme-surface), 0.85) !important;
  backdrop-filter: blur(12px);
  -webkit-backdrop-filter: blur(12px);
  border-top: 1px solid rgba(var(--v-theme-outline), 0.5);
  position: relative;
  flex: 0 0 auto;
  min-height: 48px !important;
  max-height: 48px;
  padding: 0 16px;
}


.footer-content {
  display: flex;
  align-items: center;
  justify-content: space-between;
  width: 100%;
  height: 100%;
}

.brand-section {
  display: flex;
  align-items: center;
  gap: 6px;
}

.brand-icon {
  color: rgb(var(--v-theme-primary));
}

.brand-name {
  font-size: 0.875rem;
  font-weight: 600;
  font-family: var(--kellnr-font-mono);
  display: inline-flex;
  align-items: center;
}

.brand-bracket {
  color: rgb(var(--v-theme-on-surface-variant));
  font-weight: 500;
  opacity: 0.7;
}

.brand-lifetime {
  color: rgb(var(--v-theme-on-surface-variant));
  font-weight: 600;
  opacity: 0.8;
}

.brand-kellnr {
  color: rgb(var(--v-theme-primary));
  font-weight: 700;
}

.version-text {
  font-size: 0.75rem;
  color: rgb(var(--v-theme-on-surface-variant));
  padding: 2px 6px;
  background: rgba(var(--v-theme-primary), 0.08);
  border-radius: var(--kellnr-radius);
}

.update-link {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  font-size: 0.75rem;
  font-weight: 600;
  color: rgb(var(--v-theme-primary));
  text-decoration: none;
  padding: 2px 8px;
  background: rgba(var(--v-theme-primary), 0.12);
  border-radius: var(--kellnr-radius);
  white-space: nowrap;
  transition: background 0.2s ease;
}

.update-link:hover {
  background: rgba(var(--v-theme-primary), 0.2);
}

.links-section {
  display: flex;
  align-items: center;
  gap: 4px;
}

.footer-link {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 6px 12px;
  color: rgb(var(--v-theme-on-surface-variant));
  text-decoration: none;
  font-size: 0.8rem;
  font-weight: 500;
  border-radius: var(--kellnr-radius);
  transition: all 0.2s ease;
}

.footer-link:hover {
  background: rgba(var(--v-theme-primary), 0.08);
  color: rgb(var(--v-theme-primary));
}

.footer-link .v-icon {
  font-size: 16px;
  opacity: 0.8;
}

.footer-link:hover .v-icon {
  opacity: 1;
}

.sponsor-link .v-icon {
  color: rgb(var(--v-theme-error));
}

.sponsor-link:hover {
  background: rgba(var(--v-theme-error), 0.08);
  color: rgb(var(--v-theme-error));
}

.link-text {
  display: none;
}

/* Show text labels on medium screens and up */
@media (min-width: 600px) {
  .link-text {
    display: inline;
  }
}

/* Only the version on small screens, the full text is in the tooltip */
@media (max-width: 599px) {
  .update-text {
    display: none;
  }
}

@media (max-width: 600px) {
  .footer-container {
    padding: 0 12px;
  }

  .footer-link {
    padding: 6px 8px;
  }
}
</style>
