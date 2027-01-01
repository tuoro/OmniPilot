<script setup lang="ts">
import { computed, reactive, watchEffect } from 'vue'
import { ambientState, type AmbientLayerState } from '../../lib/ambient'
import { lightTint } from '../../lib/tint'
import { useTheme } from '../../stores/theme'

const { theme } = useTheme()
const tints = reactive<Record<string, string>>({})

watchEffect(() => {
  if (theme.value !== 'light') return
  for (const { image } of ambientState.layers) {
    if (image && tints[image] === undefined) {
      void lightTint(image).then((tint) => {
        tints[image] = tint
      })
    }
  }
})

/** 浅色主题还没有影片颜色时，用默认的柔光。 */
const resting = computed(
  () => !ambientState.layers.some((layer) => layer.active && tints[layer.image]),
)

function layerStyle(layer: AmbientLayerState): Record<string, string> {
  const picture = layer.image ? `url("${layer.image}")` : 'none'
  return {
    backgroundImage: theme.value === 'light' ? tints[layer.image] || 'none' : picture,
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
