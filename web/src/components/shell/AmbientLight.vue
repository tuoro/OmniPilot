<script setup lang="ts">
import { ambientState, type AmbientLayerState } from '../../lib/ambient'

function layerStyle(layer: AmbientLayerState): Record<string, string> {
  return {
    backgroundImage: layer.image ? `url("${layer.image}")` : 'none',
    '--ao': String(layer.opacity),
  }
}
</script>

<template>
  <div v-if="ambientState.visible" class="amb" aria-hidden="true">
    <i
      v-for="(layer, index) in ambientState.layers"
      :key="index"
      :class="{ on: layer.active }"
      :style="layerStyle(layer)"
    ></i>
  </div>
</template>
