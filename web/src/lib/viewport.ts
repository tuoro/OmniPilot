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

/**
 * 双指放大时给 <html> 加 `zoomed`，样式据此少叠几层全屏画面（见 glass.css）。
 * 安卓「桌面版网站」的初始缩放小于 1，所以比较宽度，不看 `scale`。
 */
export function watchPinchZoom(): void {
  const viewport = window.visualViewport
  const root = document.documentElement
  viewport?.addEventListener('resize', () => {
    root.classList.toggle('zoomed', viewport.width < root.clientWidth * 0.95)
  })
}
