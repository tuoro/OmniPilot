<script setup lang="ts">
import { reactive, ref, watch } from 'vue'
import { errorMessage, extractFieldErrors, sitesApi } from '../../api/client'
import type { SiteRecord } from '../../api/types'
import AppButton from '../AppButton.vue'
import Sheet from '../Sheet.vue'
import TextField from '../TextField.vue'

const props = defineProps<{
  open: boolean
  site: SiteRecord | null
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  saved: []
}>()

const cookie = ref('')
const fieldErrors = reactive<Record<string, string>>({})
const formError = ref('')
const saving = ref(false)

function clearErrors(): void {
  for (const key of Object.keys(fieldErrors)) delete fieldErrors[key]
  formError.value = ''
}

watch(
  () => [props.open, props.site] as const,
  ([open]) => {
    if (!open) return
    cookie.value = ''
    clearErrors()
  },
  { immediate: true },
)

async function save(): Promise<void> {
  if (saving.value) return
  const site = props.site
  if (!site) return
  clearErrors()
  const value = cookie.value.trim()
  if (!value) {
    fieldErrors.cookie = '粘贴新的 Cookie 后再保存；留空不会发送请求'
    return
  }
  saving.value = true
  try {
    await sitesApi.setCookie(site.id, { cookie: value })
    emit('saved')
    emit('update:open', false)
  } catch (error) {
    const errors = extractFieldErrors(error)
    if (errors.cookie) fieldErrors.cookie = errors.cookie
    else if (errors.ua) fieldErrors.cookie = errors.ua
    else formError.value = errorMessage(error, 'Cookie 没有保存成功')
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
    :ariaLabel="site ? `更新 ${site.name} 的 Cookie` : '更新 Cookie'"
    panel-class="admin-sheet"
    @update:open="(value: boolean) => emit('update:open', value)"
  >
    <h3>更新 Cookie</h3>
    <p class="d0">
      {{ site?.name ?? '站点' }} 的 Cookie 只显示脱敏内容。粘贴新的 Cookie 后保存；留空不会修改，也不会把脱敏值发回后端。
    </p>

    <div class="admin-form">
      <TextField
        v-model="cookie"
        label="Cookie"
        type="password"
        placeholder="不修改就留空"
        :error="fieldErrors.cookie"
      />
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
