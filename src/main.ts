import { createApp } from 'vue'
import { createPinia } from 'pinia'
import { createRouter, createWebHashHistory } from 'vue-router'
import ArcoVue from '@arco-design/web-vue'
import '@arco-design/web-vue/dist/arco.css'
import App from './App.vue'
import './styles/index.scss'

const v = import.meta.glob('./views/*.vue')
const router = createRouter({
  history: createWebHashHistory(),
  routes: [
    ...'/,instances,Instances /instances/:id,instance-detail,InstanceDetail /install,install,Install /data,data,Data /machines,machines,Machines /machines/:id,machine-detail,MachineDetail /settings,settings,Settings'
      .split(' ')
      .map((s) => {
        const [path, name, f] = s.split(',')
        return { path, name, component: v[`./views/${f}.vue`] }
      }),
    { path: '/:pathMatch(.*)*', redirect: '/' },
  ],
})
createApp(App).use(createPinia()).use(router).use(ArcoVue).mount('#app')
