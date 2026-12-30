import { createRouter, createWebHistory, type RouteRecordRaw } from 'vue-router'
import AppShell from './components/shell/AppShell.vue'
import ShellDemoView from './pages/shell/ShellDemoView.vue'

const shellChildren: RouteRecordRaw[] = [
  {
    path: '',
    name: 'home',
    component: ShellDemoView,
    props: { page: 'home' },
    meta: { page: 'home' },
  },
  {
    path: 'search',
    name: 'search',
    component: ShellDemoView,
    props: { page: 'search' },
    meta: { page: 'search' },
  },
  {
    path: 'track',
    name: 'track',
    component: ShellDemoView,
    props: { page: 'track' },
    meta: { page: 'track' },
  },
  {
    path: 'transfer',
    name: 'transfer',
    component: ShellDemoView,
    props: { page: 'transfer' },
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
]

if (import.meta.env.DEV) {
  routes.push({
    path: '/__dev/controls',
    name: 'dev-controls',
    component: () => import('./pages/DevControlsPage.vue'),
    meta: { layout: 'dev' },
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

export default router
