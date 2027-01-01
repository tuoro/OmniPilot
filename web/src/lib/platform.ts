/** 快捷键提示按系统写：苹果用 ⌘，Windows、Linux 用 Ctrl。 */
export const MOD_KEY = /Mac|iPhone|iPad|iPod/.test(navigator.platform) ? '⌘' : 'Ctrl'

export const PALETTE_KEY = MOD_KEY === '⌘' ? '⌘K' : 'Ctrl K'
