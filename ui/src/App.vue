<template>
  <v-app :theme="store.theme">
    <!-- Header with full width -->
    <Header />

    <!-- Main content, all pages share the same width -->
    <v-main>
      <Banner />
      <v-container class="page-container">
        <router-view></router-view>
      </v-container>
    </v-main>

    <!-- Footer with full width -->
    <Footer />

    <!-- The one snackbar of the app, see useNotification -->
    <NotificationSnackbar v-model="notification.snackbar.show" :message="notification.snackbar.message"
      :color="notification.snackbar.color" :timeout="notification.snackbar.timeout" />
  </v-app>
</template>

<script setup lang="ts">
import { useStore } from './store/store';
import { onMounted } from 'vue';
import Banner from './components/Banner.vue';
import Header from './components/Header.vue';
import Footer from './components/Footer.vue';
import { useTheme } from 'vuetify';
import { useNotification, useSearchShortcut } from './composables';
import { NotificationSnackbar } from './components/common';

const store = useStore();
const vuetifyTheme = useTheme();
useSearchShortcut();
const notification = useNotification();

onMounted(() => {
  // Set Vuetify theme based on store
  vuetifyTheme.global.name.value = store.theme;

  // Set body attribute for custom CSS
  let body = document.getElementById("body");
  body?.setAttribute("color-theme", store.theme);
});
</script>

<style>
:root {
  --kellnr-font-sans: 'Inter Variable', system-ui, -apple-system, 'Segoe UI', sans-serif;
  --kellnr-font-mono: 'JetBrains Mono Variable', ui-monospace, 'SF Mono', Consolas, monospace;
  /* Vuetify reads its fonts from these */
  --v-font-body: var(--kellnr-font-sans);
  --v-font-heading: var(--kellnr-font-sans);

  /* Corner radii: one for cards and dialogs, one for everything inside them */
  --kellnr-radius-card: 12px;
  --kellnr-radius: 8px;

  /* Width of the page content */
  --kellnr-page-width: 1200px;
}

/* Always reserve the scrollbar's space, so the layout does not shift
   sideways when a page becomes long enough to scroll */
html {
  scrollbar-gutter: stable;
  background: rgb(var(--v-theme-background));
}

body {
  font-family: var(--kellnr-font-sans);
  -webkit-font-smoothing: antialiased;
}

code,
kbd,
pre,
samp {
  font-family: var(--kellnr-font-mono);
}

/* Keyboard shortcut hint in search fields. Hidden on touch screens, which
   have no keyboard to use it with, and while the field has focus. */
.shortcut-hint {
  padding: 0 6px;
  border: 1px solid rgb(var(--v-theme-outline));
  border-radius: 4px;
  font-size: 12px;
  line-height: 18px;
  color: rgb(var(--v-theme-on-surface-variant));
}

.v-field--focused .shortcut-hint {
  display: none;
}

@media (hover: none) {
  .shortcut-hint {
    display: none;
  }
}

/* Counts, sizes and versions line up when their digits have the same width */
.tabular-nums {
  font-variant-numeric: tabular-nums;
}

/* Used by cards through the rounded="card" default */
.rounded-card {
  border-radius: var(--kellnr-radius-card);
}

.page-container {
  max-width: var(--kellnr-page-width);
  padding-top: 32px;
  padding-bottom: 48px;
}

@media (max-width: 600px) {
  .page-container {
    padding-top: 16px;
    padding-bottom: 32px;
  }
}
</style>
