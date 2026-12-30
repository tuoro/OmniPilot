<script setup lang="ts">
import { computed, nextTick, ref, useId, watch } from 'vue'
import { errorMessage, priorityProfilesApi } from '../../api/client'
import type {
  PriorityProfileRules,
  PriorityProfileView,
  ScoringWeights,
} from '../../api/types'
import {
  WEIGHT_GROUPS,
  cloneRules,
  copyProfileName,
  filterToSearchFilters,
  hasCustomWeights,
  searchFiltersToResourceFilter,
} from '../../lib/control'
import { DEFAULT_WEIGHTS } from '../../lib/scoring'
import { emptyFilters, sizeRange, type SearchFilters } from '../../lib/search'
import AppButton from '../AppButton.vue'
import Icon from '../Icon.vue'
import SegmentedControl from '../SegmentedControl.vue'
import Sheet from '../Sheet.vue'
import StepperInput from '../StepperInput.vue'
import SearchFilterPanel from '../search/SearchFilterPanel.vue'

interface EditableRule {
  label: string
  pattern: string
  amount: number
  negative: boolean
}

const props = withDefaults(
  defineProps<{
    open: boolean
    profile: PriorityProfileView | null
    copyFrom?: PriorityProfileView | null
    allProfiles: PriorityProfileView[]
  }>(),
  { copyFrom: null },
)

const emit = defineEmits<{
  'update:open': [value: boolean]
  saved: [profile: PriorityProfileView]
}>()

const TABS: { value: string; label: string }[] = [
  { value: 'filter', label: '过滤条件' },
  { value: 'weights', label: '评分权重' },
  { value: 'custom', label: '加减分' },
]

const uid = useId()
const nameId = `${uid}-name`
const descriptionId = `${uid}-description`

const tab = ref('filter')
const name = ref('')
const description = ref('')
const filters = ref<SearchFilters>(emptyFilters())
const weights = ref<ScoringWeights>({ ...DEFAULT_WEIGHTS })
const customRules = ref<EditableRule[]>([])
const originalRules = ref<PriorityProfileRules>(cloneRules(null))
const error = ref('')
const saving = ref(false)

const nameInput = ref<HTMLInputElement | null>(null)
const tabsRef = ref<HTMLElement | null>(null)
const rootRef = ref<HTMLElement | null>(null)
const customListRef = ref<HTMLElement | null>(null)

let session = 0

const title = computed(() => {
  if (props.profile) return '编辑优先级方案'
  if (props.copyFrom) return '复制优先级方案'
  return '新建优先级方案'
})

const activeTabLabel = computed(() => TABS.find((entry) => entry.value === tab.value)?.label ?? '')
const weightsChanged = computed(() => hasCustomWeights(weights.value))

function resetForm(): void {
  session += 1
  const source = props.profile ?? props.copyFrom ?? null
  const rules = cloneRules(source?.rules ?? null)
  originalRules.value = cloneRules(rules)
  name.value = props.profile ? props.profile.name : props.copyFrom ? copyProfileName(props.copyFrom.name) : ''
  description.value = source?.description ?? ''
  filters.value = filterToSearchFilters(rules.filter)
  weights.value = { ...rules.weights }
  customRules.value = rules.custom_rules.map((rule) => ({
    label: rule.label,
    pattern: rule.pattern,
    amount: Math.abs(rule.delta),
    negative: rule.delta < 0,
  }))
  tab.value = 'filter'
  error.value = ''
  saving.value = false
}

watch(
  () => props.open,
  (open) => {
    if (open) resetForm()
    else error.value = ''
  },
  { immediate: true },
)

watch(tab, () => {
  const scroller = rootRef.value?.closest('.in0')
  if (scroller instanceof HTMLElement) scroller.scrollTop = 0
})

watch(
  filters,
  () => {
    if (error.value) error.value = ''
  },
  { deep: true },
)

watch(
  customRules,
  () => {
    if (error.value) error.value = ''
  },
  { deep: true },
)

function setWeight(key: keyof ScoringWeights, value: number): void {
  weights.value[key] = value
}

function restoreWeights(): void {
  weights.value = { ...DEFAULT_WEIGHTS }
}

