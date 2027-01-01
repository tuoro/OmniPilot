import { onBeforeUnmount, readonly, ref, type Ref } from 'vue'

/** 与样式里的手机断点（700px）保持一致。 */
export function usePhone(): Readonly<Ref<boolean>> {
  const query = window.matchMedia('(max-width: 700px)')
  const phone = ref(query.matches)
  const update = (): void => {
    phone.value = query.matches
  }
  query.addEventListener('change', update)
  onBeforeUnmount(() => query.removeEventListener('change', update))
  return readonly(phone)
}
