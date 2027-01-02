<script setup lang="ts">
import { computed, onBeforeUnmount, reactive, watchEffect } from 'vue'
import { ambientState, type AmbientLayerState } from '../../lib/ambient'
import { darkTint, lightTint } from '../../lib/tint'
import { useTheme } from '../../stores/theme'

const { theme } = useTheme()
const tints = reactive({ light: {} as Record<string, string>, dark: {} as Record<string, string> })
const active = computed(() => ambientState.layers.find((layer) => layer.active)?.image)

watchEffect(() => {
  const known = tints[theme.value]
  const tint = theme.value === 'light' ? lightTint : darkTint
  for (const { image } of ambientState.layers) {
    if (image && known[image] === undefined) {
      void tint(image).then((value) => {
        known[image] = value
      })
    }
  }
})

/** 浅色主题还没有影片颜色时，用默认的柔光。 */
const resting = computed(() => !active.value || !tints.light[active.value])

/**
 * 手机的状态栏和 Safari 工具栏后面画不到氛围光，只看得见页面底色，
 * 所以深色的底色也跟着影片走；新的颜色算出来之前保持原样。
 */
const setEdge = (value: string) => document.documentElement.style.setProperty('--edge', value)

watchEffect(() => {
  const edge = theme.value === 'dark' && active.value ? tints.dark[active.value] : ''
  if (edge !== undefined) setEdge(edge)
})
onBeforeUnmount(() => setEdge(''))

function layerStyle(layer: AmbientLayerState): Record<string, string> {
  const picture = layer.image ? `url("${layer.image}")` : 'none'
  return {
    backgroundImage: theme.value === 'light' ? tints.light[layer.image] || 'none' : picture,
    '--ao': String(layer.opacity),
  }
}
</script>

<template>
  <div v-if="ambientState.visible || theme === 'light'" class="amb" aria-hidden="true">
    <i v-if="theme === 'light'" class="rest" :class="{ on: resting }"></i>
    <i
      v-for="(layer, index) in ambientState.layers"
      :key="index"
      :class="{ on: layer.active }"
      :style="layerStyle(layer)"
    ></i>
  </div>
</template>
