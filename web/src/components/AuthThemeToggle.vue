<script setup lang="ts">
import { computed } from 'vue'
import Icon from './Icon.vue'
import { useTheme } from '../stores/theme'

const { theme, toggleTheme } = useTheme()
const label = computed(() => (theme.value === 'dark' ? '切换到浅色主题' : '切换到深色主题'))
</script>

<template>
  <button
    class="auth-theme ib"
    type="button"
    :aria-label="label"
    :title="label"
    @click="toggleTheme"
  >
    <Icon name="theme" />
  </button>
</template>
