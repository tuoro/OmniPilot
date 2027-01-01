import { defineConfig, type Plugin } from 'vite'
import vue from '@vitejs/plugin-vue'
import tailwindcss from '@tailwindcss/vite'

/** 在线演示（`--mode demo`）：先装上浏览器里的模拟后端，再启动应用。 */
const demo: Plugin = {
  name: 'demo',
  transformIndexHtml: {
    order: 'pre',
    handler: (html) =>
      html.replace('<script type="module"', '<script type="module" src="/demo/main.ts"></script>\n    $&'),
  },
}

export default defineConfig(({ mode }) => ({
  plugins: [vue(), tailwindcss(), mode === 'demo' && demo],
  server: {
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:3001',
        changeOrigin: true,
      },
      '/health': {
        target: 'http://127.0.0.1:3001',
        changeOrigin: true,
      },
    },
  },
  build: {
    target: 'es2022',
    cssCodeSplit: true,
    reportCompressedSize: true,
  },
}))
