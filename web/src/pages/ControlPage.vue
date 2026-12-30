<script setup lang="ts">
import AutomationSection from '../components/control/AutomationSection.vue'
import DownloadersSection from '../components/control/DownloadersSection.vue'
import McpAccessSection from '../components/control/McpAccessSection.vue'
import MediaServersSection from '../components/control/MediaServersSection.vue'
import PriorityProfilesSection from '../components/control/PriorityProfilesSection.vue'
import SitesSection from '../components/control/SitesSection.vue'
import SystemSettingsSection from '../components/control/SystemSettingsSection.vue'
import UsersSection from '../components/control/UsersSection.vue'
import WatchersSection from '../components/control/WatchersSection.vue'
import WebhooksSection from '../components/control/WebhooksSection.vue'
import { useAuth } from '../stores/auth'

const { isSuperuser } = useAuth()
</script>

<template>
  <div class="control-page">
    <div class="wrap">
      <header class="ph">
        <h1>控制中心</h1>
      </header>

      <McpAccessSection />
      <PriorityProfilesSection />

      <template v-if="isSuperuser">
        <AutomationSection />
        <WebhooksSection />
        <SitesSection />
        <DownloadersSection />
        <MediaServersSection />
        <WatchersSection />
        <UsersSection />
        <SystemSettingsSection />
      </template>
    </div>
  </div>
</template>
