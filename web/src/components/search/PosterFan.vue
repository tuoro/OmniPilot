<script setup lang="ts">
import { computed, ref } from 'vue'

export interface FanPoster {
  key: string
  title: string
  caption: string
  poster: string
}

const props = defineProps<{ items: FanPoster[] }>()
const emit = defineEmits<{ pick: [key: string] }>()

const active = ref<string | null>(null)
const broken = ref(new Set<string>())

/** 第一张在正中，其余依次排到左右两侧。 */
const cards = computed(() =>
  props.items
    .filter((item) => !broken.value.has(item.key))
    .map((item, index) => {
      const step = Math.ceil(index / 2)
      return { ...item, offset: index % 2 === 1 ? -step : step, depth: step }
    }),
)
const current = computed(() => props.items.find((item) => item.key === active.value) ?? null)
</script>

<template>
  <section class="fan" aria-label="从你的影片开始找片源">
    <div class="fan-stage">
      <button
        v-for="card in cards"
        :key="card.key"
        type="button"
        :class="{ on: card.key === active }"
        :style="{ '--o': card.offset, '--d': card.depth, zIndex: 10 - card.depth }"
        :aria-label="`搜索 ${card.title} 的片源，${card.caption}`"
        @pointerenter="active = card.key"
        @pointerleave="active = null"
        @focus="active = card.key"
        @blur="active = null"
        @click="emit('pick', card.key)"
      >
        <img :src="card.poster" alt="" crossorigin="anonymous" decoding="async" @error="broken.add(card.key)" />
      </button>
    </div>
    <p class="fan-cap">
      <template v-if="current"><b>{{ current.title }}</b>{{ current.caption }}</template>
      <template v-else>点一张海报，直接找它的片源</template>
    </p>
  </section>
</template>
