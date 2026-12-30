<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { errorMessage, usersApi } from '../../api/client'
import type { User } from '../../api/types'
import { useAuth } from '../../stores/auth'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import AdminDeleteConfirm from './AdminDeleteConfirm.vue'
import UserEditSheet from './UserEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

const { user: currentUser } = useAuth()

const users = ref<User[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return users.value.length === 0 ? 'empty' : 'ready'
})

const editOpen = ref(false)
const editing = ref<User | null>(null)
const editingIsSelf = computed(
  () => editing.value !== null && currentUser.value !== null && editing.value.id === currentUser.value.id,
)

const deletingId = ref<number | null>(null)
const deleteErrors = reactive<Record<number, string>>({})

async function loadUsers(): Promise<void> {
  if (loading.value) return
  loading.value = true
  loadError.value = null
  try {
    const page = await usersApi.list({ page: 1, page_size: 200 })
    users.value = page.items
    loaded.value = true
  } catch (error) {
    loadError.value = errorMessage(error, '成员列表没有加载出来')
  } finally {
    loading.value = false
  }
}

function openCreate(): void {
  editing.value = null
  editOpen.value = true
}

function openEdit(item: User): void {
  editing.value = item
  editOpen.value = true
}

function onSaved(saved: User): void {
  const index = users.value.findIndex((item) => item.id === saved.id)
  if (index >= 0) users.value.splice(index, 1, saved)
  else users.value.push(saved)
}

function isSelf(item: User): boolean {
  return currentUser.value !== null && item.id === currentUser.value.id
}

async function removeItem(item: User): Promise<void> {
  if (deletingId.value !== null || isSelf(item)) return
  deletingId.value = item.id
  delete deleteErrors[item.id]
  try {
    await usersApi.remove(item.id)
    users.value = users.value.filter((entry) => entry.id !== item.id)
  } catch (error) {
    deleteErrors[item.id] = errorMessage(error, '成员没有删除成功')
  } finally {
    deletingId.value = null
  }
}

onMounted(() => {
  void loadUsers()
})
</script>

<template>
  <section class="sct control-users" aria-label="成员管理">
    <div class="section-head">
      <div class="sh">
        <h2>成员管理</h2>
        <span class="s">管理员可以查看全部后台配置，普通成员只能使用自己的功能</span>
      </div>
      <div class="admin-head-actions">
        <AppButton label="添加成员" icon="plus" variant="pri" size="sm" @click="openCreate" />
      </div>
    </div>

    <AsyncState
      :state="state"
      loading-title="正在加载成员"
      error-title="成员列表没有加载出来"
      :error-message="loadError ?? undefined"
      :retrying="loading"
      empty-title="还没有成员"
      empty-message="添加成员后，他们可以用自己的账号登录。"
      skeleton="rows"
      :rows="2"
      @retry="loadUsers"
    >
      <div class="admin-list">
        <article v-for="item in users" :key="item.id" class="admin-row">
          <div class="admin-row-main">
            <div class="admin-row-title">
              <span class="admin-row-name">{{ item.name }}</span>
              <Badge :label="item.is_superuser ? '管理员' : '普通成员'" />
              <Badge v-if="isSelf(item)" label="当前账号" />
            </div>
            <div class="admin-row-meta">
              <span :class="item.is_active ? 'good' : 't3'">{{ item.is_active ? '启用' : '停用' }}</span>
              <span v-if="item.email">{{ item.email }}</span>
            </div>
          </div>

          <div class="admin-row-actions">
            <AppButton label="编辑" variant="sec" size="xs" @click="openEdit(item)" />
            <AdminDeleteConfirm
              :busy="deletingId === item.id"
              :error="deleteErrors[item.id] ?? ''"
              :disabled="isSelf(item)"
              disabled-reason="当前登录账号不能删除"
              :note="`删除成员「${item.name}」后无法恢复，该成员登录的令牌会一并失效。`"
              @confirm="removeItem(item)"
            />
          </div>
        </article>
      </div>
    </AsyncState>

    <UserEditSheet
      v-model:open="editOpen"
      :user="editing"
      :is-self="editingIsSelf"
      @saved="onSaved"
    />
  </section>
</template>
