<script setup lang="ts">
import { useAuth } from '../stores/auth'
import MusicLibrary from '../components/music/MusicLibrary.vue'
import MusicSearch from '../components/music/MusicSearch.vue'

const { user, isSuperuser } = useAuth()
</script>

<template>
  <div class="music-page">
    <!-- 管理员：本地资料库；普通成员：只保留 MusicBrainz 搜索，不挂载资料库组件，也就不会读缓存或调用扫描、写标签。 -->
    <MusicLibrary v-if="isSuperuser" :user-id="user?.id ?? null" />
    <MusicSearch v-else />
  </div>
</template>
