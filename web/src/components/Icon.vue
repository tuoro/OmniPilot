<script lang="ts">
export const ICON_NAMES = [
  'home',
  'search',
  'track',
  'xfer',
  'music',
  'ctrl',
  'plus',
  'check',
  'x',
  'pause',
  'play',
  'down',
  'right',
  'left',
  'get',
  'up',
  'dn',
  'copy',
  'key',
  'link',
  'undo',
  'folder',
  'gauge',
  'scan',
  'bell',
  'chart',
  'cc',
  'tv',
  'ai',
  'hook',
  'edit',
  'disc',
  'theme',
  'film',
  'clip',
  'clock',
  'filter',
  'more',
  'minus',
  'user',
] as const

export type IconName = (typeof ICON_NAMES)[number]

const ICONS: Record<IconName, string> = {
  user: '<circle cx="12" cy="8.4" r="3.9"/><path d="M4.800 19.800c.9-3.700 3.800-5.600 7.200-5.600s6.300 1.900 7.200 5.600"/>',
  home: '<path d="M4 10.8 12 4l8 6.8M6 9.4V18.6c0 .8.6 1.4 1.4 1.4h9.2c.8 0 1.4-.6 1.4-1.4V9.4"/>',
  search: '<circle cx="10.7" cy="10.7" r="6.4"/><path d="m15.5 15.5 4.9 4.9"/>',
  track:
    '<rect x="3.4" y="8" width="17.2" height="12" rx="3"/><path d="M6.2 5h11.6"/><path class="fl" d="M10.3 11.2v5.6l4.8-2.8z"/>',
  xfer: '<path d="M8 4v14.5M8 18.500 4.200 14.700M8 18.500l3.800-3.800M16 20V5.500M16 5.500l-3.800 3.800M16 5.500l3.800 3.800"/>',
  music:
    '<path d="M9.200 17.400V6.300L19 4.200v11"/><circle cx="6.700" cy="17.400" r="2.500"/><circle cx="16.500" cy="15.200" r="2.500"/>',
  ctrl: '<path d="M4 7.500h8.500M18 7.500h2M4 16.500h2M11.500 16.500H20"/><circle cx="15.200" cy="7.500" r="2.600"/><circle cx="8.800" cy="16.500" r="2.600"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  check: '<path d="m5.500 12.600 4.300 4.200 8.700-9.400"/>',
  x: '<path d="m6.500 6.500 11 11M17.500 6.500l-11 11"/>',
  pause: '<path d="M8.700 5.500v13M15.300 5.500v13" stroke-width="2.600"/>',
  play: '<path class="fl" d="M8 5.200v13.600c0 .6.700 1 1.200.6l10-6.800c.4-.3.4-.9 0-1.200l-10-6.800c-.5-.4-1.200 0-1.200.6z"/>',
  down: '<path d="m6.500 9.500 5.500 5.500 5.500-5.500"/>',
  right: '<path d="m9.500 6.500 5.500 5.500-5.500 5.500"/>',
  left: '<path d="M14.500 6.500 9 12l5.500 5.500"/>',
  get: '<path d="M12 4.500v10M12 14.500l-4-4M12 14.500l4-4M5 19.500h14"/>',
  up: '<path d="M12 19V5.500M12 5.500l-5 5M12 5.500l5 5"/>',
  dn: '<path d="M12 5v13.500M12 18.500l-5-5M12 18.500l5-5"/>',
  copy: '<rect x="8.500" y="8.500" width="11" height="11" rx="2.600"/><path d="M15.500 5.700A2.300 2.300 0 0 0 13.300 4H6.800A2.800 2.800 0 0 0 4 6.800v6.500c0 1 .7 1.900 1.700 2.200"/>',
  key: '<circle cx="8" cy="15.500" r="4"/><path d="m11 12.500 7.500-7.500M15.500 8l2.700 2.700"/>',
  link: '<path d="M10 14a4 4 0 0 0 5.700 0l3.100-3.100a4 4 0 1 0-5.700-5.700l-1 1M14 10a4 4 0 0 0-5.700 0l-3.100 3.100a4 4 0 1 0 5.700 5.700l1-1"/>',
  undo: '<path d="M8.500 5 4.500 9l4 4M5 9h9.500a5 5 0 0 1 0 10H9"/>',
  folder:
    '<path d="M3.500 7.500c0-1.100.9-2 2-2h3.700l2 2.200h7.300c1.100 0 2 .9 2 2v7.300c0 1.100-.9 2-2 2h-13c-1.100 0-2-.9-2-2z"/>',
  gauge: '<path d="M4.200 16.500a8.500 8.500 0 1 1 15.600 0M12 14l3.500-4.500"/>',
  scan: '<path d="M19.500 12a7.500 7.500 0 1 1-2.300-5.400M19.500 4.500v3.800h-3.800"/>',
  bell: '<path d="M6 10a6 6 0 0 1 12 0c0 4.500 1.700 5.800 1.700 6.700H4.300C4.300 15.800 6 14.500 6 10zM10 19.700a2.200 2.200 0 0 0 4 0"/>',
  chart: '<path d="M5 19v-6M10 19V5M15 19v-9M20 19V8"/>',
  cc: '<rect x="3.500" y="5.500" width="17" height="13" rx="3"/><path d="M7 11.500h4M13 11.500h4M7 15h7"/>',
  tv: '<rect x="3.500" y="5" width="17" height="11.500" rx="2.400"/><path d="M8.500 20h7"/>',
  ai: '<path d="M12 3.800c.7 4.600 2.700 7 7.700 8.200-5 1.200-7 3.600-7.700 8.200-.7-4.600-2.700-7-7.700-8.200 5-1.200 7-3.600 7.700-8.200z"/>',
  hook: '<circle cx="7" cy="16.500" r="3"/><circle cx="17" cy="16.500" r="3"/><circle cx="12" cy="7" r="3"/><path d="M10.500 9.600 8.500 14M10 16.500h4M13.600 9.500l2 4.300"/>',
  edit: '<path d="m5 19 .8-3.700L16 5.100a2 2 0 0 1 2.900 2.900L8.700 18.200z"/>',
  disc: '<circle cx="12" cy="12" r="8.200"/><circle cx="12" cy="12" r="2.200"/>',
  theme: '<circle cx="12" cy="12" r="8"/><path class="fl" d="M12 4a8 8 0 0 1 0 16z"/>',
  film: '<rect x="4" y="4.500" width="16" height="15" rx="3"/><path d="M8.500 4.500v15M15.500 4.500v15M4 12h16"/>',
  clip: '<path d="M9 5H7.500a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2h9a2 2 0 0 0 2-2V7a2 2 0 0 0-2-2H15"/><rect x="9" y="3.500" width="6" height="3.500" rx="1.400"/>',
  clock: '<circle cx="12" cy="12" r="8"/><path d="M12 7.500V12l3 2"/>',
  filter: '<path d="M4.500 7h15M7.500 12h9M10.500 17h3"/>',
  more: '<path class="fl" d="M6 10.400a1.600 1.600 0 1 0 0 3.200 1.600 1.600 0 0 0 0-3.200zM12 10.400a1.600 1.600 0 1 0 0 3.200 1.600 1.600 0 0 0 0-3.200zM18 10.400a1.600 1.600 0 1 0 0 3.200 1.600 1.600 0 0 0 0-3.200z"/>',
  minus: '<path d="M5 12h14"/>',
}

export function getIconMarkup(name: IconName): string {
  return `<svg class="i" viewBox="0 0 24 24" aria-hidden="true" focusable="false">${ICONS[name]}</svg>`
}
</script>

<script setup lang="ts">
import { computed } from 'vue'

const props = defineProps<{
  name: IconName
}>()

const markup = computed(() => ICONS[props.name])
</script>

<template>
  <svg
    class="i"
    viewBox="0 0 24 24"
    aria-hidden="true"
    focusable="false"
    v-html="markup"
  ></svg>
</template>
