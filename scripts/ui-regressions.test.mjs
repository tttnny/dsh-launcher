import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdir, mkdtemp, open, readFile, rm, writeFile } from 'node:fs/promises'
import { createServer as createHttpServer } from 'node:http'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { test } from 'node:test'
import { createServer } from 'vite'

const { ok, equal: ae, deepEqual: ade, match: am, rejects: ar } = assert
const chromeBin =
  process.env.DSH_TEST_CHROME ??
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
const [M, OPT, DD, ALY, INS, MOR, LOC, V6] =
  '.arco-modal|.arco-select-option|.arco-dropdown-option|阿里云服务器|.section:has([title="刷新已安装版本"])|[title="更多操作"]|http://127.0.0.1:|0.1.0-rc.6'.split(
    '|',
  )
const { stringify: J, parse: jp } = JSON
const rmProfile = (d) => rm(d, { recursive: true, force: true, maxRetries: 3 })

const fixturePage = `<!doctype html><meta charset="utf-8"><div id="app"></div><script type="module">
import { api } from '/api/index.ts'
const sc = new URL(location.href).searchParams.get('scenario'), reg = { ...api }, mkKey = 'dsh-launcher.mock.v1'
localStorage.clear()
const qa = (s) => [...document.querySelectorAll(s)]
const F = window.F = window.fixture = { api, q: (s) => document.querySelector(s), qa, vis: (s) => qa(s).filter((e) => e.getBoundingClientRect().width), row: (s, t) => qa(s).find((e) => e.innerText.includes(t)), fld: (l, r = '.detail-page') => qa(r + ' .field-row').find((e) => e.querySelector('.field-label')?.innerText === l), val: (l) => F.fld(l)?.querySelector('.field-value')?.innerText.trim(), btn: (s, l) => qa(s).find((e) => e.innerText.trim() === l), has: (s, a = 'body') => document.querySelector(a)?.innerText.includes(s), pick: (s, l) => F.vis(s).find((e) => !e.disabled && (l == null || e.innerText.trim() === l)), setIn: (s, v) => { const i = document.querySelector(s); i.value = v; i.dispatchEvent(new Event('input', { bubbles: true })) }, insts: () => api.listInstances(null, true), call: (c, a) => import('/api/tauri.ts').then((m) => m.call(c, a)), store: () => import('/stores/launcher.ts').then((m) => m.useLauncherStore()), clipboard: [], starts: [], restarts: [], opens: [], health: [], saves: [], profiles: ['web', 'demo', 'pack'], actions: [] }
Object.defineProperty(navigator, 'clipboard', { value: { writeText: async (t) => F.clipboard.push(t), write: async ([i]) => F.clipboard.push(await (await i.getType('text/plain')).text()) } })
const orig = await F.insts(), local = orig.find((i) => i.id === 'i-main'), remote = orig.find((i) => i.id === 'i-remote')
const rHome = { id: 'h-remote-alt', name: '第二个远端目录', path: '/fixture/second-home', host_id: 'host-aliyun' }
const rVer = { id: 'v-remote-alt', version: '9.8.7-fixture', dir: '/fixture/version', dedicated_home: '/fixture/version-home', host_id: 'host-aliyun', bin_ready: true, path_linked: false }
const db = JSON.parse(localStorage.getItem(mkKey)), byId = (a, id) => a.find((x) => x.id === id)
db.hosts[0].data_dir = '/fixture/stale-local-path'; db.homes.push(rHome); db.versions.push(rVer)
if (sc === 'preview-contract') db.hosts.push({ ...byId(db.hosts, 'host-aliyun'), id: 'host-no-sample', display_name: '无样本主机', ssh_target: 'no-sample' })
if (sc === 'catalog' || sc === 'host-recovery') byId(db.hosts, 'host-aliyun').registry = 'https://fixture.invalid'
if (sc === 'invalid-proxy') Object.assign(db.settings, { proxy_enabled: true, proxy_url: 'missing-scheme' })
if (sc === 'duplicate' || sc === 'offline-version') Object.assign(byId(db.instances, remote.id), { home_id: rHome.id, version_id: rVer.id })
if (sc === 'offline-version') db.running[local.id] = { id: local.id, state: 'running', url: null, profile: 'web', exit_code: null }
if (sc === 'uninstall' || sc === 'remove-version-case') { const v = byId(db.versions, local.version_id), surv = byId(db.instances, 'i-exp'); db.homes.push({ ...db.homes[0], id: 'fixture-dedicated', path: v.dedicated_home }); surv.home_id = 'fixture-dedicated'; if (sc === 'remove-version-case') { db.homes.push({ ...db.homes[0], id: 'fixture-case-variant', path: v.dedicated_home.toUpperCase() }); surv.home_id = 'fixture-case-variant' } }
if (sc === 'launch-headless') { F.profiles = ['headless']; Object.assign(byId(db.instances, local.id), { default_profile: null, last_profile: null }) }
else if (sc.startsWith('launch') || sc === 'plugins') Object.assign(byId(db.instances, local.id), { default_profile: 'demo', last_profile: 'pack' })
localStorage.setItem(mkKey, JSON.stringify(db))
if (!['unreachable', 'offline-version', 'install-reentry', 'host-recovery'].includes(sc)) await api.testHostConnection('host-aliyun')
if (sc === 'unreachable' || sc === 'install-reentry') api.listHosts = async () => (await reg.listHosts()).map((h) => h.id === 'host-aliyun' ? { ...h, status: null } : h)
api.onInstanceStatus = async (cb) => ((F.status = cb), reg.onInstanceStatus(cb))
api.listProfiles = async (hid) => hid !== 'h-default' ? reg.listProfiles(hid) : F.profileReadError ? Promise.reject(new Error(F.profileReadError)) : [...F.profiles]
if (sc === 'unreachable') { let hold = true; const q = []; api.listVersions = (hid) => !hold || hid !== 'host-aliyun' ? reg.listVersions(hid) : new Promise((rs, rj) => q.push(() => reg.listVersions(hid).then(rs, rj))); F.releaseRemote = () => ((hold = false), q.splice(0).forEach((f) => f())) }
if (sc === 'install-reentry') { F.remoteVersionReads = 0; api.listVersions = (hid) => hid !== 'host-aliyun' ? reg.listVersions(hid) : (F.remoteVersionReads++, !F.holdInstallVersions ? reg.listVersions(hid) : new Promise((rs, rj) => (F.finishInstallVersions = () => reg.testHostConnection(hid).then(() => reg.listVersions(hid)).then(rs, rj)))) }
if (sc === 'host-recovery') { F.hostReads = []; for (const n of ['listHomes', 'listVersions', 'fetchAvailableVersions']) api[n] = (hid, ro) => (hid === 'host-aliyun' && !ro && F.hostReads.push(n), reg[n](hid, ro)); const lp = api.listProfiles; api.listProfiles = (hid) => (hid === 'h-remote' && F.hostReads.push('listProfiles'), lp(hid)); api.testHostConnection = (hid) => new Promise((rs, rj) => (F.finishHostTest = (ok) => ((F.finishHostTest = null), ok ? reg.testHostConnection(hid).then(rs, rj) : rs({ ok: false, message: '测试连接仍然失败' })))) }
if (sc === 'theme') { F.themes = []; window.__TAURI_INTERNALS__ = { metadata: { currentWindow: { label: 'main' } }, invoke: async (c, inp) => { if (c !== 'plugin:window|set_theme') throw new Error(c); F.themes.push(inp) } } }
if (sc === 'diagnostics') { const lp = api.listProfiles; api.listProfiles = (hid) => hid === 'h-remote' ? new Promise((rs) => (F.finishOldProfiles = () => rs(['only-old-profile']))) : lp(hid); api.checkInstanceHealth = (id, profile) => (F.health.push(id), new Promise((rs) => (F.finishHealth = () => rs({ instance_id: id, profile, findings: [] })))) }
if (sc === 'save') api.updateInstance = (inp, hid) => (F.saves.push(inp), new Promise((rs, rj) => (F.finishSave = () => reg.updateInstance(inp, hid).then(rs, rj))))
if (sc === 'address' || sc === 'remote-address') { api.listInstanceStatus = async () => (F.address ? [F.address] : []); api.getInstanceAddress = async (id) => { if (F.addressError) throw new Error(F.addressError); const a = F.reachableAddress ?? F.address; if (a?.id !== id || !a.url) throw new Error('当前没有可复制的本机地址'); return a.url } }
if (sc === 'plugins' || sc === 'plugins-starting') { const resp = { id: 'i-responder', state: 'running', profile: 'demo', url: null, exit_code: null }, man = () => ({ mode: 'managed', instanceId: resp.id, bundles: [{ name: 'fixture-plugin', rowCount: 1, enabled: true, installed: true, removable: true, optional: true }] }), rr = async () => ({ changed: true, application: 'restart-required', instanceId: resp.id, warnings: [] }); Object.assign(api, { listInstances: async (...a) => [...await reg.listInstances(...a), { ...local, id: resp.id, name: '应答实例' }], listInstanceStatus: async () => [resp], listPlugins: async () => (sc === 'plugins' || F.pluginsReady ? man() : new Promise((rs) => (F.finishPlugins = () => rs({ mode: 'not-running', bundles: [] })))), setBundleEnabled: rr, removeBundle: rr, startInstance: async (id, profile) => F.starts.push({ id, profile }), restartInstance: async (id) => F.restarts.push(id) }) }
if (sc.startsWith('launch')) { let nid = 1; Object.assign(api, { isTauri: true, subscribeWindowActions: async (cb) => ((F.notify = cb), () => {}), peekWindowAction: async () => (F.actions[0] ? { id: String(nid), action: F.actions[0] } : null), acknowledgeWindowAction: async (id) => { if (id !== String(nid)) throw new Error('unexpected window action'); F.actions.shift(); nid++ }, startInstance: async (id, profile) => { F.starts.push({ id, profile }); F.status({ id, profile, state: 'starting', url: null, exit_code: null }); if (sc === 'launch-success' || sc === 'launch-timeout') F.finishLaunch = () => F.status({ id, profile, state: 'running', url: 'http://127.0.0.1:45100', exit_code: null }); else F.status({ id, profile, state: 'exited', url: null, exit_code: 17 }) } }) }
if (sc === 'remote-address' || sc.startsWith('launch')) api.openInstanceWindow = async (id) => F.opens.push(id)
if (['tasks', 'cancel', 'complete'].includes(sc)) { const run = { id: 'fixture-task', kind: 'install-version', version: '8.0.0-fixture', label: 'fixture', host_id: 'host-local', state: 'running', percent: 21, created_at: 10, logs: ['安装进行中'], instance_id: null }; let reads = 0; api.onTaskProgress = async (cb) => ((F.progress = cb), () => {}); if (sc === 'complete') { const inst = { ...rVer, id: 'v-task-result', version: run.version, host_id: 'host-local' }; api.listTasks = async () => [{ ...run }]; api.listVersions = async (hid) => [...await reg.listVersions(hid), ...(hid === 'host-local' && run.state === 'done' ? [inst] : [])]; F.finishTask = () => ((run.state = 'done'), F.progress({ id: run.id, state: 'done', percent: 100, message: null, instance_id: null })) } else if (sc === 'cancel') { api.listTasks = async () => [{ ...run }]; api.cancelTask = async () => (Object.assign(run, { state: 'cancelled', message: '模拟取消' }), F.progress({ id: run.id, state: run.state, percent: run.percent, message: run.message, instance_id: null })) } else api.listTasks = async () => ++reads === 1 ? new Promise((rs) => (F.finishOldSnapshot = () => rs([run]))) : [{ ...run, state: 'error', message: '模拟安装失败', logs: ['保留下来的错误详情', ...Array.from({ length: 15 }, (_, i) => '收尾步骤 ' + i)] }] }
if (sc === 'catalog' || sc === 'catalog-shared') { F.catalog = {}; F.catalogCalls = []; api.fetchAvailableVersions = (hid) => new Promise((resolve, reject) => (F.catalogCalls.push(hid), (F.catalog[hid] = { resolve, reject }))) }
if (sc === 'catalog') api.listVersions = (hid) => (hid === 'host-aliyun' ? new Promise(() => {}) : reg.listVersions(hid))
if (sc === 'catalog-shared') api.fetchGithubVersions = () => new Promise((rs) => (F.github = rs))
await import('/main.ts')
</script>`
const desktopContractPage = `<!doctype html><meta charset="utf-8"><script type="module">
const calls = [], paths = ['/fixture/data', '/fixture/data/logs/latest.log', '/fixture/data/logs']
window.__TAURI_INTERNALS__ = { invoke: async (n, a) => (calls.push([n, a]), paths[calls.length - 1]) }
window.fixture = (async () => { const { api } = await import('/api/index.ts'); return { calls, results: [await api.openLauncherDirectory(), await api.openLauncherLog(), await api.openInstanceLog('i-main')] } })()
</script>`