function onAmountInput(rule: EditableRule, event: Event): void {
  const input = event.target
  if (!(input instanceof HTMLInputElement)) return
  const digits = input.value.replace(/\D/g, '').slice(0, 4)
  const amount = digits.length > 0 ? Math.min(2000, Number(digits)) : 0
  rule.amount = amount
  const text = String(amount)
  if (input.value !== text) input.value = text
}

async function addRule(): Promise<void> {
  if (customRules.value.length >= 32) return
  customRules.value = [...customRules.value, { label: '', pattern: '', amount: 0, negative: false }]
  await nextTick()
  const rows = customListRef.value?.querySelectorAll<HTMLElement>('.crw')
  const last = rows && rows.length > 0 ? rows[rows.length - 1] : null
  last?.querySelector<HTMLInputElement>('input')?.focus()
}

function removeRule(index: number): void {
  customRules.value = customRules.value.filter((_, entryIndex) => entryIndex !== index)
}

async function focusActiveTab(): Promise<void> {
  await nextTick()
  const button = tabsRef.value?.querySelector<HTMLButtonElement>('button[aria-selected="true"]')
  button?.focus()
}

async function save(): Promise<void> {
  if (saving.value) return
  error.value = ''

  const trimmedName = name.value.trim()
  if (!trimmedName) {
    error.value = '先给方案起个名字'
    nameInput.value?.focus()
    return
  }
  const lowerName = trimmedName.toLowerCase()
  const duplicate = props.allProfiles.some(
    (profile) =>
      profile.id !== props.profile?.id && profile.name.trim().toLowerCase() === lowerName,
  )
  if (duplicate) {
    error.value = '已经有同名的方案'
    nameInput.value?.focus()
    return
  }

  const range = sizeRange(filters.value)
  if (range.error) {
    tab.value = 'filter'
    error.value = range.error
    void focusActiveTab()
    return
  }

  if (customRules.value.some((rule) => !rule.label.trim() || !rule.pattern.trim())) {
    tab.value = 'custom'
    error.value = '加减分的名称和文字都要填'
    void focusActiveTab()
    return
  }

  const rules: PriorityProfileRules = {
    filter: searchFiltersToResourceFilter(filters.value, originalRules.value.filter),
    weights: { ...weights.value },
    custom_rules: customRules.value.map((rule) => ({
      label: rule.label.trim(),
      pattern: rule.pattern.trim(),
      delta: rule.negative ? -rule.amount : rule.amount,
    })),
  }
  const payload = { name: trimmedName, description: description.value.trim(), rules }

  const current = session
  saving.value = true
  try {
    const returned = props.profile
      ? await priorityProfilesApi.update(props.profile.id, payload)
      : await priorityProfilesApi.create(payload)
    if (current !== session) return
    emit('saved', returned)
    emit('update:open', false)
  } catch (err) {
    if (current === session) error.value = errorMessage(err, '保存失败，请稍后重试')
  } finally {
    if (current === session) saving.value = false
  }
}

function cancel(): void {
  if (saving.value) return
  emit('update:open', false)
}

function onSheetOpen(value: boolean): void {
  emit('update:open', value)
}
</script>

