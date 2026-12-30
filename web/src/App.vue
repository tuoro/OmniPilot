<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { RouterView, useRoute } from 'vue-router'
import { useAuth } from './stores/auth'

const route = useRoute()
const { authReady } = useAuth()
const isDevLayout = computed(() => route.meta.layout === 'dev')
const showBoot = ref(false)
const booting = computed(() => showBoot.value && !authReady.value)
let timer: number | undefined

function clearTimer(): void {
  if (timer !== undefined) {
    window.clearTimeout(timer)
    timer = undefined
  }
}

onMounted(() => {
  if (authReady.value) return
  timer = window.setTimeout(() => {
    timer = undefined
    showBoot.value = true
  }, 300)
})

watch(authReady, (ready) => {
  if (ready) {
    clearTimer()
    // 启动遮罩只覆盖首次启动；后续登录页的重试不能再卸载 RouterView。
    showBoot.value = false
  }
})

onBeforeUnmount(clearTimer)
</script>

<template>
  <div v-if="isDevLayout" class="dev-layout">
    <main id="app-content" class="scroll">
      <RouterView />
    </main>
  </div>
  <template v-else>
    <div v-if="booting" class="auth auth-boot" role="status" aria-live="polite">
      <div class="auth-boot-inner">
        <span class="spin auth-boot-spin" aria-hidden="true"></span>
        <span>正在连接引擎…</span>
      </div>
    </div>
    <RouterView v-else />
  </template>
</template>
