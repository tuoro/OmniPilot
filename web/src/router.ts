import { defineComponent } from 'vue'
import { createRouter, createWebHistory, type RouteRecordRaw } from 'vue-router'

const routes: RouteRecordRaw[] = []

if (import.meta.env.DEV) {
  routes.push(
    {
      path: '/',
      redirect: '/__dev/controls',
    },
    {
      path: '/__dev/controls',
      name: 'dev-controls',
      component: () => import('./pages/DevControlsPage.vue'),
    },
  )
}

routes.push({
  path: '/:pathMatch(.*)*',
  name: 'placeholder',
  component: defineComponent({
    name: 'PlaceholderRoute',
    render: () => null,
  }),
})

export const router = createRouter({
  history: createWebHistory(import.meta.env.BASE_URL),
  routes,
})

export default router