async function until(fn, desc) {
  for (let i = 0; i < 100; i++) {
    if (await fn()) return
    await delay(80)
  }
  throw new Error(`Timed out: ${desc}`)
}
async function connect(port, rec) {
  const opt = { signal: AbortSignal.timeout(5000) }
  const ls = await (await fetch(`${LOC}${port}/json/list`, opt)).json()
  const tgt = ls.find((e) => e.type === 'page' && e.url === 'about:blank')
  ok(tgt, 'No about:blank target')
  const ws = new WebSocket(tgt.webSocketDebuggerUrl)
  await once(ws, 'open', opt).catch((e) => (ws.close(), Promise.reject(e)))
  let [ctr, fail] = [0, null]
  const pend = new Map()
  const settle = (id, err, val) => {
    const p = pend.get(id)
    if (!p) return
    ;(pend.delete(id), clearTimeout(p.tm))
    const m = err ? 'command error' : 'command complete'
    rec(m, { id, method: p.m, error: err?.message })
    err ? p.rj(err) : p.rs(val)
  }
  const disc = (e) => {
    fail ??= e
    for (const id of pend.keys()) settle(id, fail)
  }
  const on = (e, fn) => ws.addEventListener(e, fn)
  on('close', ({ code, reason }) =>
    disc(new Error(`closed ${code}: ${reason}`)),
  )
  on('error', () => disc(new Error('DevTools failed')))
  on('message', ({ data }) => {
    const { id, result, error, method: m, params: p } = jp(data)
    if (id) settle(id, error ? new Error(error.message) : undefined, result)
    else if (/^(Runtime\.exceptionThrown|Network\.loadingFailed)$/.test(m))
      rec(m, p)
    else if (m === 'Page.frameNavigated' && !p.frame.parentId)
      rec(m, { url: p.frame.url, loaderId: p.frame.loaderId })
  })
  const call = (m, params = {}, ms = 10_000) => {
    if (fail) return Promise.reject(fail)
    const id = ++ctr
    const detail = (params.url ?? params.expression)?.slice(0, 320)
    rec('command start', { id, method: m, detail })
    return new Promise((rs, rj) => {
      const tm = setTimeout(() => {
        const e = new Error(`DevTools ${m} (${id}) timed out`)
        ;(settle(id, e), (fail ??= e))
      }, ms)
      pend.set(id, { m, tm, rs, rj })
      try {
        ws.send(J({ id, method: m, params }))
      } catch (e) {
        disc(e)
      }
    })
  }
  return { socket: ws, call, failure: () => fail }
}

