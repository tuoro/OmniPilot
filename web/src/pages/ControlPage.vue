<script setup lang="ts">
import { computed, watch } from 'vue'
import { useRoute } from 'vue-router'
import Icon from '../components/Icon.vue'
import AutomationSection from '../components/control/AutomationSection.vue'
import DownloadersSection from '../components/control/DownloadersSection.vue'
import McpAccessSection from '../components/control/McpAccessSection.vue'
import MediaServersSection from '../components/control/MediaServersSection.vue'
import PlaybackThrottleSection from '../components/control/PlaybackThrottleSection.vue'
import PriorityProfilesSection from '../components/control/PriorityProfilesSection.vue'
import SettingsBlock from '../components/control/SettingsBlock.vue'
import SitesSection from '../components/control/SitesSection.vue'
import UsersSection from '../components/control/UsersSection.vue'
import WatchersSection from '../components/control/WatchersSection.vue'
import WebhooksSection from '../components/control/WebhooksSection.vue'
import { CONTROL_SECTIONS, useSectionSummaries } from '../lib/controlSections'
import {
  API_TOKEN_SETTINGS,
  COOKIECLOUD_SETTINGS,
  DOUBAN_SETTINGS,
  MUSIC_SETTINGS,
  TMDB_SETTINGS,
} from '../lib/settingDefs'
import { usePhone } from '../lib/viewport'
import { useAuth } from '../stores/auth'

const { isSuperuser } = useAuth()
const route = useRoute()
const phone = usePhone()

const sections = computed(() =>
  CONTROL_SECTIONS.filter((section) => isSuperuser.value || section.everyone),
)
const requested = computed(() =>
  sections.value.find((section) => section.id === route.params.section),
)
/** 电脑上总有一个分区开着；手机先看列表，点进去才有内容。 */
const active = computed(() => requested.value ?? (phone.value ? undefined : sections.value[0]))
const activeIndex = computed(() => sections.value.findIndex((item) => item === active.value))

const { summaries, refresh } = useSectionSummaries()
watch(
  // 离开一个分区时刷新现状：刚才可能改过它。
  [sections, active],
  () => void refresh(sections.value.map((section) => section.id)),
  { immediate: true },
)
</script>

<template>
  <div class="control-page">
    <div class="wrap">
      <header class="ph" :class="{ sub: phone && active }">
        <RouterLink v-if="phone && active" class="cc-back" :to="{ name: 'control' }">
          <Icon name="left" />控制中心
        </RouterLink>
        <h1 v-else>控制中心</h1>
      </header>

      <div class="cc">
        <nav v-if="!phone || !active" class="cc-nav" aria-label="控制中心分区">
          <span
            v-if="active"
            class="cc-mark"
            :style="{ '--i': activeIndex }"
            aria-hidden="true"
          />
          <RouterLink
            v-for="section in sections"
            :key="section.id"
            class="cc-item"
            :class="{ on: section === active }"
            :to="{ name: 'control', params: { section: section.id } }"
            :aria-current="section === active ? 'page' : undefined"
          >
            <Icon :name="section.icon" />
            <span class="cc-label">{{ section.label }}</span>
            <span class="cc-now el" :class="{ warn: summaries[section.id]?.warn }">
              {{ summaries[section.id]?.text }}
            </span>
            <Icon v-if="phone" name="right" class="cc-go" />
          </RouterLink>
        </nav>

        <Transition name="cc" mode="out-in">
          <div v-if="active" :key="active.id" class="cc-body">
            <template v-if="active.id === 'sites'">
              <SitesSection />
              <SettingsBlock
                title="CookieCloud"
                note="从浏览器同步各站点的登录状态"
                :items="COOKIECLOUD_SETTINGS"
              />
            </template>
            <template v-else-if="active.id === 'downloads'">
              <DownloadersSection />
              <PlaybackThrottleSection />
            </template>
            <template v-else-if="active.id === 'library'">
              <WatchersSection />
              <MediaServersSection />
            </template>
            <PriorityProfilesSection v-else-if="active.id === 'profiles'" />
            <AutomationSection v-else-if="active.id === 'automation'" />
            <template v-else-if="active.id === 'sources'">
              <SettingsBlock title="TMDB" note="识别影片、海报和剧集信息" :items="TMDB_SETTINGS" />
              <SettingsBlock title="豆瓣" note="补充中文片名和评分" :items="DOUBAN_SETTINGS" />
              <SettingsBlock
                title="TheAudioDB"
                note="补全专辑封面和简介"
                :items="MUSIC_SETTINGS"
              />
            </template>
            <template v-else-if="active.id === 'ai'">
              <McpAccessSection />
              <template v-if="isSuperuser">
                <WebhooksSection />
                <SettingsBlock
                  title="外部调用"
                  note="脚本和插件调用接口时使用"
                  :items="API_TOKEN_SETTINGS"
                />
              </template>
            </template>
            <UsersSection v-else-if="active.id === 'members'" />
          </div>
        </Transition>
      </div>
    </div>
  </div>
</template>
