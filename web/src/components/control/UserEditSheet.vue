<script setup lang="ts">
import { reactive, ref, watch } from 'vue'
import { errorMessage, extractFieldErrors, usersApi } from '../../api/client'
import type { User, UserCreateRequest, UserPatchRequest } from '../../api/types'
import AppButton from '../AppButton.vue'
import Sheet from '../Sheet.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'

const props = defineProps<{
  open: boolean
  user: User | null
  isSelf: boolean
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  saved: [user: User]
}>()

const FIELD_KEYS = new Set(['name', 'password', 'is_active', 'is_superuser'])

const name = ref('')
const password = ref('')
const isActive = ref(true)
const isSuperuser = ref(false)

const fieldErrors = reactive<Record<string, string>>({})
const formError = ref('')
const saving = ref(false)

function clearErrors(): void {
  for (const key of Object.keys(fieldErrors)) delete fieldErrors[key]
  formError.value = ''
}

function reset(): void {
  clearErrors()
  const item = props.user
  if (item) {
    name.value = item.name
    isActive.value = item.is_active
    isSuperuser.value = item.is_superuser
  } else {
    name.value = ''
    isActive.value = true
    isSuperuser.value = false
  }
  password.value = ''
}

watch(
  () => [props.open, props.user] as const,
  ([open]) => {
    if (open) reset()
  },
  { immediate: true },
)

function applyServerError(error: unknown): void {
  const errors = extractFieldErrors(error)
  let mapped = false
  for (const [key, message] of Object.entries(errors)) {
    if (FIELD_KEYS.has(key)) {
      fieldErrors[key] = message
      mapped = true
    }
  }
  if (!mapped) formError.value = errorMessage(error, '成员没有保存成功')
}

function validatePassword(required: boolean): string | null {
  const value = password.value.trim()
  if (!value) {
    if (required) {
      fieldErrors.password = '设置登录密码（8 至 128 个字符）'
      return null
    }
    return ''
  }
  const length = Array.from(value).length
  if (length < 8 || length > 128) {
    fieldErrors.password = '密码长度须为 8 至 128 个字符'
    return null
  }
  return value
}

function validateName(): string | null {
  const value = name.value.trim()
  if (!value) {
    fieldErrors.name = '填写用户名'
    return null
  }
  return value
}

async function save(): Promise<void> {
  if (saving.value) return
  clearErrors()
  const item = props.user
  const nameValue = validateName()
  const passwordValue = validatePassword(!item)
  if (nameValue === null || passwordValue === null) return

  if (item) {
    const payload: UserPatchRequest = {}
    if (nameValue !== item.name) payload.name = nameValue
    if (passwordValue) payload.password = passwordValue
    if (!props.isSelf) {
      if (isActive.value !== item.is_active) payload.is_active = isActive.value
      if (isSuperuser.value !== item.is_superuser) payload.is_superuser = isSuperuser.value
    }
    if (Object.keys(payload).length === 0) {
      emit('update:open', false)
      return
    }
    saving.value = true
    try {
      const saved = await usersApi.update(item.id, payload)
      emit('saved', saved)
      emit('update:open', false)
    } catch (error) {
      applyServerError(error)
    } finally {
      saving.value = false
    }
    return
  }

  const payload: UserCreateRequest = {
    name: nameValue,
    password: passwordValue,
    is_active: isActive.value,
    is_superuser: isSuperuser.value,
  }
  saving.value = true
  try {
    const saved = await usersApi.create(payload)
    emit('saved', saved)
    emit('update:open', false)
  } catch (error) {
    applyServerError(error)
  } finally {
    saving.value = false
  }
}

function cancel(): void {
  if (saving.value) return
  emit('update:open', false)
}
</script>

<template>
  <Sheet
    :open="open"
    :ariaLabel="user ? '编辑成员' : '添加成员'"
    panel-class="admin-sheet"
    @update:open="(value: boolean) => emit('update:open', value)"
  >
    <h3>{{ user ? '编辑成员' : '添加成员' }}</h3>
    <p class="d0">
      {{
        user
          ? '密码留空表示不修改；当前登录账号不能删除，也不能把自己降为普通成员或停用。'
          : '新成员创建后可以直接用用户名和密码登录。'
      }}
    </p>

    <div class="admin-form">
      <div class="admin-form-grid">
        <TextField
          v-model="name"
          class="field-span"
          label="用户名"
          placeholder="1 至 50 个字符"
          :maxlength="50"
          :error="fieldErrors.name"
        />
        <TextField
          v-model="password"
          class="field-span"
          label="密码"
          type="password"
          :placeholder="user ? '不修改就留空' : '8 至 128 个字符'"
          :error="fieldErrors.password"
        />
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>管理员</span>
          <small v-if="isSelf">不能修改当前登录账号的管理员身份</small>
          <small v-else>管理员可以看到并修改站点、下载器、成员与系统设置</small>
        </div>
        <ToggleSwitch v-model="isSuperuser" ariaLabel="管理员" :disabled="isSelf" />
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>启用账号</span>
          <small v-if="isSelf">不能停用当前登录账号</small>
          <small v-else>停用后该成员无法登录</small>
        </div>
        <ToggleSwitch v-model="isActive" ariaLabel="启用账号" :disabled="isSelf" />
      </div>
    </div>

    <template #footer>
      <span class="pf-editor-error" role="alert">{{ formError }}</span>
      <AppButton label="取消" variant="sec" :disabled="saving" @click="cancel" />
      <AppButton
        label="保存"
        variant="pri"
        :state="saving ? 'loading' : 'idle'"
        loading-text="保存中…"
        @click="save"
      />
    </template>
  </Sheet>
</template>
