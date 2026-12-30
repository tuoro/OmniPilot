import { createRouter, createWebHistory, type RouteLocationNormalized, type RouteRecordRaw } from 'vue-router'
import AppShell from './components/shell/AppShell.vue'
import HomePage from './pages/HomePage.vue'
import SearchPage from './pages/SearchPage.vue'
import TrackPage from './pages/TrackPage.vue'
import TransferPage from './pages/TransferPage.vue'
import ShellDemoView from './pages/shell/ShellDemoView.vue'
import { ensureAuthReady, setAuthNavigator, useAuth } from './stores/auth'

const shellChildren: RouteRecordRaw[] = [
  {
    path: '',
    name: 'home',
    component: HomePage,
    meta: { page: 'home' },
  },
  {
    path: 'search',
    name: 'search',
    component: SearchPage,
    meta: { page: 'search' },
  },
  {
    path: 'track',
    name: 'track',
    component: TrackPage,
    meta: { page: 'track' },
  },
  {
    path: 'transfer',
    name: 'transfer',
    component: TransferPage,
    meta: { page: 'transfer' },
  },
  {
    path: 'music',
    name: 'music',
    component: ShellDemoView,
    props: { page: 'music' },
    meta: { page: 'music' },
  },
  {
    path: 'control',
    name: 'control',
    component: ShellDemoView,
    props: { page: 'control' },
    meta: { page: 'control' },
  },
]

const routes: RouteRecordRaw[] = [
  {
    path: '/',
    component: AppShell,
    children: shellChildren,
  },
  {
    path: '/setup',
    name: 'setup',
    component: () => import('./pages/SetupPage.vue'),
    meta: { layout: 'auth' },
  },
  {
    path: '/login',
    name: 'login',
    component: () => import('./pages/LoginPage.vue'),
    meta: { layout: 'auth' },
  },
]

if (import.meta.env.DEV) {
  routes.push({
    path: '/__dev/controls',
    name: 'dev-controls',
    component: () => import('./pages/DevControlsPage.vue'),
    meta: { layout: 'dev', dev: true },
  })
}

routes.push({
  path: '/:pathMatch(.*)*',
  redirect: '/',
})

export const router = createRouter({
  history: createWebHistory(import.meta.env.BASE_URL),
  routes,
})

function redirectQuery(to: RouteLocationNormalized): Record<string, string> {
  if (!to.fullPath || to.fullPath === '/') return {}
  if (to.name === 'login' || to.name === 'setup') return {}
  return { redirect: to.fullPath }
}

router.beforeEach(async (to) => {
  // 控件总览仅 DEV 注册，免登录直达。
  if (to.meta.dev === true) return true

  const auth = useAuth()
  if (!auth.authReady.value) await ensureAuthReady()

  const bootFailed = auth.bootError.value !== null
  const authed = auth.isAuthenticated.value
  const isLogin = to.name === 'login'
  const isSetup = to.name === 'setup'

  if (bootFailed) {
    // 无法确定初始化状态：已恢复本地会话则离线可用，否则只展示登录页（页内就地提示重试）。
    if (authed) {
      if (isLogin || isSetup) return { path: '/' }
      return true
    }
    if (isLogin) return true
    return { name: 'login', query: redirectQuery(to) }
  }

  if (!auth.initialized.value) {
    if (authed) return true
    return isSetup ? true : { name: 'setup' }
  }

  if (!authed) {
    if (isLogin) return true
    if (isSetup) return { name: 'login' }
    return { name: 'login', query: redirectQuery(to) }
  }

  if (isLogin || isSetup) return { path: '/' }
  return true
})

setAuthNavigator((target) => {
  if (target.target === 'setup') {
    void router.replace({ name: 'setup' })
    return
  }
  if (target.redirect) {
    void router.replace({ name: 'login', query: { redirect: target.redirect } })
  } else {
    void router.replace({ name: 'login' })
  }
})

export default router
