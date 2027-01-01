import './styles/fonts.css'
import './styles/tokens.css'
import './styles/base.css'
import './styles/glass.css'
import './styles/controls.css'
import './styles/shell.css'
import './styles/states.css'
import './styles/auth.css'
import './styles/home.css'
import './styles/search.css'
import './styles/track.css'
import './styles/transfer.css'
import './styles/control.css'
import './styles/admin.css'
import './styles/music.css'

import { createApp } from 'vue'
import App from './App.vue'
import { watchPinchZoom } from './lib/viewport'
import router from './router'
import { initTheme } from './stores/theme'

initTheme()
watchPinchZoom()
createApp(App).use(router).mount('#app-root')
