<script setup lang="ts">
import { computed, onBeforeUnmount, reactive, ref } from 'vue'
import { errorMessage, priorityProfilesApi } from '../../api/client'
import type { PriorityProfileView } from '../../api/types'
import { profileBoundCount, profileGistPage, profileUsageCount } from '../../lib/control'
import { useAuth } from '../../stores/auth'
import {
  profiles,
  profilesError,
  profilesLoaded,
  refreshAllLive,
  subscriptions,
  subscriptionsError,
  subscriptionsLoaded,
} from '../../stores/live'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Fold from '../Fold.vue'
import Icon from '../Icon.vue'
import Popover from '../Popover.vue'
import PriorityProfileEditor from './PriorityProfileEditor.vue'

type SectionState = 'loading' | 'error' | 'empty' | 'ready'

const { isSuperuser } = useAuth()
const retrying = ref(false)
const cardErrors = reactive<Record<number, string>>({})

const profilesState = computed<SectionState>(() => {
  if (profilesLoaded.value) return profiles.value.length === 0 ? 'empty' : 'ready'
  return profilesError.value ? 'error' : 'loading'
})

const gistMap = computed(
  () =>
    new Map(profiles.value.map((profile) => [profile.id, profileGistPage(profile.rules, 6)])),
)

async function retryLoad(): Promise<void> {
  if (retrying.value) return
  retrying.value = true
  try {
    await refreshAllLive()
  } finally {
    retrying.value = false
  }
}

function usageText(profile: PriorityProfileView): string {
  if (!subscriptionsLoaded.value) {
    return subscriptionsError.value ? '追更数量暂时无法统计' : '正在统计追更…'
  }
  const count = profileUsageCount(profile, subscriptions.value)
  return count > 0 ? `${count} 部追更在用` : '没有追更在用'
}

function deleteImpactText(profile: PriorityProfileView): string {
  if (!subscriptionsLoaded.value) {
    return subscriptionsError.value
      ? '追更列表没有加载出来，无法确认受影响的追更数。删除后，绑定这个方案的追更会改用默认方案。'
      : '正在统计受影响的追更…删除后，绑定这个方案的追更会改用默认方案。'
  }
  const count = profileBoundCount(profile.id, subscriptions.value)
  if (count > 0) return `${count} 部追更正在使用这个方案，删除后这些追更会改用默认方案。`
  return '没有追更在用这个方案。删除后不能恢复。'
}

/* ---------- 更多菜单 ---------- */

const menuProfileId = ref<number | null>(null)
const menuOpen = ref(false)
const menuAnchor = ref<HTMLElement | null>(null)
const menuProfile = computed(
  () => profiles.value.find((profile) => profile.id === menuProfileId.value) ?? null,
)

function closeMenu(): void {
  menuOpen.value = false
}

function onMenuOpen(open: boolean): void {
  if (!open) closeMenu()
}

function openMenu(profile: PriorityProfileView, event: MouseEvent): void {
  const target = event.currentTarget
  if (!(target instanceof HTMLElement)) return
  if (menuOpen.value && menuProfileId.value === profile.id) {
    closeMenu()
    return
  }
  menuAnchor.value = target
  menuProfileId.value = profile.id
  menuOpen.value = true
}

/* ---------- 设为默认 ---------- */

async function setDefault(profile: PriorityProfileView): Promise<void> {
  closeMenu()
  delete cardErrors[profile.id]
  try {
    const updated = await priorityProfilesApi.update(profile.id, { is_default: true })
    profiles.value = profiles.value.map((entry) => {
      if (entry.id === updated.id) return updated
      return updated.is_default ? { ...entry, is_default: false } : entry
    })
  } catch (error) {
    cardErrors[profile.id] = errorMessage(error, '设为默认失败，请稍后重试')
  }
}

/* ---------- 删除（行内二次确认） ---------- */

const deletingId = ref<number | null>(null)
const deletingBusy = ref(false)

function beginDelete(profile: PriorityProfileView): void {
  closeMenu()
  if (profile.is_default) return
  delete cardErrors[profile.id]
  deletingId.value = profile.id
}

function cancelDelete(): void {
  if (deletingBusy.value) return
  deletingId.value = null
}

async function confirmDelete(profile: PriorityProfileView): Promise<void> {
  if (deletingBusy.value || profile.is_default) return
  deletingBusy.value = true
  delete cardErrors[profile.id]
  try {
    await priorityProfilesApi.remove(profile.id)
    profiles.value = profiles.value.filter((entry) => entry.id !== profile.id)
    subscriptions.value = subscriptions.value.map((subscription) =>
      subscription.priority_profile_id === profile.id
        ? { ...subscription, priority_profile_id: null }
        : subscription,
    )
    if (deletingId.value === profile.id) deletingId.value = null
    if (menuProfileId.value === profile.id) closeMenu()
  } catch (error) {
    cardErrors[profile.id] = errorMessage(error, '删除失败，请稍后重试')
  } finally {
    deletingBusy.value = false
  }
}

/* ---------- 新建 / 编辑 / 复制 ---------- */

const editorOpen = ref(false)
const editing = ref<PriorityProfileView | null>(null)
const copying = ref<PriorityProfileView | null>(null)

function openCreate(): void {
  editing.value = null
  copying.value = null
  editorOpen.value = true
}

function openEdit(profile: PriorityProfileView): void {
  editing.value = profile
  copying.value = null
  editorOpen.value = true
}

