<script setup lang="ts">
import { RouterView } from 'vue-router'
</script>

<template>
  <div class="app">
    <main id="app-content" class="scroll">
      <RouterView />
    </main>
    <div id="app-overlays" class="app-overlays"></div>
  </div>
</template>
