import { ref } from 'vue'

/** 外壳的轻量 UI 状态：命令面板、引擎菜单、下载胶囊折叠。 */
export const paletteOpen = ref(false)
export const engineOpen = ref(false)
export const tabsCollapsed = ref(false)
/** 页面顶部正在显示影片大图。 */
export const heroVisible = ref(false)

export function useShell() {
  return {
    paletteOpen,
    engineOpen,
    tabsCollapsed,
  }
}
