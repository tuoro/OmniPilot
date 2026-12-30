<script setup lang="ts">
/**
 * 统一的异步状态展示（设计规范 §15）：
 * - loading：骨架延迟 300ms 出现，快请求不闪烁；
 * - error：局部出错 + 重试按钮，role="alert"；
 * - empty：空态（可选图标与操作插槽）；
 * - ready：渲染默认插槽。
 */
import { onBeforeUnmount, ref, watch } from 'vue'
import AppButton from './AppButton.vue'
import Icon from './Icon.vue'
import type { IconName } from './Icon.vue'

type AsyncStateMode = 'loading' | 'error' | 'empty' | 'ready'
type SkeletonKind = 'rows' | 'cards' | 'detail' | 'block'

const props = withDefaults(
  defineProps<{
    state: AsyncStateMode
    /** 读屏播报的加载文案 */
    loadingTitle?: string
    errorTitle?: string
    errorMessage?: string
    emptyTitle?: string
    emptyMessage?: string
    emptyIcon?: IconName
    retryLabel?: string
    /** 加载骨架的布局类型 */
    skeleton?: SkeletonKind
    /** rows/cards 的数量 */
    rows?: number
    /** 骨架出现前的延迟毫秒，默认 300 */
    delay?: number
    /** 重试请求进行中时让重试按钮显示加载态 */
    retrying?: boolean
  }>(),
  {
    loadingTitle: '正在加载',
    errorTitle: '内容没有加载出来',
    emptyTitle: '这里还没有内容',
    retryLabel: '重试',
    skeleton: 'rows',
    rows: 4,
    delay: 300,
    retrying: false,
  },
)

const emit = defineEmits<{
  retry: []
}>()

const showSkeleton = ref(false)
let timer: number | undefined

function clearTimer(): void {
  if (timer !== undefined) {
    window.clearTimeout(timer)
    timer = undefined
  }
}

watch(
  () => [props.state, props.delay] as const,
  ([state, delay]) => {
    clearTimer()
    if (state !== 'loading') {
      showSkeleton.value = false
      return
    }
    if (delay <= 0) {
      showSkeleton.value = true
      return
    }
    showSkeleton.value = false
    timer = window.setTimeout(() => {
      timer = undefined
      if (props.state === 'loading') showSkeleton.value = true
    }, delay)
  },
  { immediate: true },
)

onBeforeUnmount(clearTimer)
</script>

<template>
  <slot v-if="state === 'ready'" />
  <div
    v-else-if="state === 'loading'"
    class="async-loading"
    :aria-busy="showSkeleton ? 'true' : undefined"
  >
    <div v-if="showSkeleton" role="status" :aria-label="loadingTitle">
      <slot name="loading">
        <div class="async-skeleton" :class="`async-skeleton--${skeleton}`" aria-hidden="true">
          <template v-if="skeleton === 'cards'">
            <div v-for="index in rows" :key="index" class="async-skeleton-card">
              <span class="async-sk async-sk--poster"></span>
              <span class="async-sk async-sk--title"></span>
              <span class="async-sk async-sk--text"></span>
            </div>
          </template>
          <template v-else-if="skeleton === 'detail'">
            <span class="async-sk async-sk--detail"></span>
            <span class="async-sk async-sk--title"></span>
            <span class="async-sk async-sk--text"></span>
            <span class="async-sk async-sk--text async-sk--short"></span>
          </template>
          <template v-else-if="skeleton === 'block'">
            <span class="async-sk async-sk--block"></span>
          </template>
          <template v-else>
            <div v-for="index in rows" :key="index" class="async-skeleton-row">
              <span class="async-skeleton-thumb"></span>
              <div class="async-skeleton-lines">
                <span class="async-sk async-sk--title"></span>
                <span class="async-sk async-sk--text"></span>
              </div>
            </div>
          </template>
        </div>
      </slot>
    </div>
  </div>

  <div v-else-if="state === 'error'" class="async-error" role="alert">
    <slot name="error">
      <p class="async-title">{{ errorTitle }}</p>
      <p v-if="errorMessage" class="async-desc">{{ errorMessage }}</p>
      <AppButton
        :label="retryLabel"
        variant="sec"
        size="sm"
        :state="retrying ? 'loading' : 'idle'"
        loading-text="正在重试"
        @click="emit('retry')"
      />
    </slot>
  </div>

  <div v-else class="async-empty">
    <slot name="empty">
      <span v-if="emptyIcon" class="async-empty-icon" aria-hidden="true">
        <Icon :name="emptyIcon" />
      </span>
      <p class="async-title">{{ emptyTitle }}</p>
      <p v-if="emptyMessage" class="async-desc">{{ emptyMessage }}</p>
      <slot name="empty-action" />
    </slot>
  </div>
</template>