let conn, origin
const EO = { returnByValue: true, awaitPromise: true, replMode: true }
const ev = (expression) => conn.call('Runtime.evaluate', { ...EO, expression })
const E = async (ex, see, a) => {
  const { result, exceptionDetails: x } = await ev(ex)
  if (x) throw new Error(x.exception?.description ?? x.text)
  if (see) await T(see, a)
  return result.value
}
const K = (e) => until(() => E(e), e)
const has = (s, a = 'body') => `F.has(${J(s)},${J(a)})`
const T = (s, a) => K(has(s, a))
const NT = async (s, a) => ae(await E(has(s, a)), false)
const EQ = async (e, v) => ae(await E(e), v)
const DQ = async (e, v) => ade(await E(e), v)
const WDQ = (e, v) => K(`JSON.stringify(${e})===${J(J(v))}`)
const A = (c) => E(`await F.api.${c}`)
const C = async (s, l) => {
  const m = `F.pick(${J(s)},${l == null ? 'null' : J(l)})`
  ;(await K(`!!(${m})`), await E(`${m}.click()`))
}
const P = async (s, l, see, a) => (await C(s, l), see && (await T(see, a)))
const L = (s, v, see, a) => E(`F.setIn(${J(s)},${J(v)})`, see, a)
const R = async (n, sub = 'button.btn--primary', dd) => {
  await E(`F.row('.instance-row',${J(n)}).querySelector(${J(sub)}).click()`)
  if (dd) await C(DD, dd)
}
const DL = (q = '', see) =>
  E(
    `F.actions.push({kind:'deep_link',value:'dsh-launcher://launch?instance=i-main${q}'});F.notify()`,
    see,
  )
const goto = async (spec) => {
  const noWait = spec.endsWith('!')
  const [name, h] = (noWait ? spec.slice(0, -1) : spec).split('#')
  const url = `${origin}/__ui-regression?scenario=${name}#${h ?? '/'}`
  const n = await conn.call('Page.navigate', { url })
  ok(!n.errorText, n.errorText)
  const lid = async () =>
    (await conn.call('Page.getFrameTree')).frameTree.frame.loaderId ===
    n.loaderId
  await until(lid, `nav ${url}`)
  await K(`location.search==='?scenario=${name}'&&!!window.fixture`)
  if (!noWait) await K('!!document.querySelector(".app-shell")')
  if (name.startsWith('launch')) await K('typeof F.notify==="function"')
}
const more = async (l, n) => {
  ;(await C('.detail-page [title="更多操作"]'), await C(DD, l))
  if (n) await K(`F.clipboard.length===${n}`)
}
const N = async (h, w, no) => {
  await E(`location.hash=${J(h)}`)
  if (w) await (w.startsWith('.') ? K(`!!F.q(${J(w)})`) : T(w))
  if (no) await NT(no, w?.startsWith('.') ? w : undefined)
}
const toSet = () => C('button.tab', '设置')
const H = (l, s, a) => P('.host-bar button', l, s, a)
const B = (l, s, a) => P(`${M} button`, l, s, a)
const Ts = async (a, ...xs) => {
  for (const x of xs) await T(x, a)
}
const NTs = async (a, ...xs) => {
  for (const x of xs) await NT(x, a)
}
const S = (o, s, a) =>
  E(`F.status(${J({ exit_code: null, url: null, ...o })})`, s, a)
const stAt = async (n, p) => (
  await K(`F.starts.length===${n}`),
  await EQ(`F.starts[${n - 1}].profile`, p)
)
const lbls = () => E(`F.vis('${M} label').map(e=>[e.innerText,!!e.control])`)
const desk = async (a) => (
  await T('仅桌面支持', '.arco-message-error'),
  await NT(a)
)
const byN = (n) => `(await F.insts()).find(i=>i.name===${J(n)})`
const ae2 = (a, b) => ade(a, jp(b))
const EQj = async (e, s) => ade(await E(e), jp(s))
const evA = (s) => E(`await (async()=>{${s}})()`)
const A2 = async (s, e) => ade(await evA(s), jp(e))
const runS = (id, x) => ({
  id,
  state: 'running',
  profile: 'web',
  exit_code: null,
  ...x,
})

