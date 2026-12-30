<script setup lang="ts">
import { computed } from 'vue'
import { RouterView, useRoute } from 'vue-router'

const route = useRoute()
const isDevLayout = computed(() => route.meta.layout === 'dev')
</script>

<template>
  <div v-if="isDevLayout" class="dev-layout">
    <main id="app-content" class="scroll">
      <RouterView />
    </main>
  </div>
  <RouterView v-else />
</template>
