import type { SettingDef } from '../components/control/SettingsBlock.vue'

export const TMDB_SETTINGS: readonly SettingDef[] = [
  { key: 'tmdb.api_key', label: 'API Key', fallback: '没有填写', secret: true },
  {
    key: 'tmdb.base_url',
    label: '接口地址',
    fallback: '默认地址',
    placeholder: 'https://api.themoviedb.org/3',
  },
]

export const DOUBAN_SETTINGS: readonly SettingDef[] = [
  { key: 'douban.enabled', label: '启用豆瓣', fallback: '', toggle: true },
  {
    key: 'douban.base_url',
    label: '接口地址',
    fallback: '默认地址',
    placeholder: 'https://frodo.douban.com/api/v2',
  },
]

export const MUSIC_SETTINGS: readonly SettingDef[] = [
  { key: 'music.theaudiodb_api_key', label: 'API Key', fallback: '没有填写', secret: true },
]

export const COOKIECLOUD_SETTINGS: readonly SettingDef[] = [
  {
    key: 'cookiecloud.host',
    label: '服务地址',
    fallback: '没有填写',
    placeholder: 'https://cookiecloud.example.com',
  },
  { key: 'cookiecloud.key', label: '用户 KEY', fallback: '没有填写', secret: true },
  { key: 'cookiecloud.password', label: '端对端加密密码', fallback: '没有填写', secret: true },
  {
    key: 'cookiecloud.blacklist',
    label: '不同步的域名',
    fallback: '没有',
    placeholder: 'example.com, another.com',
    hint: '多个域名用逗号分隔。',
  },
]

export const API_TOKEN_SETTINGS: readonly SettingDef[] = [
  {
    key: 'auth.api_token',
    label: 'API Token',
    fallback: '没有填写',
    secret: true,
    hint: '16 到 256 个英文字符，不能有空格。更换或清除后，正在使用它的脚本和插件会立即失效。',
  },
]
