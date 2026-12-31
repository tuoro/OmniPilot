<script setup lang="ts">
import { ambientState, type AmbientLayerState } from '../../lib/ambient'
import { useTheme } from '../../stores/theme'

// 影片颜色盖白以后会发灰发脏，浅色主题固定用中性底色。
const { theme } = useTheme()

function layerStyle(layer: AmbientLayerState): Record<string, string> {
  return {
    backgroundImage: layer.image ? `url("${layer.image}")` : 'none',
    '--ao': String(layer.opacity),
  }
}
</script>

<template>
  <div v-if="ambientState.visible && theme === 'dark'" class="amb" aria-hidden="true">
    <i
      v-for="(layer, index) in ambientState.layers"
      :key="index"
      :class="{ on: layer.active }"
      :style="layerStyle(layer)"
    ></i>
  </div>
</template>