const SC = {
  async 'duplicate|26 duplicate a remote instance from the unfiltered instance list'() {
    await T('全部机器', '.host-chips .is-active')
    await T('服务器实例')
    await R('服务器实例', MOR, '复制实例')
    const q = `F.q('${M} input[placeholder="例如：主实例"]')?.value==='服务器实例 副本'`
    await K(q)
    await Ts(M, '9.8.7-fixture', '第二个远端目录')
    await B('创建实例', '服务器实例 副本', '.detail-page')
    const c = await E(byN('服务器实例 副本'))
    const ex = '["host-aliyun","v-remote-alt","h-remote-alt"]'
    ae2([c.host_id, c.version_id, c.home_id], ex)
  },
  async 'offline-version|group instances by machine and show the saved version while offline'() {
    const rr = '.instance-row:has([title="主机不可达"])'
    await T('服务器实例', rr)
    const g = `F.qa('.instance-group').map(x=>[x.querySelector('.group-title').textContent,x.querySelectorAll('.instance-row').length])`
    await EQj(g, '[["本机",2],["阿里云服务器",1]]')
    await EQ(`F.q('${rr} .row-meta .mono').textContent.trim()`, '9.8.7-fixture')
    await C('.host-chips button', ALY)
    await K(`!F.q('.group-head')&&F.qa('.instance-row').length===1`)
    await L('.search-input', 'no-match', '没有匹配的实例')
    await L('.search-input', '9.8.7-fixture', '服务器实例', rr)
    await C(`${rr} .inst-name`)
    await Ts('.detail-page', '主机不可达', '9.8.7-fixture')
  },
  async 'unreachable|65 switch away from an unreachable host through New Instance'() {
    await C('.host-chips button', ALY)
    await C('button', '新建实例')
    await Ts(M, ALY, '正在读取这台机器的资源')
    await NT('还没有安装 DSH 版本', M)
    await E('F.releaseRemote()', '读不到这台机器的资源', M)
    await C(`${M} .arco-select`)
    await P(OPT, '本机', 'DSH 版本', M)
    await NT('读不到这台机器的资源', M)
    await L(`${M} input[placeholder="例如：主实例"]`, '本机恢复后新建')
    await B('创建实例', '本机恢复后新建', '.detail-page')
    await EQ(`${byN('本机恢复后新建')}.host_id`, 'host-local')
  },
  async 'install-reentry#/install|returning to Install preserves the unreachable host error until retry'() {
    await H(ALY, '读不到这台机器的已安装版本', INS)
    const reads = await E('F.remoteVersionReads')
    await N('#/', '.host-chips')
    await E("F.holdInstallVersions=true;location.hash='#/install'")
    await K('!!F.q(".host-bar")')
    await NT('正在读取这台机器的版本', INS)
    await T('读不到这台机器的已安装版本', INS)
    await EQ('F.remoteVersionReads', reads)
    await C(`${INS} button`, '重试')
    await K('!!F.finishInstallVersions')
    await Ts(INS, '正在重试', '读不到这台机器的已安装版本')
    await EQ('F.remoteVersionReads', reads + 1)
    await E('F.finishInstallVersions()', V6, INS)
  },
  async 'host-recovery#/install|remote pages wait for the machine connection test before retrying'() {
    await H(ALY, '读不到这台机器的已安装版本')
    await N('#/data', '服务器默认')
    await N('#/instances/i-remote', '主机不可达')
    await toSet()
    await DQ('F.hostReads', [])
    await N('#/machines/host-aliyun')
    const tc = () => C('button', '测试连接').then(() => K('!!F.finishHostTest'))
    await tc()
    await DQ('F.hostReads', [])
    await E('F.finishHostTest(false)', '测试连接仍然失败')
    await DQ('F.hostReads', [])
    await tc()
    await N('#/install', '读不到这台机器的已安装版本')
    await E('F.finishHostTest(true)', V6, INS)
    await K("F.hostReads.includes('fetchAvailableVersions')")
    await EQ("F.hostReads.includes('listHomes')", false)
    await N('#/data')
    await K("F.hostReads.includes('listProfiles')")
    await EQ("F.hostReads.includes('listHomes')", true)
  },
  async 'host-toggle#/machines/host-aliyun|disabled machines stay in Machines and disappear from the resource pages'() {
    await P('button', '停用机器', '已停用', '.status-badge')
    await N('#/install', '.host-bar', ALY)
    await N('#/data', '.machine-bar', ALY)
    await N('#/', '.instance-row')
    await NT('服务器实例')
    await N('#/machines/host-aliyun')
    await P('button', '启用机器', '可达', '.status-badge.is-run')
    await N('#/', '服务器实例')
  },
  async 'diagnostics#/instances/i-main|21 and 27 ignore a prior diagnostic and copy the new HOME after rebinding'() {
    await C('button.tab', '诊断')
    await K('F.health.length===1')
    await N('#/instances/i-remote', '远程实例未执行依赖自检')
    await E('F.finishHealth()')
    await EQj(
      `[F.has('依赖完整','.detail-body'),F.health]`,
      '[false,["i-main"]]',
    )
    await more('复制远端路径', 1)
    await toSet()
    const pk = (l) =>
      E(`F.fld(${J(l)},'.settings-body').querySelector('.arco-select').click()`)
    await pk('DSH_HOME')
    await C(OPT, '第二个远端目录 — /fixture/second-home')
    await K('typeof F.finishOldProfiles==="function"')
    await E('F.finishOldProfiles()')
    await pk('默认 Profile')
    const vp = `F.vis('${OPT}').map(e=>e.innerText.trim())`
    await K(`${vp}.includes('web')`)
    await EQ(`${vp}.includes('only-old-profile')`, false)
    await E(`F.q('.settings-body .name-input').click()`)
    await P('.save-bar button', '保存', '没有改动', '.save-bar')
    await more('复制远端路径', 2)
    await DQ('F.clipboard', ['/home/demo/.dsh', '/fixture/second-home'])
    await more('复制远端命令', 3)
    am(await E('F.clipboard[2]'), /second-home/)
  },
  async 'launchaddr#/instances/i-remote|launch address select has port-forward and IP-direct only, no input, URL follows connection IP'() {
    await toSet()
    await E("F.q('.settings-body .launch-addr-row')")
    await T('IP 直连', '.launch-addr-row')
    await EQ("F.q('.launch-addr-row input.input') ? 1 : 0", 0)
    await EQ("!!F.q('.launch-addr-row .error-text')", false)

    const pickLa = async (label) => {
      const cur = await E(
        "F.q('.launch-addr-row .arco-select-view-value')?.innerText.trim()",
      )
      if (cur !== label) {
        await E("F.q('.launch-addr-row .arco-select').click()")
        await C(OPT, label)
        await T(label, '.launch-addr-row')
        await E('new Promise(r => setTimeout(r, 200))')
      }
    }

    await E("F.q('.launch-addr-row .arco-select').click()")
    await E('new Promise(r => setTimeout(r, 150))')
    const optsJson =
      "JSON.stringify(Array.from(document.querySelectorAll('.arco-select-dropdown li')).filter(e => e.offsetParent !== null).map(e => e.innerText.trim()))"
    await EQ(optsJson, JSON.stringify(['端口转发', 'IP 直连']))
    await E('document.body.click()')

    for (const [kind, ip] of [
      ['tailscale', '100.101.102.103'],
      ['lan', '172.20.148.15'],
      ['public', '47.98.1.2'],
    ]) {
      await E(
        "window.__mockSshAddrKind = '" +
          kind +
          "'; window.__mockSshDirectIp = '" +
          ip +
          "'",
      )
      await pickLa('IP 直连')
      await E("F.btn('.launch-addr-row button', '重新探测').click()")
      await K("F.q('.launch-addr-row').innerText.includes('" + ip + "')")
      await EQ("F.q('.launch-addr-row input.input') ? 1 : 0", 0)
      await E(
        "F.q('.port-input').value = '3099'; F.q('.port-input').dispatchEvent(new Event('input', { bubbles: true }))",
      )
      await T('/?token=…', '.launch-addr-row .addr-preview')
      await T(
        'http://' + ip + ':3099/?token=…',
        '.launch-addr-row .addr-preview',
      )
      await EQ(
        "F.q('.launch-addr-row .addr-preview').getBoundingClientRect().width > 350",
        true,
      )
    }

    await E(
      "window.__mockTailscaleBackend = 'Stopped'; window.__mockSshAddrKind = 'tailscale'",
    )
    await E("F.btn('.launch-addr-row button', '重新探测').click()")
    await T('Tailscale 未连接（当前状态 Stopped）', '.launch-addr-row')
    await EQ("F.q('.launch-addr-row input.input') ? 1 : 0", 0)
    await pickLa('端口转发')
    await EQ("!!F.q('.launch-addr-row .error-text')", false)
    await E(
      'window.__mockTailscaleBackend = undefined; window.__mockSshAddrKind = undefined',
    )

    await E("window.__mockSshAddrKind = 'lan'")
    await pickLa('IP 直连')
    await T('172.20.148.15', '.launch-addr-row')
    await E("F.btn('.save-bar button', '保存').click()")
    await T('设置已保存')
    await K(
      "(await F.insts()).find(i => i.id === 'i-remote')?.launch_address_mode === 'direct'",
    )
    await EQ(
      "(await F.insts()).find(i => i.id === 'i-remote')?.launch_address_value",
      null,
    )
    await E('window.__mockSshAddrKind = undefined')
    await C('button.tab', '概览')
    await C('button.tab', '设置')
    await toSet()
    await pickLa('端口转发')
    await E("F.btn('.save-bar button', '保存').click()")
    await T('设置已保存')
    await K(
      "(await F.insts()).find(i => i.id === 'i-remote')?.launch_address_mode === 'forward'",
    )

    await E(`(async () => {
      const db = JSON.parse(localStorage.getItem('dsh-launcher.mock.v1'))
      db.instances.find(i => i.id === 'i-remote').launch_address_mode = null
      localStorage.setItem('dsh-launcher.mock.v1', JSON.stringify(db))
      await (await F.store()).refreshInstances()
    })()`)
    await pickLa('端口转发')
    await T('端口转发', '.launch-addr-row')
    await pickLa('IP 直连')
    await EQ("F.q('.launch-addr-row input.input') ? 1 : 0", 0)
  },
  async 'launchaddr-local#/instances/i-main|local instance offers loopback, LAN, and public modes without input and blocks save when no public IP'() {
    await toSet()
    await T('启动地址', '.launch-addr-row')
    await T('回环', '.launch-addr-row')
    await EQ("F.q('.launch-addr-row input.input') ? 1 : 0", 0)

    const pickLa = async (label) => {
      const cur = await E(
        "F.q('.launch-addr-row .arco-select-view-value')?.innerText.trim()",
      )
      if (cur !== label) {
        await E("F.q('.launch-addr-row .arco-select').click()")
        await C(OPT, label)
        await T(label, '.launch-addr-row')
        await E('new Promise(r => setTimeout(r, 200))')
      }
    }

    await E("F.q('.launch-addr-row .arco-select').click()")
    await E('new Promise(r => setTimeout(r, 150))')
    const optsJson =
      "JSON.stringify(Array.from(document.querySelectorAll('.arco-select-dropdown li')).filter(e => e.offsetParent !== null).map(e => e.innerText.trim()))"
    await EQ(optsJson, JSON.stringify(['回环', '局域网', '公网']))
    await E('document.body.click()')

    await pickLa('局域网')
    await K("F.q('.launch-addr-row').innerText.includes('http://172.20.10.2')")
    await EQ("F.q('.launch-addr-row input.input') ? 1 : 0", 0)
    await EQ(
      "F.q('.launch-addr-row').getBoundingClientRect().height < 110",
      true,
    )
    await E("F.btn('.save-bar button', '保存').click()")
    await T('设置已保存')
    await K(
      "(await F.insts()).find(i => i.id === 'i-main')?.launch_address_mode === 'lan'",
    )

    await E('window.__mockLocalPublicIp = null')
    await pickLa('公网')
    await T('本机未检测到公网 IP，请改用局域网', '.launch-addr-row')
    await EQ("F.btn('.save-bar button','保存').disabled", true)

    await E("window.__mockLocalPublicIp = '47.98.1.9'")
    await E("F.btn('.launch-addr-row button', '重新探测').click()")
    await K("F.q('.launch-addr-row').innerText.includes('47.98.1.9')")
    await K("!F.btn('.save-bar button', '保存').disabled")
    await E("F.btn('.save-bar button', '保存').click()")
    await T('设置已保存')
    await K(
      "(await F.insts()).find(i => i.id === 'i-main')?.launch_address_mode === 'public'",
    )

    await pickLa('回环')
    await E("F.btn('.save-bar button', '保存').click()")
    await T('设置已保存')
    await K(
      "(await F.insts()).find(i => i.id === 'i-main')?.launch_address_mode === 'loopback'",
    )
    await E('window.__mockLocalPublicIp = undefined')
  },
  async 'launchaddr-legacy#/instances/i-remote|remote null defaults to IP direct and explicit forward stays port forward without input'() {
    await toSet()
    await T('IP 直连', '.launch-addr-row')
    await EQ("F.q('.launch-addr-row input.input') ? 1 : 0", 0)
    await NT('启动地址不能为空', '.launch-addr-row')
    await L('.settings-body .name-input', '服务器实例改名')
    await K("!F.btn('.save-bar button', '保存').disabled")
    await L('.settings-body .name-input', '服务器实例')

    await E("F.q('.launch-addr-row .arco-select').click()")
    await C(OPT, '端口转发')
    await T('端口转发', '.launch-addr-row')
    await E("F.btn('.save-bar button', '保存').click()")
    await T('设置已保存')
    await K(
      "(await F.insts()).find(i => i.id === 'i-remote')?.launch_address_mode === 'forward'",
    )
  },
  async 'save#/instances/i-main|60 and 66 reject duplicate variables and keep edits made during save dirty'() {
    await toSet()
    await C('button', '添加变量')
    const ks = '.env-line:last-of-type .env-key'
    await L(ks, ' DSH_TELEMETRY_DISABLED ', '变量名重复', '.env-field')
    await EQ("F.btn('.save-bar button','保存').disabled", true)
    await L(ks, 'DSH_NEW_TEST')
    await L('.name-input', '提交的名字')
    await C('.save-bar button', '保存')
    await K('F.saves.length===1')
    await L('.name-input', '仍需保存的草稿')
    await E('F.finishSave()', '设置已保存')
    await T('有未保存的改动', '.save-bar')
    const ex = '["提交的名字","仍需保存的草稿"]'
    await EQj('[F.saves[0].name,F.q(".name-input").value]', ex)
    await C('.save-bar button', '保存')
    await K('F.saves.length===2')
    await EQ('F.saves[1].name', '仍需保存的草稿')
    await E('F.finishSave()', '没有改动', '.save-bar')
  },
  async 'launch#/instances/i-main|20 and 24 use the default profile, preserve an explicit profile, and stop on exit'() {
    await DL('', '退出码 17')
    await EQj('[F.starts,F.opens]', '[[{"id":"i-main","profile":"demo"}],[]]')
    await DL('&profile=pack')
    await stAt(2, 'pack')
    await C('button', '启动')
    await stAt(3, 'demo')
    await N('#/', '.instance-row')
    await R('主实例')
    await stAt(4, 'demo')
    await E(`F.profiles=['fresh-profile']`)
    await R('主实例')
    await stAt(5, 'fresh-profile')
  },
  async 'launch-empty#/instances/i-main|20 only non-interactive start bootstraps an empty HOME'() {
    await E('F.profiles=[]')
    await P('button', '启动', '这个数据目录还没有 Profile')
    await C('.rail-nav button', '实例')
    await K('!!F.q(".instance-row")')
    await R('主实例')
    await T('这个数据目录里没有可用的 Profile')
    await DQ('F.starts', [])
    await DL('', '退出码 17')
    await stAt(1, 'web')
    await E(`F.profileReadError='模拟读取 Profile 失败'`)
    await DL('', '模拟读取 Profile 失败')
    await EQ('F.starts.length', 1)
  },
  async 'launch-headless#/instances/i-main|20 and 40 a deep link can bootstrap web beside a headless Profile'() {
    await DL()
    await stAt(1, 'web')
    await C('button', '启动')
    await stAt(2, 'headless')
  },
  async 'launch-success#/instances/i-main|24 deep links open after reaching a usable address'() {
    await DL()
    await K('typeof F.finishLaunch==="function"')
    await DQ('F.opens', [])
    await E('F.finishLaunch()')
    await WDQ('F.opens', ['i-main'])
  },
  async 'launch-timeout#/instances/i-main|24 a deep link with no usable address reports a timeout'() {
    await DL()
    await K('typeof F.finishLaunch==="function"')
    await delay(550)
    const adv = '(()=>{const n=Date.now;Date.now=()=>n()+125_000})()'
    await E(adv, '等待实例可以打开超时')
    await DQ('F.opens', [])
  },
  async 'mock-tasks#/settings|preview task snapshots retain running and cancelled logs and omit successful logs'() {
    const go = `F.cId=await F.api.startInstallVersionTask('9.8.1-fixture','host-local');F.dId=await F.api.startInstallVersionTask('9.8.2-fixture','host-local')`
    await E(go)
    const tk = (k) => `(await F.api.listTasks()).find(t=>t.id===F.${k})`
    await K(`${tk('cId')}.logs.length>0`)
    const run = await E(tk('cId'))
    ok(run.state === 'running' && run.logs[0].includes('npm http fetch'))
    await E('await F.api.cancelTask(F.cId)')
    const can = await E(tk('cId'))
    ae(can.state, 'cancelled')
    ade(can.logs.slice(0, run.logs.length), run.logs)
    await K(`${tk('dId')}.state==='done'`)
    await DQ(`${tk('dId')}.logs`, [])
    const logs = Array.from({ length: 60 }, (_, i) => `line ${i + 1}`)
    const q = `const{snapshotTaskLogs}=await import('/api/mock.ts'),l=${J(logs)};return['running','error','cancelled','done'].map(s=>snapshotTaskLogs({state:s,logs:l}))`
    ade(await evA(q), [logs, logs.slice(-50), logs.slice(-50), []])
  },
  async 'tasks#/install!|28 and 29 keep terminal logs when a stale startup snapshot resolves'() {
    await K('typeof F.finishOldSnapshot==="function"')
    const p = `{"id":"fixture-task","state":"error","percent":21,"message":"模拟安装失败","instance_id":null}`
    await E(`F.progress(${p});F.finishOldSnapshot()`, '模拟安装失败')
    const b = '.install-item button'
    await P(b, '查看日志', '保留下来的错误详情', '.install-log')
  },
  async 'complete#/install|29 a completion event moves the version into the installed list'() {
    await Ts('.install-item', '8.0.0-fixture', '正在安装')
    await E('F.finishTask()')
    const r = `F.qa('.list-row').some(r=>r.innerText.includes('8.0.0-fixture')&&!r.closest('.install-item'))`
    const a = `F.qa('.install-item').some(r=>r.innerText.includes('8.0.0-fixture'))`
    await K(r)
    await EQ(a, false)
  },
  async 'cancel#/install|28 a cancelled installation still shows its log'() {
    await P('.install-item button', '取消安装', '安装已取消')
    await P('.install-item button', '查看日志', '安装进行中', '.install-log')
  },
  async 'profiles#/data|34 and 07 refresh profiles and warn which running instance uses a profile'() {
    await T('demo', '.profile-pane')
    const rk = `F.profiles=['web','刷新后出现的配置'];document.body.dispatchEvent(new KeyboardEvent('keydown',{key:'r',metaKey:true,bubbles:true}))`
    await E(rk, '刷新后出现的配置', '.profile-pane')
    await NT('demo', '.profile-pane')
    const rs = { id: 'i-main', profile: 'web', state: 'running' }
    await S(rs, '实例「主实例」正在使用这个 Profile', '.profile-pane')
    const pm = async (l) => {
      const m = `F.qa('.profile-row').find(e=>e.querySelector('.profile-name').innerText==='web')`
      await E(`${m}.querySelector('button[title="更多"]').click()`)
      await P(DD, l, '请先停止这些实例', '.arco-message')
    }
    await pm('重命名')
    await EQ('!!F.q(".profile-edit")', false)
    await pm('删除')
    await NT('删除 Profile「web」？')
    await C('.rail-nav button', '机器')
    await K('location.hash==="#/machines"&&!F.q(".profile-pane")')
    await E(`F.profiles=['web','离开数据页后新增的配置']`)
    const np = '离开数据页后新增的配置'
    await P('.rail-nav button', '数据', np, '.profile-pane')
    await C('button', '新建数据目录')
    ae2(await lbls(), '[["名称",true],["目录路径",true]]')
  },
  async 'plugins#/instances/i-main|17 restart targets the actual responder and never starts the entry instance'() {
    await P('button.tab', '插件', '由实例「应答实例」提供补丁层管理')
    const rs = async (n) => {
      await T('请重启实例「应答实例」')
      await C('.plugin-panel button', '重启实例')
      await K(`F.restarts.length===${n}`)
    }
    await C('.plugin-panel .arco-switch')
    await rs(1)
    await C('.plugin-panel button', '移除')
    await B('移除')
    await rs(2)
    await EQj('[F.restarts,F.starts]', '[["i-responder","i-responder"],[]]')
  },
  async 'plugins-starting#/instances/i-main|plugins follow the instance through startup'() {
    await C('button.tab', '插件')
    await K('typeof F.finishPlugins==="function"')
    await S({ id: 'i-main', state: 'starting', profile: 'demo' })
    await E('F.finishPlugins();F.finishPlugins=null', '启动中', '.detail-page')
    await T('实例正在启动', '.plugin-panel')
    await NTs('.plugin-panel', '实例没有在运行', '重启实例', '启动实例')
    await S({ id: 'i-main', state: 'running', profile: 'demo' })
    await K('typeof F.finishPlugins==="function"')
    await E('F.finishPlugins()', '补丁层管理尚未就绪', '.plugin-panel')
    await NT('重启实例', '.plugin-panel')
    await E('F.pluginsReady=true')
    const st = {
      id: 'i-main',
      state: 'running',
      profile: 'demo',
      url: `${LOC}45100`,
    }
    await S(st, '由实例「应答实例」提供补丁层管理')
  },
  async 'machine#/machines/host-local|19 and 67 display the actual local path and associate visible labels'() {
    await T('Application Support/dsh-launcher')
    await NT('/fixture/stale-local-path')
    await P('button', '编辑', '编辑本机', M)
    const exp = (s) => s.split('|').map((x) => [x, true])
    ade(await lbls(), exp('显示名|registry（可选）|额外环境变量（可选）'))
    await B('取消')
    await N('#/machines/host-aliyun', ALY)
    await C('button', '编辑')
    const rem =
      '显示名|SSH 目标|registry（可选）|数据目录（可选）|额外环境变量（可选）'
    ade(await lbls(), exp(rem))
  },
  async 'preview-contract#/machines/host-local|60 browser preview distinguishes missing samples and desktop actions'() {
    const tp = async (...ps) => {
      for (const p of ps) await K(`!!F.q('.env-path[title="${p}"]')`)
    }
    const loc = ['/usr/local/bin/node', '/usr/local/bin/pnpm']
    const rN = '/home/demo/.nvm/versions/node/v22.14.0/bin/node'
    await tp(...loc)
    await N('#/machines/host-aliyun')
    await tp(rN, '/home/demo/.local/share/pnpm/pnpm')
    const ov = await A(
      "setToolchainOverride('pnpm','/fixture/pnpm','host-aliyun')",
    )
    ade([ov.host_id, ov.pnpm.manual_path], ['host-aliyun', '/fixture/pnpm'])
    await N('#/machines/host-no-sample', '无模拟探测样本')
    await NT('未安装')
    await N('#/machines/host-local')
    await tp(...loc)
    await EQ('!!F.q(".env-error")', false)
    for (const s of [
      '打开目录|open-data-dir',
      '查看运行日志|open-launcher-log',
    ]) {
      const [act, sc] = s.split('|')
      await goto(`${sc}#/settings`)
      await C('button', act)
      await desk('已打开')
    }
    await goto('open-instance-list-log')
    await C(`.instance-row ${MOR}`)
    await C(DD, '查看日志')
    await desk('已在访达中定位日志')
    await goto('open-instance-detail-log#/instances/i-main')
    await more('查看日志')
    await desk('已在访达中定位日志')
  },
  async 'host-parameter-contract|63 preview uses hostId and ignores host_id when reading runtime status'() {
    const q = `await Promise.all([F.api.getRuntimeStatus(false,'host-aliyun'),F.call('get_runtime_status',{host_id:'host-aliyun'})]).then(a=>a.map(({host_id,node})=>[host_id,node.path]))`
    const ex =
      '[["host-aliyun","/home/demo/.nvm/versions/node/v22.14.0/bin/node"],["host-local","/usr/local/bin/node"]]'
    await EQj(q, ex)
  },
  async 'instance-directory-contract|63 preview opens the instance directory only for a valid local instanceId'() {
    const od = (id) => A(`openInstanceDirectory(${J(id)})`)
    ae(
      await od('i-main'),
      '/Users/demo/Library/Application Support/dsh-launcher',
    )
    await ar(od('i-remote'), /DSH_HOME 目录不在本机/)
    for (const a of [undefined, { instance_id: 'i-main' }])
      await ar(
        E(`await F.call('open_instance_directory',${J(a)})`),
        /instanceId/,
      )
    await ar(od('missing-instance'), /实例不存在/)
  },
  async 'remote-location-contract|preview reads the remote location using instanceId'() {
    ae((await A(`instanceRemoteLocation('i-remote')`)).host_id, 'host-aliyun')
    const q = `await F.call('instance_remote_location',{instance_id:'i-remote'})`
    await ar(E(q), /instanceId/)
  },
  async 'download-contract|preview downloads report progress through the public API'() {
    const q = `const v=[];await F.api.downloadLauncherUpdate('1.0.0',x=>v.push(x));return v`
    ok((await evA(q)).some((v) => v > 0 && v <= 100))
  },
  async 'desktop-contract#/!|60 desktop API forwards file-opening calls and returns the native paths'() {
    const ex =
      '{"calls":[["open_launcher_directory",{}],["open_launcher_log",{}],["open_instance_log",{"instanceId":"i-main"}]],"results":["/fixture/data","/fixture/data/logs/latest.log","/fixture/data/logs"]}'
    await EQj('await window.fixture', ex)
  },
  async 'theme#/settings|54 theme settings call the window API for main'() {
    await C('button', '深色')
    await K(`F.themes.some(t=>t.label==='main'&&t.value==='dark')`)
    await EQ('document.body.getAttribute("arco-theme")', 'dark')
    await C('button', '浅色')
    await K(`F.themes.some(t=>t.label==='main'&&t.value==='light')`)
    await C('button', '跟随系统')
    await K(`F.themes.at(-1)?.value===null`)
  },
  async 'invalid-proxy#/settings|36 show an invalid saved proxy and clear the error after repair'() {
    const al = '.proxy-body [role="alert"]'
    const addr = '.proxy-body input[placeholder="http://127.0.0.1"]'
    await T('代理地址无效', al)
    await L(addr, 'http://127.0.0.1')
    await E(`F.q(${J(addr)}).dispatchEvent(new Event('change',{bubbles:true}))`)
    await K(`!F.q(${J(al)})`)
    const s = await A('getSettings()')
    const ex = '["http://127.0.0.1",true,"configured"]'
    ae2([s.proxy_url, s.proxy_enabled, s.proxy_status.state], ex)
  },
  async 'host-cache#/settings|52 host edits invalidate outstanding resource and catalog requests'() {
    const q = `const st=await F.store(),api=F.api;await st.init();const hid=st.currentHostId,homes=[],versions=[],catalog=[],q=a=>()=>new Promise((resolve,reject)=>a.push({resolve,reject}));Object.assign(api,{listHomes:q(homes),listVersions:q(versions),fetchAvailableVersions:q(catalog),fetchGithubVersions:async()=>[]});const oldR=st.loadHostResources(hid),oldC=st.refreshRemoteVersions(true);st.setHosts(st.hosts.map(h=>h.id===hid?{...h,data_dir:'/fixture/new-data',registry:'https://fixture.invalid'}:h));const newC=st.refreshRemoteVersions(true),cnt=catalog.length;homes[1].resolve([{id:'new-home'}]);versions[1].resolve([{id:'new-version'}]);homes[0].resolve([{id:'stale-home'}]);versions[0].reject('stale version error');catalog[0].reject('stale catalog error');await Promise.all([oldR,oldC]);const mid={loading:st.remoteLoading,error:st.remoteError};catalog[1]?.resolve([{version:'new-catalog'}]);await newC;return[cnt,mid,st.homes.map(h=>h.id),st.versions.map(v=>v.id),st.versionError,st.remoteVersions.map(v=>v.version),st.remoteLoading]`
    const ex =
      '[2,{"loading":true,"error":""},["new-home"],["new-version"],"",["new-catalog"],false]'
    await A2(q, ex)
  },
  async 'catalog#/install|55 release lists keep independent loading and clear offscreen errors'() {
    await K('!!F.catalog["host-local"]')
    const rej = `F.catalog['host-local'].reject('模拟本机列表读取失败')`
    await E(rej, '模拟本机列表读取失败')
    await H(ALY)
    await K('!!F.catalog["host-aliyun"]')
    await H('本机', '模拟本机列表读取失败')
    await H(ALY)
    const r1 = `F.catalog['host-local'].resolve([{version:'9.8.1-fixture'}])`
    const r2 = `F.catalog['host-aliyun'].resolve([{version:'9.8.2-fixture'}])`
    await E(r1, '正在向这台机器查询可安装的版本')
    await E(r2, '9.8.2-fixture')
    await H('本机', '9.8.1-fixture')
    await NT('模拟本机列表读取失败')
  },
  async 'local-registry-cache#/settings|changing the local npm registry and switching back reads a fresh list'() {
    const q = `const st=await F.store(),api=F.api;await st.init();const hid=st.currentHostId,calls=[];api.fetchGithubVersions=async()=>[];api.fetchAvailableVersions=async()=>(calls.push(st.hostById(hid).registry),[{version:'1.2.'+calls.length}]);for(const r of['https://a.invalid','https://b.invalid','https://a.invalid']){st.setHosts(st.hosts.map(h=>h.id===hid?{...h,registry:r}:h));await st.refreshRemoteVersions()}return[calls,st.remoteVersions[0].version]`
    const ex =
      '[["https://a.invalid","https://b.invalid","https://a.invalid"],"1.2.3"]'
    await A2(q, ex)
  },
  async 'catalog-shared#/install|shared registries reuse one request and render before GitHub'() {
    await K('!!F.catalog["host-local"]&&!!F.github')
    await H(ALY)
    const r1 = `F.catalog['host-local'].resolve([{version:'9.8.1-fixture'}])`
    await E(r1, '9.8.1-fixture', '.install-item')
    await DQ('F.catalogCalls', ['host-local'])
    const gh = `F.github([{version:'9.8.1-fixture',source:'github'},{version:'9.8.2-fixture',source:'github'}])`
    await E(gh, '9.8.2-fixture', '.install-item')
    const q = `F.qa('.install-item').map(r=>[r.querySelector('.version-name').textContent.trim(),r.innerText.includes('源码构建')])`
    await EQj(q, '[["9.8.2-fixture",true],["9.8.1-fixture",false]]')
  },
  async 'delete-instance#/instances/i-main|deleting an instance returns to the list'() {
    await toSet()
    await C('.danger-card button', '删除实例')
    await B('删除')
    await K('location.hash==="#/"')
    await K(`!(await F.insts()).some(i=>i.id==='i-main')`)
  },
  async 'address#/instances/i-remote|51 copy the latest backend address before the next status event'() {
    const set = (p, em = 1) =>
      E(
        `F.address=${J(runS('i-remote', { url: LOC + p }))};if(${em})F.status(F.address)`,
      )
    await set(45101)
    await more('复制地址', 1)
    await set(45102, 0)
    await E(`F.reachableAddress={...F.address,url:'${LOC}45112'}`)
    await more('复制地址', 2)
    await E('delete F.reachableAddress')
    await N('#/')
    await set(45103, 0)
    await R('服务器实例', MOR, '复制地址')
    await WDQ(
      'F.clipboard',
      [45101, 45112, 45103].map((p) => LOC + p),
    )
    await E(`F.addressError='当前没有可复制的本机地址'`)
    await R('服务器实例', MOR, '复制地址')
    await T('当前没有可复制的本机地址', '.arco-message-error')
    await EQ('F.clipboard.length', 3)
    await E('delete F.addressError')
    await N('#/instances/i-main', '主实例')
    const u = `F.address=${J(runS('i-main', { url: `${LOC}45104` }))};F.status({...F.address,url:'${LOC}45100'})`
    await E(u)
    await more('复制地址', 4)
    await EQ('F.clipboard[3]', `${LOC}45104`)
  },
  async 'remote-address#/instances/i-remote|50 在实例详情区分远端位置与本机可达的地址'() {
    const chk = async (r, l, er, el, id = 'i-remote') => {
      const o = runS(id, { remote_url: r, url: l })
      await E(`F.address=${J(o)};F.status(F.address)`)
      if (er) await K(`F.val('远端位置')===${J(er)}`)
      else if (er === false) await K(`!F.fld('远端位置')`)
      const k = id === 'i-main' ? '地址' : '本机可达的地址'
      if (el) await K(`F.val(${J(k)})===${J(el)}`)
    }
    const [fwd, l1] = [41080, 3080].map(
      (p) => `${LOC}${p}/dsh?token=local-token`,
    )
    const [r1, r2, r3] = [
      `${LOC}3080/dsh`,
      'http://192.0.2.10:80/dsh',
      'http://192.0.2.10:3080/dsh',
    ]
    const raw =
      'http://remote-user:remote-pass@127.0.0.1:3080/dsh?token=remote-token#private'
    await chk(raw, l1, r1, l1)
    await chk(`${r2}?token=remote-token`, fwd, r2, fwd)
    await C('.detail-page .field-value [title="复制地址"]')
    await WDQ('F.clipboard', [fwd])
    await C('.detail-page .field-value [title="打开"]')
    await K('F.opens[0]==="i-remote"')
    await chk(`${r3}?token=remote-token`, null, r3, '不可用')
    await EQ(`F.fld('本机可达的地址')?.querySelectorAll('button').length`, 0)
    await chk(null, fwd, false, fwd)
    await chk(null, null, null, '不可用')
    await chk(r3, null, r3)
    await N('#/')
    await T('服务器实例', '.instance-row.is-live')
    await NT('192.0.2.10:3080', '.app-shell')
    await N('#/instances/i-main', '主实例')
    const u4 = `${LOC}45104`
    await chk(null, u4, false, u4, 'i-main')
    await K(`!F.fld('本机可达的地址')`)
  },
  async 'remove-version-case#/settings|01 preview removal preserves a differently cased HOME'() {
    const q = `const a=F.api,v=(await a.listVersions('host-local')).find(x=>x.id==='v-rc6'),error=await a.removeVersion(v.id,'host-local','/fixture/old-home').then(()=>null,String);await a.removeVersion(v.id,'host-local',v.dedicated_home);return{remaining:(await a.listHomes('host-local')).filter(h=>h.id.startsWith('fixture-')).map(h=>h.id),error}`
    const r = await evA(q)
    ade(r.remaining, ['fixture-case-variant'])
    am(r.error, /请重新确认删除版本/)
  },
  async 'uninstall#/install|01 uninstall confirmation names the surviving HOME user'() {
    const b = `F.row('.list-row','0.1.0-rc.6')?.querySelector('button.btn--danger')`
    await K(`!!(${b})`)
    await E(`${b}.click()`, '仍被实例「实验实例」使用，会保留该目录', M)
    await B('删除', '版本 0.1.0-rc.6 已删除')
    const q = `(await F.api.listHomes('host-local')).some(h=>h.id==='fixture-dedicated')`
    ok(await E(q))
  },
}

