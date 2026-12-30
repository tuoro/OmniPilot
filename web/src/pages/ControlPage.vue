<script setup lang="ts">
import AutomationSection from '../components/control/AutomationSection.vue'
import McpAccessSection from '../components/control/McpAccessSection.vue'
import PriorityProfilesSection from '../components/control/PriorityProfilesSection.vue'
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

        <section id="control-admin-slot" class="sct control-admin-slot">
          <slot name="admin-sections">
            <div class="control-admin-card">
              <h2>后台管理</h2>
              <p>站点、下载器、媒体服务器、目录监控、成员管理与系统设置</p>
              <p class="t3">这些分区将在后续步骤接入这里</p>
            </div>
          </slot>
        </section>
      </template>
    </div>
  </div>
</template>
