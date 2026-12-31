<script setup lang="ts">
import { computed } from 'vue'
import type { RowPushState, SearchRow } from '../../lib/search'
import AppButton from '../AppButton.vue'
import BadgeList from '../BadgeList.vue'
import Fold from '../Fold.vue'
import PromoTag from '../PromoTag.vue'
import ScoreBar from '../ScoreBar.vue'
import ScoreBreakdown from '../ScoreBreakdown.vue'

const props = withDefaults(
  defineProps<{
    row: SearchRow
    expanded: boolean
    pushed: boolean
    pushState?: RowPushState
    /** 按名称搜索的结果：不谈画质评分，只显示名称和站点副标题。 */
    plain?: boolean
  }>(),
  {
    pushState: () => ({ phase: 'idle', error: '' }),
  },
)

/** 分辨率和来源决定画质，单独写成一行大字，其余特性仍是小标签。 */
const HEADLINE = new Set(['4K', '1080P', '720P', 'SD', 'REMUX', 'BLU-RAY', 'BLURAY', 'WEB-DL', 'WEBRIP', 'HDTV'])
const headline = computed(() => props.row.badges.filter((badge) => HEADLINE.has(badge)).join(' '))
const traits = computed(() => props.row.badges.filter((badge) => !HEADLINE.has(badge)))

const emit = defineEmits<{
  toggle: []
  push: []
}>()
</script>

<template>
  <div class="rr" :class="{ top1: props.row.best && !props.plain, plain: props.plain }">
    <div
      class="rm"
      :role="props.plain ? undefined : 'button'"
      :tabindex="props.plain ? undefined : 0"
      :aria-expanded="props.plain ? undefined : props.expanded"
      :aria-label="`${props.row.title}，${props.row.siteName}，${props.row.sizeText}，${props.row.seeders} 做种${props.plain ? '' : `，评分 ${props.row.total}`}`"
      @click="emit('toggle')"
      @keydown.enter.prevent="emit('toggle')"
      @keydown.space.prevent="emit('toggle')"
    >
      <ScoreBar v-if="!props.plain" :score="props.row.total" :max="props.row.max" :best="props.row.best" />

      <span class="rn">
        <span class="rq">
          <b v-if="props.plain" class="el">{{ props.row.title }}</b>
          <template v-else>
            <b v-if="headline">{{ headline }}</b>
            <BadgeList :labels="traits" />
          </template>
        </span>
        <span class="mm t2 num">
          <span class="mm-site">{{ props.row.siteName }}</span>
          <span>{{ props.row.sizeText }}</span>
          <span :class="{ bad: props.row.seeders === 0 }">{{ props.row.seeders }} 做种</span>
          <span v-if="props.row.promoLabel">{{ props.row.promoLabel }}</span>
        </span>
        <span v-if="props.pushState.phase === 'error'" class="el rel bad" role="alert">
          {{ props.pushState.error || '推送失败' }}
        </span>
        <span v-else class="el rel">
          {{ props.plain ? props.row.item.torrent_info?.description : props.row.title }}
        </span>
      </span>

      <span class="cx">{{ props.row.siteName }}</span>
      <span class="e num">{{ props.row.sizeText }}</span>
      <span class="e num" :class="{ bad: props.row.seeders === 0 }">{{ props.row.seeders }}</span>
      <span class="cx">
        <PromoTag :download-factor="props.row.downloadFactor" :upload-factor="props.row.uploadFactor" />
      </span>

      <span class="push-cell" @click.stop @keydown.stop>
        <AppButton
          v-if="props.pushed"
          variant="done"
          size="sm"
          :label="props.pushState.phase === 'duplicate' ? '已在下载' : '已推送'"
          disabled
        />
        <AppButton
          v-else-if="props.pushState.phase === 'loading'"
          variant="sec"
          size="sm"
          label="推送"
          state="loading"
          loading-text="推送中"
        />
        <AppButton
          v-else
          variant="sec"
          size="sm"
          :label="props.pushState.phase === 'error' ? '重试' : '推送'"
          @click="emit('push')"
        />
      </span>
    </div>

    <Fold v-if="!props.plain" :open="props.expanded">
      <div class="bk-row">
        <ScoreBreakdown
          :parts="props.row.score.parts"
          :total="props.row.score.total"
          :max="props.row.score.max"
          :by="props.row.score.by"
        />
      </div>
    </Fold>
  </div>
</template>