function copyProfile(profile: PriorityProfileView): void {
  closeMenu()
  editing.value = null
  copying.value = profile
  editorOpen.value = true
}

function upsertProfile(saved: PriorityProfileView): void {
  const exists = profiles.value.some((entry) => entry.id === saved.id)
  let next = profiles.value.map((entry) => {
    if (entry.id === saved.id) return saved
    return saved.is_default ? { ...entry, is_default: false } : entry
  })
  if (!exists) next = [...next, saved]
  profiles.value = next
  delete cardErrors[saved.id]
}

function onSaved(saved: PriorityProfileView): void {
  upsertProfile(saved)
}

function onEditorOpen(value: boolean): void {
  editorOpen.value = value
}

onBeforeUnmount(() => {
  closeMenu()
})
</script>

<template>
  <section class="sct control-profiles" aria-labelledby="control-profiles-title">
    <div class="section-head">
      <div class="sh">
        <h2 id="control-profiles-title">优先级方案</h2>
        <span class="s">决定先下哪个片源，搜源和追更都按它来</span>
      </div>
      <AppButton
        v-if="isSuperuser"
        label="新建方案"
        icon="plus"
        variant="sec"
        size="sm"
        @click="openCreate"
      />
    </div>

    <p
      v-if="profilesLoaded && !subscriptionsLoaded && subscriptionsError"
      class="control-inline-note t3"
      role="alert"
    >
      追更列表没有加载出来，暂时无法统计每个方案在用的追更数。
      <button type="button" class="text-link" @click="retryLoad">重试</button>
    </p>

    <AsyncState
      :state="profilesState"
      loading-title="正在加载优先级方案"
      error-title="优先级方案没有加载出来"
      :error-message="profilesError ?? undefined"
      :retrying="retrying"
      empty-title="还没有优先级方案"
      empty-message="没有方案时，搜源和追更使用内置评分。"
      skeleton="cards"
      :rows="3"
      @retry="retryLoad"
    >
      <div class="profile-grid">
        <article v-for="profile in profiles" :key="profile.id" class="profile-card">
          <div class="profile-head">
            <h3 class="profile-name el">{{ profile.name }}</h3>
            <span v-if="profile.is_default" class="bd">默认</span>
            <button
              v-if="isSuperuser"
              type="button"
              class="ib profile-more"
              :aria-label="`${profile.name}的更多操作`"
              :aria-haspopup="true"
              :aria-expanded="menuOpen && menuProfileId === profile.id ? 'true' : 'false'"
              @click="openMenu(profile, $event)"
            >
              <Icon name="more" />
            </button>
          </div>

          <p v-if="profile.description.trim()" class="profile-desc t2">{{ profile.description }}</p>

          <div class="profile-gist">
            <span v-for="(item, index) in gistMap.get(profile.id)?.shown ?? []" :key="index">
              {{ item }}
            </span>
            <span v-if="(gistMap.get(profile.id)?.more ?? 0) > 0" class="profile-gist-more">
              还有 {{ gistMap.get(profile.id)?.more }} 项
            </span>
          </div>

          <div class="profile-foot">
            <span class="profile-usage t2">{{ usageText(profile) }}</span>
            <AppButton
              v-if="isSuperuser"
              label="编辑"
              variant="sec"
              size="sm"
              @click="openEdit(profile)"
            />
          </div>

          <p v-if="cardErrors[profile.id]" class="control-inline-error" role="alert">
            {{ cardErrors[profile.id] }}
          </p>

          <Fold :open="deletingId === profile.id && !profile.is_default">
            <div class="profile-delete">
              <p class="profile-delete-text">{{ deleteImpactText(profile) }}</p>
              <div class="profile-delete-actions">
                <AppButton
                  label="取消"
                  variant="sec"
                  size="sm"
                  :disabled="deletingBusy"
                  @click="cancelDelete"
                />
                <AppButton
                  label="删除"
                  variant="dng"
                  size="sm"
                  :state="deletingBusy ? 'loading' : 'idle'"
                  loading-text="删除中…"
                  @click="confirmDelete(profile)"
                />
              </div>
            </div>
          </Fold>
        </article>
      </div>
    </AsyncState>

    <Popover
      v-if="isSuperuser"
      :open="menuOpen"
      :anchor="menuAnchor"
      :ariaLabel="menuProfile ? `${menuProfile.name}的更多操作` : '方案操作'"
      :width="220"
      @update:open="onMenuOpen"
    >
      <template v-if="menuProfile">
        <button
          v-if="!menuProfile.is_default"
          type="button"
          class="pop-item"
          @click="setDefault(menuProfile)"
        >
          <span>设为默认</span>
          <Icon name="check" />
        </button>
        <button type="button" class="pop-item" @click="copyProfile(menuProfile)">
          <span>复制一份</span>
          <Icon name="copy" />
        </button>
        <template v-if="!menuProfile.is_default">
          <hr />
          <button type="button" class="pop-item" @click="beginDelete(menuProfile)">
            <span class="bad">删除</span>
            <Icon name="x" />
          </button>
        </template>
      </template>
    </Popover>

    <PriorityProfileEditor
      v-if="isSuperuser"
      :open="editorOpen"
      :profile="editing"
      :copy-from="copying"
      :all-profiles="profiles"
      @update:open="onEditorOpen"
      @saved="onSaved"
    />
  </section>
</template>