<template>
  <Sheet
    :open="open"
    :ariaLabel="title"
    panel-class="priority-editor"
    @update:open="onSheetOpen"
  >
    <div ref="rootRef" class="pf-editor">
      <h3>{{ title }}</h3>

      <div class="pf-editor-fields">
        <div class="field">
          <label class="field-label" :for="nameId">方案名称</label>
          <div class="fld">
            <input
              :id="nameId"
              ref="nameInput"
              v-model="name"
              type="text"
              maxlength="64"
              autocomplete="off"
              placeholder="例如 收藏级电影"
              @input="error = ''"
            />
          </div>
        </div>
        <div class="field">
          <label class="field-label" :for="descriptionId">说明</label>
          <div class="fld">
            <input
              :id="descriptionId"
              v-model="description"
              type="text"
              maxlength="256"
              autocomplete="off"
              placeholder="可选，说明这个方案的用途"
              @input="error = ''"
            />
          </div>
        </div>
      </div>

      <div ref="tabsRef" class="pf-editor-tabs">
        <SegmentedControl v-model="tab" :options="TABS" ariaLabel="方案编辑分区" />
      </div>

      <div
        v-if="tab === 'filter'"
        class="pf-editor-panel"
        role="tabpanel"
        :aria-label="activeTabLabel"
      >
        <p class="pf-editor-lead t2">不符合的片源直接排除，不参与评分。</p>
        <SearchFilterPanel v-model="filters" :sites="[]" hide-sites />
      </div>

      <div
        v-else-if="tab === 'weights'"
        class="pf-editor-panel"
        role="tabpanel"
        :aria-label="activeTabLabel"
      >
        <p class="pf-editor-lead t2">每一项各给多少分，总分最高的排在最前。</p>
        <div class="wgs">
          <section v-for="group in WEIGHT_GROUPS" :key="group.label" class="wgroup">
            <h4 class="wgroup-title">{{ group.label }}</h4>
            <div
              v-for="item in group.items"
              :key="item.key"
              class="wtf"
              :class="{ ch: weights[item.key] !== DEFAULT_WEIGHTS[item.key] }"
            >
              <span class="wtf-label">{{ item.label }}</span>
              <StepperInput
                :model-value="weights[item.key]"
                :min="-5000"
                :max="5000"
                :step="50"
                :default-value="DEFAULT_WEIGHTS[item.key]"
                :ariaLabel="item.label"
                @update:model-value="setWeight(item.key, $event)"
              />
            </div>
          </section>
        </div>
      </div>

      <div v-else class="pf-editor-panel" role="tabpanel" :aria-label="activeTabLabel">
        <p class="pf-editor-lead t2">
          标题、副标题或制作组里出现这段文字，就加上或减去这些分。不区分大小写。
        </p>
        <div ref="customListRef" class="custom-list">
          <div v-for="(rule, index) in customRules" :key="index" class="crw">
            <input
              v-model="rule.label"
              class="crw-input crw-name"
              type="text"
              maxlength="48"
              autocomplete="off"
              placeholder="名称，例如 常用制作组"
              :aria-label="`第 ${index + 1} 条的名称`"
            />
            <input
              v-model="rule.pattern"
              class="crw-input crw-pattern"
              type="text"
              maxlength="64"
              autocomplete="off"
              placeholder="出现的文字"
              :aria-label="`第 ${index + 1} 条出现的文字`"
            />
            <div class="crw-sign" role="group" :aria-label="`第 ${index + 1} 条加或减`">
              <button
                type="button"
                class="crw-sign-btn"
                :class="{ on: !rule.negative }"
                :aria-pressed="!rule.negative"
                aria-label="加分"
                @click="rule.negative = false"
              >
                +
              </button>
              <button
                type="button"
                class="crw-sign-btn"
                :class="{ on: rule.negative }"
                :aria-pressed="rule.negative"
                aria-label="减分"
                @click="rule.negative = true"
              >
                −
              </button>
            </div>
            <div class="crw-amount">
              <input
                class="crw-amount-input"
                type="text"
                inputmode="numeric"
                maxlength="4"
                :value="rule.amount"
                :aria-label="`第 ${index + 1} 条的分值`"
                @input="onAmountInput(rule, $event)"
              />
              <span class="t3">分</span>
            </div>
            <button
              type="button"
              class="ib crw-remove"
              :aria-label="`删除第 ${index + 1} 条`"
              @click="removeRule(index)"
            >
              <Icon name="x" />
            </button>
          </div>
        </div>
        <div class="pf-editor-add">
          <AppButton
            label="添加一条"
            icon="plus"
            variant="sec"
            size="sm"
            :disabled="customRules.length >= 32"
            @click="addRule"
          />
          <span v-if="customRules.length >= 32" class="t3">最多 32 条</span>
        </div>
      </div>
    </div>

    <template #footer>
      <span class="pf-editor-error" role="alert">{{ error }}</span>
      <AppButton
        v-if="tab === 'weights' && weightsChanged"
        class="pf-restore-btn"
        label="恢复默认权重"
        icon="undo"
        variant="sec"
        @click="restoreWeights"
      />
      <AppButton label="取消" variant="sec" :disabled="saving" @click="cancel" />
      <AppButton
        label="保存方案"
        variant="pri"
        :state="saving ? 'loading' : 'idle'"
        loading-text="保存中…"
        @click="save"
      />
    </template>
  </Sheet>
</template>
