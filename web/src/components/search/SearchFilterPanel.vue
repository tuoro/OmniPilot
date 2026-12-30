<script setup lang="ts">
import { computed } from 'vue'
import type { SiteOption } from '../../api/types'
import {
  FILTER_GROUPS,
  sizeRange,
  type SearchFilters,
} from '../../lib/search'
import FilterChip from '../FilterChip.vue'
import ToggleSwitch from '../ToggleSwitch.vue'

const model = defineModel<SearchFilters>({ required: true })

withDefaults(
  defineProps<{
    sites: SiteOption[]
    /** 优先级方案编辑器复用本面板时隐藏站点分组。 */
    hideSites?: boolean
  }>(),
  {
    hideSites: false,
  },
)

const sizeError = computed(() => sizeRange(model.value).error)

function toggleSite(id: number): void {
  const current = model.value.sites
  model.value.sites = current.includes(id) ? current.filter((entry) => entry !== id) : [...current, id]
}
</script>

<template>
  <div class="fpn">
    <p class="t2 fh">标签点一下是只要，再点一下是不要，点第三下取消。</p>

    <div v-for="group in FILTER_GROUPS" :key="group.key" class="fg">
      <em>{{ group.label }}</em>
      <div class="chs">
        <FilterChip
          v-for="option in group.options"
          :key="option.value"
          v-model="model[group.key][option.value]"
          tri-state
          :label="option.label"
        />
      </div>
    </div>

    <div class="fg">
      <em>体积和做种</em>
      <div class="chs nl">
        <input
          v-model="model.minSize"
          class="nin"
          type="text"
          inputmode="decimal"
          maxlength="7"
          placeholder="不限"
          aria-label="最小体积"
        />
        <span>到</span>
        <input
          v-model="model.maxSize"
          class="nin"
          type="text"
          inputmode="decimal"
          maxlength="7"
          placeholder="不限"
          aria-label="最大体积"
        />
        <span>GB</span>
      </div>
      <div class="chs nl">
        <span>至少</span>
        <input
          v-model="model.minSeeders"
          class="nin"
          type="text"
          inputmode="numeric"
          maxlength="10"
          placeholder="不限"
          aria-label="最少做种"
        />
        <span>人做种</span>
      </div>
      <p v-if="sizeError" class="bad fe" role="alert">{{ sizeError }}</p>
    </div>

    <div class="fg">
      <em>关键词</em>
      <label class="fld">
        <span>包含</span>
        <input
          v-model="model.include"
          type="text"
          autocomplete="off"
          spellcheck="false"
          placeholder="任一关键词，逗号分隔"
          aria-label="包含关键词"
        />
      </label>
      <label class="fld">
        <span>屏蔽</span>
        <input
          v-model="model.exclude"
          type="text"
          autocomplete="off"
          spellcheck="false"
          placeholder="命中任一屏蔽词就排除"
          aria-label="屏蔽关键词"
        />
      </label>
    </div>

    <div class="fg">
      <em>其他</em>
      <label class="sw0">
        <span>只要免费</span>
        <ToggleSwitch v-model="model.freeOnly" ariaLabel="只要免费" />
      </label>
      <label class="sw0">
        <span>排除 H&amp;R</span>
        <ToggleSwitch v-model="model.excludeHr" ariaLabel="排除 H&R" />
      </label>
    </div>

    <div v-if="!hideSites" class="fg wide">
      <em>站点</em>
      <div v-if="sites.length > 0" class="chs">
        <button
          v-for="site in sites"
          :key="site.id"
          type="button"
          class="chip"
          :class="{ on: model.sites.includes(site.id) }"
          :aria-pressed="model.sites.includes(site.id)"
          @click="toggleSite(site.id)"
        >
          {{ site.name }}
        </button>
      </div>
      <p v-else class="t3 fe">还没有启用的站点。</p>
    </div>
  </div>
</template>
