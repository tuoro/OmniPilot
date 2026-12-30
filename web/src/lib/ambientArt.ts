import type { ShellPageId } from './shellPages'

type Palette = readonly [base: string, mid: string, accent: string, glow: string]

const PALETTES: Record<ShellPageId, Palette> = {
  home: ['#07101f', '#152a5a', '#6b4bc9', '#ef9aae'],
  search: ['#061a1c', '#103a3d', '#2a9186', '#d6bf78'],
  track: ['#171026', '#3a1d55', '#a95092', '#f0a068'],
  transfer: ['#151006', '#3a2c16', '#a77c3b', '#e8c17b'],
  music: ['#0c1226', '#202c63', '#4f60c6', '#e28fb4'],
  control: ['#0b1517', '#1b3b36', '#478a6b', '#c5d287'],
}

function svgData(svg: string): string {
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg).replace(/[()]/g, (char) => `%${char.charCodeAt(0).toString(16)}`)}`
}

function ambientSvg(page: ShellPageId): string {
  const [base, mid, accent, glow] = PALETTES[page]
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 900 600"><defs><linearGradient id="b" x1="0" y1="0" x2="1" y2="1"><stop stop-color="${base}"/><stop offset=".56" stop-color="${mid}"/><stop offset="1" stop-color="${accent}"/></linearGradient><radialGradient id="g1" cx=".2" cy=".2" r=".7"><stop stop-color="${glow}" stop-opacity=".78"/><stop offset="1" stop-color="${glow}" stop-opacity="0"/></radialGradient><radialGradient id="g2" cx=".84" cy=".74" r=".68"><stop stop-color="${accent}" stop-opacity=".95"/><stop offset="1" stop-color="${accent}" stop-opacity="0"/></radialGradient></defs><rect width="900" height="600" fill="url(#b)"/><rect width="900" height="600" fill="url(#g1)"/><rect width="900" height="600" fill="url(#g2)"/><ellipse cx="620" cy="210" rx="300" ry="150" fill="${glow}" opacity=".16"/><ellipse cx="200" cy="470" rx="330" ry="170" fill="${base}" opacity=".32"/></svg>`
}

export const AMBIENT_IMAGES: Record<ShellPageId, string> = Object.fromEntries(
  (Object.keys(PALETTES) as ShellPageId[]).map((page) => [page, svgData(ambientSvg(page))]),
) as Record<ShellPageId, string>
