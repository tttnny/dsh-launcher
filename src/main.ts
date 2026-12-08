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
import './styles/index.scss'

const router = createRouter({
  history: createWebHashHistory(),
  routes: [
    { path: '/', name: 'instances', component: Instances },
    {
      path: '/instances/:id',
      name: 'instance-detail',
      component: () => import('./views/InstanceDetail.vue'),
    },
    {
      path: '/install',
      name: 'install',
      component: () => import('./views/Install.vue'),
    },
    {
      path: '/data',
      name: 'data',
      component: () => import('./views/Data.vue'),
    },
    {
      path: '/machines',
      name: 'machines',
      component: () => import('./views/Machines.vue'),
    },
    {
      path: '/machines/:id',
      name: 'machine-detail',
      component: () => import('./views/MachineDetail.vue'),
    },
    {
      path: '/settings',
      name: 'settings',
      component: () => import('./views/Settings.vue'),
    },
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