const TMP = join(process.cwd(), 'tmp')
const mkTmp = async (p) => (
  await mkdir(TMP, { recursive: true }),
  mkdtemp(join(TMP, p))
)
test('54 the main window may set its native theme', async () => {
  const c = jp(await readFile('src-tauri/capabilities/default.json', 'utf8'))
  const p = c.permissions.includes('core:window:allow-set-theme')
  ok(c.windows.includes('main') && p)
})
test('browser profile cleanup tolerates a final burst of cache writes', async () => {
  const dir = await mkTmp('cleanup-regression-')
  const cache = join(dir, 'Default')
  await mkdir(cache)
  const code = `const{writeFileSync}=require('node:fs'),{join}=require('node:path'),p=i=>join(process.argv[1],String(i%100));for(let i=0;i<100;i++)writeFileSync(p(i),'');process.stdout.write('ready');for(let i=0,end=Date.now()+150;Date.now()<end;i++){try{writeFileSync(p(i),'')}catch(e){if(!['ENOENT','EINVAL'].includes(e.code))throw e;break}}`
  const sp = { stdio: ['ignore', 'pipe', 'inherit'] }
  const w = spawn(process.execPath, ['-e', code, cache], sp)
  const ex = once(w, 'close')
  try {
    const early = ex.then(() => Promise.reject(new Error('exited early')))
    await Promise.race([once(w.stdout, 'data'), early])
    await rmProfile(dir)
    ae((await ex)[0], 0)
    await ar(readFile(dir), { code: 'ENOENT' })
  } finally {
    ;(await ex, await rm(dir, { recursive: true, force: true }))
  }
})
async function runUiSuite(t) {
  const pdir = await mkTmp('ui-regressions-')
  let vite, http, chrome, socket, logFd, port, curSc
  const [journal, fails] = [[], []]
  const rec = (event, details) => {
    const at = new Date().toISOString()
    journal.push({ at, scenario: curSc, event, details })
    if (journal.length > 300) journal.shift()
  }
  const failLog = async (name, e) => {
    fails.push({ name, stack: String(e.stack ?? e) })
    const o = { origin, port, pid: chrome?.pid, fails, journal }
    await writeFile(join(pdir, 'failure.json'), J(o, null, 2))
  }
  try {
    const mw = (req, res) => {
      res.setHeader('Content-Type', 'text/html; charset=utf-8')
      const q = new URL(req.url, 'http://x').searchParams.get('scenario')
      res.end(q === 'desktop-contract' ? desktopContractPage : fixturePage)
    }
    const plug = {
      name: 'launcher-regression-fixtures',
      configureServer: (s) => void s.middlewares.use('/__ui-regression', mw),
    }
    const srv = { middlewareMode: true, hmr: false, ws: false }
    const cacheDir = join(pdir, 'vite-cache')
    vite = await createServer({ cacheDir, server: srv, plugins: [plug] })
    http = createHttpServer(vite.middlewares)
    ;(http.listen(0, '127.0.0.1'), await once(http, 'listening'))
    origin = `${LOC}${http.address().port}`
    logFd = await open(join(pdir, 'chrome.log'), 'w')
    const base =
      '--headless=new --enable-logging=stderr --disable-component-update --no-proxy-server --disable-background-networking --disable-sync --no-first-run --no-default-browser-check --disable-extensions --remote-debugging-address=127.0.0.1 --remote-debugging-port=0'
    const ud = `--user-data-dir=${pdir}`
    const cd = `--disk-cache-dir=${join(pdir, 'chrome-cache')}`
    const args = [...base.split(' '), ud, cd, 'about:blank']
    const env = { ...process.env, TMPDIR: pdir }
    const stdio = ['ignore', logFd.fd, logFd.fd]
    chrome = spawn(chromeBin, args, { env, stdio })
    let lerr
    chrome.once('error', (e) => (lerr = e))
    await until(async () => {
      if (lerr)
        throw new Error(`Cannot start Chrome: ${chromeBin}`, { cause: lerr })
      const st = chrome.exitCode ?? chrome.signalCode
      if (st != null) throw new Error(`Chrome exited: ${st}`)
      const f = join(pdir, 'DevToolsActivePort')
      const p = await readFile(f, 'utf8').catch(() => '')
      return (port = Number(p.split('\n')[0])) > 0
    }, 'Chrome DevToolsActivePort')
    conn = await connect(port, rec)
    socket = conn.socket
    t.diagnostic(`Chrome PID ${chrome.pid}, ${pdir}, port ${port}, ${origin}`)
    for (const m of ['Page.enable', 'Runtime.enable', 'Network.enable'])
      await conn.call(m)
    for (const [k, fn] of Object.entries(SC)) {
      const [spec, name] = k.split('|')
      curSc = name
      await t.test(name, async () => {
        try {
          ;(await goto(spec), await fn())
        } catch (e) {
          await failLog(name, e)
          throw e
        }
      })
      if (conn.failure()) throw conn.failure()
    }
  } catch (e) {
    if (!fails.length) await failLog('browser harness', e)
    throw e
  } finally {
    socket?.close()
    if (chrome?.pid && chrome.exitCode == null && chrome.signalCode == null) {
      const ex = once(chrome, 'exit')
      chrome.kill('SIGTERM')
      const tm = setTimeout(() => chrome.kill('SIGKILL'), 3000)
      await ex.finally(() => clearTimeout(tm))
    }
    ;(await logFd?.close(), http?.close(), http?.closeAllConnections())
    await vite?.close()
    fails.length
      ? t.diagnostic(`Browser failure artifacts retained in ${pdir}`)
      : await rmProfile(pdir)
  }
}
const uiOpts = { timeout: 100_000 }
test('launcher UI with simulated data and events', uiOpts, runUiSuite)
