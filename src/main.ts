import { createApp } from 'vue'
import { createPinia } from 'pinia'
import { createRouter, createWebHashHistory } from 'vue-router'
import { Message, Modal, Select, Switch } from '@arco-design/web-vue'
import '@arco-design/web-vue/es/modal/style/css.js'
import '@arco-design/web-vue/es/select/style/css.js'
import '@arco-design/web-vue/es/switch/style/css.js'
import '@arco-design/web-vue/es/dropdown/style/css.js'
import '@arco-design/web-vue/es/message/style/css.js'
import App from './App.vue'
import Instances from './views/Instances.vue'
import InstanceDetail from './views/InstanceDetail.vue'
import Install from './views/Install.vue'
import Data from './views/Data.vue'
import Machines from './views/Machines.vue'
import MachineDetail from './views/MachineDetail.vue'
import Settings from './views/Settings.vue'
import './styles/index.scss'

const router = createRouter({
  history: createWebHashHistory(),
  routes: [
    { path: '/', name: 'instances', component: Instances },
    {
      path: '/instances/:id',
      name: 'instance-detail',
      component: InstanceDetail,
    },
    { path: '/install', name: 'install', component: Install },
    { path: '/data', name: 'data', component: Data },
    { path: '/machines', name: 'machines', component: Machines },
    { path: '/machines/:id', name: 'machine-detail', component: MachineDetail },
    { path: '/settings', name: 'settings', component: Settings },
    { path: '/:pathMatch(.*)*', redirect: '/' },
  ],
})
const app = createApp(App)
  .use(createPinia())
  .use(router)
  .use(Modal)
  .use(Select)
  .use(Switch)
Message._context = app._context
app.mount('#app')
