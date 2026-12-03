import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdir, mkdtemp, open, readFile, rm, writeFile } from 'node:fs/promises'
import { createServer as createHttpServer } from 'node:http'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { test } from 'node:test'
import { createServer } from 'vite'

const chromeBinary =
  process.env.DSH_TEST_CHROME ??
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'

const fixturePage = `<!doctype html><meta charset="utf-8"><div id="app"></div>
<script type="module">
import { api } from '/api/index.ts'
const scenario = new URL(location.href).searchParams.get('scenario')
localStorage.clear()
const fixture = window.fixture = {
  clipboard: [], starts: [], restarts: [], opens: [], health: [], saves: [],
  profiles: ['web', 'demo', 'pack'],
  actions: [],
}
Object.defineProperty(navigator, 'clipboard', {
  value: {
    writeText: async (text) => fixture.clipboard.push(text),
    write: async ([item]) => fixture.clipboard.push(await (await item.getType('text/plain')).text()),
  }
})
const regular = { ...api }
const original = await api.listInstances(null, true)
const local = original.find((i) => i.id === 'i-main')
const remote = original.find((i) => i.id === 'i-remote')
const remoteHome = {
  id: 'h-remote-alt', name: '第二个远端目录', path: '/fixture/second-home',
  host_id: 'host-aliyun',
}
const remoteVersion = {
  id: 'v-remote-alt', version: '9.8.7-fixture', dir: '/fixture/version',
  dedicated_home: '/fixture/version-home', host_id: 'host-aliyun',
  bin_ready: true, path_linked: false,
}
const mockKey = 'dsh-launcher.mock.v1'
function changeDb(change) {
  const db = JSON.parse(localStorage.getItem(mockKey))
  change(db)
  localStorage.setItem(mockKey, JSON.stringify(db))
}
changeDb((db) => {
  db.hosts[0].data_dir = '/fixture/stale-local-path'
  if (scenario === 'preview-contract') {
    db.hosts.push({ ...db.hosts.find((host) => host.id === 'host-aliyun'),
      id: 'host-no-sample', display_name: '无样本主机', ssh_target: 'no-sample' })
  }
  db.homes.push(remoteHome)
  db.versions.push(remoteVersion)
  if (scenario === 'catalog' || scenario === 'host-recovery') {
    db.hosts.find((host) => host.id === 'host-aliyun').registry = 'https://fixture.invalid'
  }
  if (scenario === 'invalid-proxy') {
    db.settings.proxy_enabled = true
    db.settings.proxy_url = 'missing-scheme'
  }
  if (scenario === 'duplicate' || scenario === 'offline-version') {
    Object.assign(db.instances.find((i) => i.id === remote.id), {
      home_id: remoteHome.id, version_id: remoteVersion.id,
    })
  }
  if (scenario === 'offline-version') {
    db.running[local.id] = {
      id: local.id, state: 'running', url: null, profile: 'web', exit_code: null,
    }
  }
  if (scenario === 'uninstall' || scenario === 'remove-version-case') {
    const version = db.versions.find((v) => v.id === local.version_id)
    db.homes.push({ ...db.homes[0], id: 'fixture-dedicated', path: version.dedicated_home })
    const survivor = db.instances.find((i) => i.id === 'i-exp')
    survivor.home_id = 'fixture-dedicated'
    if (scenario === 'remove-version-case') {
      db.homes.push({
        ...db.homes[0], id: 'fixture-case-variant', path: version.dedicated_home.toUpperCase(),
      })
      survivor.home_id = 'fixture-case-variant'
    }
  }
  if (scenario === 'launch-headless') {
    fixture.profiles = ['headless']
    Object.assign(db.instances.find((i) => i.id === local.id), {
      default_profile: null, last_profile: null,
    })
  } else if (scenario.startsWith('launch') || scenario === 'plugins') {
    Object.assign(db.instances.find((i) => i.id === local.id), {
      default_profile: 'demo', last_profile: 'pack',
    })
  }
})
if (!['unreachable', 'offline-version', 'install-reentry', 'host-recovery'].includes(scenario)) {
  await api.testHostConnection('host-aliyun')
}
if (scenario === 'unreachable' || scenario === 'install-reentry') {
  api.listHosts = async () => (await regular.listHosts()).map(host =>
    host.id === 'host-aliyun' ? { ...host, status: null } : host)
}
api.onInstanceStatus = async (callback) => {
  fixture.status = callback
  return regular.onInstanceStatus(callback)
}
api.listProfiles = async (homeId) => {
  if (homeId !== 'h-default') return regular.listProfiles(homeId)
  if (fixture.profileReadError) throw new Error(fixture.profileReadError)
  return [...fixture.profiles]
}
if (scenario === 'unreachable') {
  let holdRemote = true
  const remoteRequests = []
  api.listVersions = (hostId) => {
    if (!holdRemote || hostId !== 'host-aliyun') return regular.listVersions(hostId)
    return new Promise((resolve, reject) => {
      remoteRequests.push(() => regular.listVersions(hostId).then(resolve, reject))
    })
  }
  fixture.releaseRemote = () => {
    holdRemote = false
    for (const finish of remoteRequests.splice(0)) finish()
  }
}
if (scenario === 'install-reentry') {
  fixture.remoteVersionReads = 0
  api.listVersions = (hostId) => {
    if (hostId !== 'host-aliyun') return regular.listVersions(hostId)
    fixture.remoteVersionReads++
    if (!fixture.holdInstallVersions) return regular.listVersions(hostId)
    return new Promise((resolve, reject) => {
      fixture.finishInstallVersions = () => regular.testHostConnection(hostId)
        .then(() => regular.listVersions(hostId)).then(resolve, reject)
    })
  }
}
if (scenario === 'host-recovery') {
  fixture.hostReads = []
  for (const name of ['listHomes', 'listVersions', 'fetchAvailableVersions']) {
    api[name] = (hostId, registeredOnly) => {
      if (hostId === 'host-aliyun' && !registeredOnly) fixture.hostReads.push(name)
      return regular[name](hostId, registeredOnly)
    }
  }
  const listProfiles = api.listProfiles
  api.listProfiles = (homeId) => {
    if (homeId === 'h-remote') fixture.hostReads.push('listProfiles')
    return listProfiles(homeId)
  }
  api.testHostConnection = (hostId) => new Promise((resolve, reject) => {
    fixture.finishHostTest = (ok) => {
      fixture.finishHostTest = null
      if (ok) return regular.testHostConnection(hostId).then(resolve, reject)
      resolve({ ok: false, message: '测试连接仍然失败' })
    }
  })
}
if (scenario === 'theme') {
  fixture.themes = []
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'main' } },
    invoke: async (command, input) => {
      if (command !== 'plugin:window|set_theme') throw new Error(command)
      fixture.themes.push(input)
    },
  }
}
if (scenario === 'diagnostics') {
  const listProfiles = api.listProfiles
  api.listProfiles = (homeId) => homeId === 'h-remote'
    ? new Promise((resolve) => { fixture.finishOldProfiles = () => resolve(['only-old-profile']) })
    : listProfiles(homeId)
  api.checkInstanceHealth = (id, profile) => {
    fixture.health.push(id)
    return new Promise((resolve) => {
      fixture.finishHealth = () => resolve({ instance_id: id, profile, findings: [] })
    })
  }
}
if (scenario === 'save') {
  api.updateInstance = (input, hostId) => {
    fixture.saves.push(input)
    return new Promise((resolve, reject) => {
      fixture.finishSave = () => regular.updateInstance(input, hostId).then(resolve, reject)
    })
  }
}
if (scenario === 'address' || scenario === 'remote-address') {
  api.listInstanceStatus = async () => fixture.address ? [fixture.address] : []
  api.getInstanceAddress = async (id) => {
    if (fixture.addressError) throw new Error(fixture.addressError)
    const address = fixture.reachableAddress ?? fixture.address
    if (address?.id !== id || !address.url) throw new Error('当前没有可复制的本机地址')
    return address.url
  }
}
if (scenario === 'avatar') {
  fixture.iconReads = 0
  api.readInstanceIcon = async (id) => {
    fixture.iconReads++
    const hold = fixture.holdNextIconRead
    fixture.holdNextIconRead = false
    const image = await regular.readInstanceIcon(id)
    if (!hold) return image
    return new Promise((resolve) => {
      fixture.delayedIcon = image
      fixture.finishOldIcon = () => resolve(image)
    })
  }
}
if (scenario === 'icon-cleanup') {
  fixture.pendingIcons = []
  api.listPendingIconCleanup = async () => fixture.pendingIcons
  api.discardPendingIconCleanup = async (id) => {
    fixture.pendingIcons = fixture.pendingIcons.filter((item) => item.id !== id)
  }
  api.deleteInstance = async (...args) => {
    await regular.deleteInstance(...args)
    fixture.pendingIcons = [{ id: 'cleanup-demo', host_id: 'host-local', host_name: '本机',
      path: '/fixture/icons/i-main.png', last_error: '权限不足' }]
    return '「本机」上的图标文件清理待重试：权限不足'
  }
}
if (scenario === 'plugins' || scenario === 'plugins-starting') {
  const response = { id: 'i-responder', state: 'running', profile: 'demo', url: null, exit_code: null }
  api.listInstances = async (...args) => [
    ...await regular.listInstances(...args),
    { ...local, id: response.id, name: '应答实例' },
  ]
  api.listInstanceStatus = async () => [response]
  const managed = () => ({
    mode: 'managed', instanceId: response.id, bundles: [
      { name: 'fixture-plugin', rowCount: 1, enabled: true, installed: true, removable: true, optional: true },
    ],
  })
  api.listPlugins = async () => {
    if (scenario === 'plugins') return managed()
    if (fixture.pluginsReady) return managed()
    return new Promise((resolve) => {
      fixture.finishPlugins = () => resolve({ mode: 'not-running', bundles: [] })
    })
  }
  api.setBundleEnabled = async () => ({
    changed: true, application: 'restart-required', instanceId: response.id, warnings: [],
  })
  api.removeBundle = async () => ({
    changed: true, application: 'restart-required', instanceId: response.id, warnings: [],
  })
  api.startInstance = async (id, profile) => fixture.starts.push({ id, profile })
  api.restartInstance = async (id) => { fixture.restarts.push(id) }
}
if (scenario.startsWith('launch')) {
  api.isTauri = true
  api.subscribeWindowActions = async (callback) => {
    fixture.notify = callback
    return () => {}
  }
  let nextActionId = 1
  api.peekWindowAction = async () => {
    const action = fixture.actions[0]
    return action ? { id: String(nextActionId), action } : null
  }
  api.acknowledgeWindowAction = async (id) => {
    if (id !== String(nextActionId)) throw new Error('unexpected window action')
    fixture.actions.shift()
    nextActionId++
  }
  api.startInstance = async (id, profile) => {
    fixture.starts.push({ id, profile })
    fixture.status({ id, profile, state: 'starting', url: null, exit_code: null })
    if (scenario === 'launch-success' || scenario === 'launch-timeout') {
      fixture.finishLaunch = () => fixture.status({
        id, profile, state: 'running', url: 'http://127.0.0.1:45100', exit_code: null,
      })
    } else {
      fixture.status({ id, profile, state: 'exited', url: null, exit_code: 17 })
    }
  }
}
if (scenario === 'remote-address' || scenario.startsWith('launch')) {
  api.openInstanceWindow = async (id) => { fixture.opens.push(id) }
}
if (['tasks', 'cancel', 'complete'].includes(scenario)) {
  const running = {
    id: 'fixture-task', kind: 'install-version', version: '8.0.0-fixture', label: 'fixture',
    host_id: 'host-local', state: 'running', percent: 21, created_at: 10,
    logs: ['安装进行中'], instance_id: null,
  }
  let reads = 0
  api.onTaskProgress = async (callback) => {
    fixture.progress = callback
    return () => {}
  }
  if (scenario === 'complete') {
    const installed = {
      ...remoteVersion, id: 'v-task-result', version: running.version, host_id: 'host-local',
    }
    api.listTasks = async () => [{ ...running }]
    api.listVersions = async (hostId) => [
      ...await regular.listVersions(hostId),
      ...(hostId === 'host-local' && running.state === 'done' ? [installed] : []),
    ]
    fixture.finishTask = () => {
      running.state = 'done'
      fixture.progress({ id: running.id, state: 'done', percent: 100, message: null, instance_id: null })
    }
  } else if (scenario === 'cancel') {
    api.listTasks = async () => [{ ...running }]
    api.cancelTask = async () => {
      running.state = 'cancelled'
      running.message = '模拟取消'
      fixture.progress({ id: running.id, state: running.state,
        percent: running.percent, message: running.message, instance_id: null })
    }
  } else {
    api.listTasks = async () => {
      if (++reads === 1) return new Promise((resolve) => {
        fixture.finishOldSnapshot = () => resolve([running])
      })
      return [{ ...running, state: 'error', message: '模拟安装失败', logs: ['保留下来的错误详情', ...Array.from({ length: 15 }, (_, index) => '收尾步骤 ' + index)] }]
    }
  }
}
if (scenario === 'catalog' || scenario === 'catalog-shared') {
  fixture.catalog = {}
  fixture.catalogCalls = []
  api.fetchAvailableVersions = (hostId) => new Promise((resolve, reject) => {
    fixture.catalogCalls.push(hostId)
    fixture.catalog[hostId] = { resolve, reject }
  })
}
if (scenario === 'catalog') {
  api.listVersions = (hostId) => hostId === 'host-aliyun'
    ? new Promise(() => {})
    : regular.listVersions(hostId)
}
if (scenario === 'catalog-shared') {
  api.fetchGithubVersions = () => new Promise((resolve) => {
    fixture.github = resolve
  })
}
await import('/main.ts')
</script>`

const desktopContractPage = `<!doctype html><meta charset="utf-8">
<script type="module">
const calls = []
const paths = ['/fixture/data', '/fixture/data/logs/latest.log', '/fixture/data/logs']
window.__TAURI_INTERNALS__ = {
  invoke: async (name, args) => {
    calls.push([name, args])
    return paths[calls.length - 1]
  },
}
window.fixture = (async () => {
  const { api } = await import('/api/index.ts')
  const results = [
    await api.openLauncherDirectory(),
    await api.openLauncherLog(),
    await api.openInstanceLog('i-main'),
  ]
  return { calls, results }
})()
</script>`

async function until(check, description) {
  for (let count = 0; count < 100; count += 1) {
    if (await check()) return
    await delay(80)
  }
  throw new Error(`Timed out: ${description}`)
}

async function connect(debugPort, record) {
  const pages = await (
    await fetch(`http://127.0.0.1:${debugPort}/json/list`, {
      signal: AbortSignal.timeout(5000),
    })
  ).json()
  const target = pages.find(
    (entry) => entry.type === 'page' && entry.url === 'about:blank',
  )
  assert.ok(target, 'No new about:blank target in the isolated Chrome profile')
  const socket = new WebSocket(target.webSocketDebuggerUrl)
  try {
    await once(socket, 'open', { signal: AbortSignal.timeout(5000) })
  } catch (error) {
    socket.close()
    throw error
  }
  let counter = 0
  let failure
  const pending = new Map()
  function settle(id, error, result) {
    const request = pending.get(id)
    if (!request) return
    pending.delete(id)
    clearTimeout(request.timer)
    record(error ? 'command error' : 'command complete', {
      id,
      method: request.method,
      error: error?.message,
    })
    if (error) request.reject(error)
    else request.resolve(result)
  }
  function disconnected(error) {
    failure ??= error
    for (const id of pending.keys()) settle(id, failure)
  }
  socket.addEventListener('close', ({ code, reason }) => {
    disconnected(new Error(`DevTools socket closed (${code}): ${reason}`))
  })
  socket.addEventListener('error', () => {
    disconnected(new Error('DevTools socket failed'))
  })
  socket.addEventListener('message', ({ data }) => {
    const { id, result, error, method, params } = JSON.parse(data)
    if (id) {
      settle(id, error ? new Error(error.message) : undefined, result)
    } else if (
      method === 'Runtime.exceptionThrown' ||
      method === 'Network.loadingFailed'
    ) {
      record(method, params)
    } else if (method === 'Page.frameNavigated' && !params.frame.parentId) {
      record(method, { url: params.frame.url, loaderId: params.frame.loaderId })
    }
  })
  async function call(method, params = {}, timeout = 10_000) {
    if (failure) throw failure
    const id = ++counter
    record('command start', {
      id,
      method,
      detail: (params.url ?? params.expression)?.slice(0, 320),
    })
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const error = new Error(
          `DevTools ${method} (request ${id}) did not answer after ${timeout} ms`,
        )
        settle(id, error)
        failure ??= error
      }, timeout)
      pending.set(id, { method, timer, resolve, reject })
      try {
        socket.send(JSON.stringify({ id, method, params }))
      } catch (error) {
        disconnected(error)
      }
    })
  }
  return { socket, call, failure: () => failure }
}

test('54 the main window may set its native theme', async () => {
  const capability = JSON.parse(
    await readFile('src-tauri/capabilities/default.json', 'utf8'),
  )
  assert.ok(capability.windows.includes('main'))
  assert.ok(capability.permissions.includes('core:window:allow-set-theme'))
})

function removeBrowserProfile(profileDir) {
  return rm(profileDir, { recursive: true, force: true, maxRetries: 3 })
}

test('browser profile cleanup tolerates a final burst of cache writes', async () => {
  const tmpRoot = join(process.cwd(), 'tmp')
  await mkdir(tmpRoot, { recursive: true })
  const profileDir = await mkdtemp(join(tmpRoot, 'cleanup-regression-'))
  const cacheDir = join(profileDir, 'Default')
  await mkdir(cacheDir)
  const writer = spawn(
    process.execPath,
    [
      '-e',
      `const { writeFileSync } = require('node:fs')
     const { join } = require('node:path')
     const path = i => join(process.argv[1], String(i % 100))
     for (let i = 0; i < 100; i++) writeFileSync(path(i), '')
     process.stdout.write('ready')
     const deadline = Date.now() + 150
     for (let i = 0; Date.now() < deadline; i++) {
       try { writeFileSync(path(i), '') }
       catch (error) { if (!['ENOENT', 'EINVAL'].includes(error.code)) throw error; break }
     }`,
      cacheDir,
    ],
    { stdio: ['ignore', 'pipe', 'inherit'] },
  )
  const exited = once(writer, 'close')
  try {
    await Promise.race([
      once(writer.stdout, 'data'),
      exited.then(() => {
        throw new Error('cache writer exited before readiness')
      }),
    ])
    await removeBrowserProfile(profileDir)
    assert.equal((await exited)[0], 0)
    await assert.rejects(readFile(profileDir), { code: 'ENOENT' })
  } finally {
    await exited
    await rm(profileDir, { recursive: true, force: true })
  }
})

test(
  'launcher UI with simulated data and events',
  { timeout: 100_000 },
  async (t) => {
    const tmpRoot = join(process.cwd(), 'tmp')
    await mkdir(tmpRoot, { recursive: true })
    const profileDir = await mkdtemp(join(tmpRoot, 'ui-regressions-'))
    let vite
    let http
    let chrome
    let socket
    let diagnosticFile
    let origin
    let debugPort
    let scenario
    const journal = []
    const failures = []
    const record = (event, details) => {
      journal.push({ at: new Date().toISOString(), scenario, event, details })
      if (journal.length > 300) journal.shift()
    }
    async function reportFailure(name, error) {
      failures.push({ name, stack: String(error.stack ?? error) })
      await writeFile(
        join(profileDir, 'failure.json'),
        JSON.stringify(
          {
            origin,
            debugPort,
            chromePid: chrome?.pid,
            failures,
            journal,
          },
          null,
          2,
        ),
      )
    }
    try {
      vite = await createServer({
        cacheDir: join(profileDir, 'vite-cache'),
        server: { middlewareMode: true, hmr: false, ws: false },
        plugins: [
          {
            name: 'launcher-regression-fixtures',
            configureServer(server) {
              server.middlewares.use(
                '/__ui-regression',
                (request, response) => {
                  response.setHeader('Content-Type', 'text/html; charset=utf-8')
                  const scenario = new URL(
                    request.url,
                    'http://localhost',
                  ).searchParams.get('scenario')
                  response.end(
                    scenario === 'desktop-contract'
                      ? desktopContractPage
                      : fixturePage,
                  )
                },
              )
            },
          },
        ],
      })
      http = createHttpServer(vite.middlewares)
      http.listen(0, '127.0.0.1')
      await once(http, 'listening')
      origin = `http://127.0.0.1:${http.address().port}`
      diagnosticFile = await open(join(profileDir, 'chrome.log'), 'w')
      chrome = spawn(
        chromeBinary,
        [
          '--headless=new',
          '--enable-logging=stderr',
          '--disable-component-update',
          '--no-proxy-server',
          '--disable-background-networking',
          '--disable-sync',
          '--no-first-run',
          '--no-default-browser-check',
          '--disable-extensions',
          '--remote-debugging-address=127.0.0.1',
          '--remote-debugging-port=0',
          `--user-data-dir=${profileDir}`,
          `--disk-cache-dir=${join(profileDir, 'chrome-cache')}`,
          'about:blank',
        ],
        {
          env: { ...process.env, TMPDIR: profileDir },
          stdio: ['ignore', diagnosticFile.fd, diagnosticFile.fd],
        },
      )
      let launchError
      chrome.once('error', (error) => {
        launchError = error
      })
      await until(async () => {
        if (launchError) {
          throw new Error(
            `Cannot start Google Chrome or Chromium at "${chromeBinary}". Install Google Chrome or set DSH_TEST_CHROME to a working executable.`,
            { cause: launchError },
          )
        }
        if (chrome.exitCode != null || chrome.signalCode != null) {
          throw new Error(
            `Chrome exited during startup: ${chrome.exitCode ?? chrome.signalCode}`,
          )
        }
        const file = await readFile(
          join(profileDir, 'DevToolsActivePort'),
          'utf8',
        ).catch(() => '')
        debugPort = Number(file.split('\n')[0])
        return debugPort > 0
      }, 'Chrome DevToolsActivePort')
      const connection = await connect(debugPort, record)
      socket = connection.socket
      t.diagnostic(
        `Chrome PID ${chrome.pid}, profile ${profileDir}, DevTools port ${debugPort}, app ${origin}`,
      )
      await connection.call('Page.enable')
      await connection.call('Runtime.enable')
      await connection.call('Network.enable')

      async function runScenario(name, run) {
        scenario = name
        await t.test(name, async () => {
          try {
            await run()
          } catch (error) {
            await reportFailure(name, error)
            throw error
          }
        })
        if (connection.failure()) throw connection.failure()
      }

      async function evaluate(expression) {
        const { result, exceptionDetails } = await connection.call(
          'Runtime.evaluate',
          {
            expression,
            returnByValue: true,
            awaitPromise: true,
            replMode: true,
          },
        )
        if (exceptionDetails) {
          throw new Error(
            exceptionDetails.exception?.description ?? exceptionDetails.text,
          )
        }
        return result.value
      }
      async function check(expression) {
        await until(() => evaluate(expression), expression)
      }
      const hasText = (text, area = 'body') =>
        `document.querySelector(${JSON.stringify(area)})?.innerText.includes(${JSON.stringify(text)})`
      async function goto(scenario, hash = '#/', waitForApp = true) {
        const url = `${origin}/__ui-regression?scenario=${scenario}${hash}`
        const navigation = await connection.call('Page.navigate', { url })
        assert.ok(!navigation.errorText, navigation.errorText)
        await until(async () => {
          const { frameTree } = await connection.call('Page.getFrameTree')
          return frameTree.frame.loaderId === navigation.loaderId
        }, `navigation to ${url}`)
        await check(
          `location.search === '?scenario=${scenario}' && !!window.fixture`,
        )
        if (waitForApp) await check('!!document.querySelector(".app-shell")')
      }
      async function click(selector, label) {
        const match = `[...document.querySelectorAll(${JSON.stringify(selector)})].find(
        el => el.getBoundingClientRect().width && !el.disabled &&
          (${label == null} || el.innerText.trim() === ${JSON.stringify(label)})
      )`
        await check(`!!(${match})`)
        await evaluate(`${match}.click()`)
      }
      async function fill(selector, value) {
        await evaluate(`(() => {
        const input = document.querySelector(${JSON.stringify(selector)})
        input.value = ${JSON.stringify(value)}
        input.dispatchEvent(new Event('input', { bubbles: true }))
      })()`)
      }
      const modal = '.arco-modal'
      const option = '.arco-select-option'
      const dropdown = '.arco-dropdown-option'
      const settings = () => click('button.tab', '设置')
      const more = () => click('.detail-page [title="更多操作"]')
      async function chooseHome(label) {
        await evaluate(`[...document.querySelectorAll('.settings-body .field-row')]
          .find(el => el.querySelector('.field-label')?.innerText === 'DSH_HOME')
          .querySelector('.arco-select').click()`)
        await click(option, label)
      }

      await runScenario(
        '26 duplicate a remote instance from the unfiltered instance list',
        async () => {
          await goto('duplicate')
          await check(hasText('全部机器', '.host-chips .is-active'))
          await check(hasText('服务器实例'))
          await evaluate(`[...document.querySelectorAll('.instance-row')]
          .find(el => el.innerText.includes('服务器实例'))
          .querySelector('[title="更多操作"]').click()`)
          await click(dropdown, '复制实例')
          await check(
            `document.querySelector('${modal} input[placeholder="例如：主实例"]')?.value === '服务器实例 副本'`,
          )
          await check(hasText('9.8.7-fixture', modal))
          await check(hasText('第二个远端目录', modal))
          await click(`${modal} button`, '创建实例')
          await check(hasText('服务器实例 副本', '.detail-page'))
          const created =
            await evaluate(`(await (await import('/api/index.ts')).api.listInstances(null, true))
          .find(i => i.name === '服务器实例 副本')`)
          assert.deepEqual(
            [created.host_id, created.version_id, created.home_id],
            ['host-aliyun', 'v-remote-alt', 'h-remote-alt'],
          )
        },
      )

      await runScenario(
        'group instances by machine and show the saved version while offline',
        async () => {
          await goto('offline-version')
          const remoteRow = '.instance-row:has([title="主机不可达"])'
          await check(hasText('服务器实例', remoteRow))
          assert.deepEqual(
            await evaluate(`[...document.querySelectorAll('.instance-group')].map(group => [
              group.querySelector('.group-title').textContent,
              group.querySelectorAll('.instance-row').length,
            ])`),
            [
              ['本机', 2],
              ['阿里云服务器', 1],
            ],
          )
          assert.equal(
            await evaluate(
              `document.querySelector('${remoteRow} .row-meta .mono').textContent.trim()`,
            ),
            '9.8.7-fixture',
          )
          await click('.host-chips button', '阿里云服务器')
          await check(
            `!document.querySelector('.group-head') && document.querySelectorAll('.instance-row').length === 1`,
          )
          await fill('.search-input', 'no-match')
          await check(hasText('没有匹配的实例'))
          await fill('.search-input', '9.8.7-fixture')
          await check(hasText('服务器实例', remoteRow))
          await click(`${remoteRow} .inst-name`)
          await check(hasText('主机不可达', '.detail-page'))
          await check(hasText('9.8.7-fixture', '.detail-page'))
        },
      )

      await runScenario(
        '65 switch away from an unreachable host through New Instance',
        async () => {
          await goto('unreachable')
          await click('.host-chips button', '阿里云服务器')
          await click('button', '新建实例')
          await check(hasText('阿里云服务器', modal))
          await check(hasText('正在读取这台机器的资源', modal))
          assert.equal(
            await evaluate(hasText('还没有安装 DSH 版本', modal)),
            false,
          )
          await evaluate('fixture.releaseRemote()')
          await check(hasText('读不到这台机器的资源', modal))
          await click(`${modal} .arco-select`)
          await click(option, '本机')
          await check(hasText('DSH 版本', modal))
          assert.equal(
            await evaluate(hasText('读不到这台机器的资源', modal)),
            false,
          )
          await fill(
            `${modal} input[placeholder="例如：主实例"]`,
            '本机恢复后新建',
          )
          await click(`${modal} button`, '创建实例')
          await check(hasText('本机恢复后新建', '.detail-page'))
          const instance =
            await evaluate(`(await (await import('/api/index.ts')).api.listInstances(null, true))
          .find(i => i.name === '本机恢复后新建')`)
          assert.equal(instance.host_id, 'host-local')
        },
      )

      await runScenario(
        'returning to Install preserves the unreachable host error until retry',
        async () => {
          await goto('install-reentry', '#/install')
          await click('.host-bar button', '阿里云服务器')
          const installed = '.section:has([title="刷新已安装版本"])'
          await check(hasText('读不到这台机器的已安装版本', installed))
          const reads = await evaluate('fixture.remoteVersionReads')

          await evaluate("location.hash = '#/instances'")
          await check('!!document.querySelector(".host-chips")')
          await evaluate(
            "fixture.holdInstallVersions = true; location.hash = '#/install'",
          )
          await check('!!document.querySelector(".host-bar")')
          assert.equal(
            await evaluate(hasText('正在读取这台机器的版本', installed)),
            false,
          )
          await check(hasText('读不到这台机器的已安装版本', installed))
          assert.equal(await evaluate('fixture.remoteVersionReads'), reads)

          await click(`${installed} button`, '重试')
          await check('!!fixture.finishInstallVersions')
          await check(hasText('正在重试', installed))
          await check(hasText('读不到这台机器的已安装版本', installed))
          assert.equal(await evaluate('fixture.remoteVersionReads'), reads + 1)
          await evaluate('fixture.finishInstallVersions()')
          await check(hasText('0.1.0-rc.6', installed))
        },
      )

      await runScenario(
        'remote pages wait for the machine connection test before retrying',
        async () => {
          await goto('host-recovery', '#/install')
          await click('.host-bar button', '阿里云服务器')
          await check(hasText('读不到这台机器的已安装版本'))
          await evaluate("location.hash = '#/data'")
          await check(hasText('服务器默认', '.dir-list'))
          await evaluate("location.hash = '#/instances/i-remote'")
          await check(hasText('主机不可达', '.detail-page'))
          await settings()
          assert.deepEqual(await evaluate('fixture.hostReads'), [])

          await evaluate("location.hash = '#/machines/host-aliyun'")
          await click('button', '测试连接')
          await check('!!fixture.finishHostTest')
          assert.deepEqual(await evaluate('fixture.hostReads'), [])
          await evaluate('fixture.finishHostTest(false)')
          await check(hasText('测试连接仍然失败'))
          assert.deepEqual(await evaluate('fixture.hostReads'), [])

          await click('button', '测试连接')
          await check('!!fixture.finishHostTest')
          await evaluate("location.hash = '#/install'")
          await check(hasText('读不到这台机器的已安装版本'))
          await evaluate('fixture.finishHostTest(true)')
          const installed = '.section:has([title="刷新已安装版本"])'
          await check(hasText('0.1.0-rc.6', installed))
          await check("fixture.hostReads.includes('fetchAvailableVersions')")
          assert.equal(
            await evaluate("fixture.hostReads.includes('listHomes')"),
            false,
          )
          await evaluate("location.hash = '#/data'")
          await check("fixture.hostReads.includes('listProfiles')")
          assert.equal(
            await evaluate("fixture.hostReads.includes('listHomes')"),
            true,
          )
        },
      )

      await runScenario(
        'disabled machines stay in Machines and disappear from the resource pages',
        async () => {
          await goto('host-toggle', '#/machines/host-aliyun')
          await click('button', '停用机器')
          await check(hasText('已停用', '.status-badge'))
          await evaluate("location.hash = '#/install'")
          await check('!!document.querySelector(".host-bar")')
          assert.equal(
            await evaluate(hasText('阿里云服务器', '.host-bar')),
            false,
          )
          await evaluate("location.hash = '#/data'")
          await check('!!document.querySelector(".machine-bar")')
          assert.equal(
            await evaluate(hasText('阿里云服务器', '.machine-bar')),
            false,
          )
          await evaluate("location.hash = '#/instances'")
          await check('!!document.querySelector(".instance-row")')
          assert.equal(await evaluate(hasText('服务器实例')), false)
          await evaluate("location.hash = '#/machines/host-aliyun'")
          await click('button', '启用机器')
          await check(hasText('可达', '.status-badge.is-run'))
          await evaluate("location.hash = '#/instances'")
          await check(hasText('服务器实例'))
        },
      )

      await runScenario(
        '21 and 27 ignore a prior diagnostic and copy the new HOME after rebinding',
        async () => {
          await goto('diagnostics', '#/instances/i-main')
          await click('button.tab', '诊断')
          await check('fixture.health.length === 1')
          await evaluate(`location.hash = '#/instances/i-remote'`)
          await check(hasText('远程实例未执行依赖自检', '.detail-body'))
          await evaluate('fixture.finishHealth()')
          assert.equal(
            await evaluate(hasText('依赖完整', '.detail-body')),
            false,
          )
          assert.deepEqual(await evaluate('fixture.health'), ['i-main'])
          await more()
          await click(dropdown, '复制远端路径')
          await check('fixture.clipboard.length === 1')
          await settings()
          await chooseHome('第二个远端目录 — /fixture/second-home')
          await check('typeof fixture.finishOldProfiles === "function"')
          await evaluate('fixture.finishOldProfiles()')
          await evaluate(`[...document.querySelectorAll('.settings-body .field-row')]
            .find(el => el.querySelector('.field-label')?.innerText === '默认 Profile')
            .querySelector('.arco-select').click()`)
          const visibleProfiles = `[...document.querySelectorAll('${option}')]
            .filter(el => el.getBoundingClientRect().width).map(el => el.innerText.trim())`
          await check(`${visibleProfiles}.includes('web')`)
          assert.equal(
            await evaluate(`${visibleProfiles}.includes('only-old-profile')`),
            false,
          )
          await evaluate(
            `document.querySelector('.settings-body .name-input').click()`,
          )
          await click('.save-bar button', '保存')
          await check(hasText('没有改动', '.save-bar'))
          await more()
          await click(dropdown, '复制远端路径')
          await check('fixture.clipboard.length === 2')
          assert.deepEqual(await evaluate('fixture.clipboard'), [
            '/home/demo/.dsh',
            '/fixture/second-home',
          ])
          await more()
          await click(dropdown, '复制远端命令')
          await check('fixture.clipboard.length === 3')
          assert.match(await evaluate('fixture.clipboard[2]'), /second-home/)
        },
      )

      await runScenario(
        '60 and 66 reject duplicate variables and keep edits made during save dirty',
        async () => {
          await goto('save', '#/instances/i-main')
          await settings()
          await click('button', '添加变量')
          await fill(
            '.env-line:last-of-type .env-key',
            ' DSH_TELEMETRY_DISABLED ',
          )
          await check(hasText('变量名重复', '.env-field'))
          assert.equal(
            await evaluate(`[...document.querySelectorAll('.save-bar button')]
        .find(el => el.innerText.trim() === '保存').disabled`),
            true,
          )
          await fill('.env-line:last-of-type .env-key', 'DSH_NEW_TEST')
          await fill('.name-input', '提交的名字')
          await click('.save-bar button', '保存')
          await check('fixture.saves.length === 1')
          await fill('.name-input', '仍需保存的草稿')
          await evaluate('fixture.finishSave()')
          await check(hasText('设置已保存'))
          await check(hasText('有未保存的改动', '.save-bar'))
          assert.equal(await evaluate('fixture.saves[0].name'), '提交的名字')
          assert.equal(
            await evaluate('document.querySelector(".name-input").value'),
            '仍需保存的草稿',
          )
          await click('.save-bar button', '保存')
          await check('fixture.saves.length === 2')
          assert.equal(
            await evaluate('fixture.saves[1].name'),
            '仍需保存的草稿',
          )
          await evaluate('fixture.finishSave()')
          await check(hasText('没有改动', '.save-bar'))
        },
      )

      await runScenario(
        '20 and 24 use the default profile, preserve an explicit profile, and stop on exit',
        async () => {
          await goto('launch', '#/instances/i-main')
          await check('typeof fixture.notify === "function"')
          await evaluate(
            `fixture.actions.push({ kind: 'deep_link', value: 'dsh-launcher://launch?instance=i-main' }); fixture.notify()`,
          )
          await check(hasText('退出码 17'))
          assert.deepEqual(await evaluate('fixture.starts'), [
            { id: 'i-main', profile: 'demo' },
          ])
          assert.deepEqual(await evaluate('fixture.opens'), [])
          await evaluate(
            `fixture.actions.push({ kind: 'deep_link', value: 'dsh-launcher://launch?instance=i-main&profile=pack' }); fixture.notify()`,
          )
          await check('fixture.starts.length === 2')
          assert.equal(await evaluate('fixture.starts[1].profile'), 'pack')
          await click('button', '启动')
          await check('fixture.starts.length === 3')
          assert.equal(await evaluate('fixture.starts[2].profile'), 'demo')
          await evaluate(`location.hash = '#/'`)
          await check('!!document.querySelector(".instance-row")')
          await evaluate(`[...document.querySelectorAll('.instance-row')]
        .find(el => el.innerText.includes('主实例')).querySelector('button.btn--primary').click()`)
          await check('fixture.starts.length === 4')
          assert.equal(await evaluate('fixture.starts[3].profile'), 'demo')
          await evaluate(`fixture.profiles = ['fresh-profile']`)
          await evaluate(`[...document.querySelectorAll('.instance-row')]
            .find(el => el.innerText.includes('主实例')).querySelector('button.btn--primary').click()`)
          await check('fixture.starts.length === 5')
          assert.equal(
            await evaluate('fixture.starts[4].profile'),
            'fresh-profile',
          )
        },
      )

      await runScenario(
        '20 only non-interactive start bootstraps an empty HOME',
        async () => {
          await goto('launch-empty', '#/instances/i-main')
          await check('typeof fixture.notify === "function"')
          await evaluate('fixture.profiles = []')
          await click('button', '启动')
          await check(hasText('这个数据目录还没有 Profile'))
          await click('.rail-nav button', '实例')
          await check('!!document.querySelector(".instance-row")')
          await evaluate(`[...document.querySelectorAll('.instance-row')]
          .find(el => el.innerText.includes('主实例')).querySelector('button.btn--primary').click()`)
          await check(hasText('这个数据目录里没有可用的 Profile'))
          assert.deepEqual(await evaluate('fixture.starts'), [])

          const launch = () =>
            evaluate(`fixture.actions.push({
          kind: 'deep_link', value: 'dsh-launcher://launch?instance=i-main',
        }); fixture.notify()`)
          await launch()
          await check('fixture.starts.length === 1')
          assert.deepEqual(await evaluate('fixture.starts'), [
            { id: 'i-main', profile: 'web' },
          ])
          await check(hasText('退出码 17'))
          await evaluate(`fixture.profileReadError = '模拟读取 Profile 失败'`)
          await launch()
          await check(hasText('模拟读取 Profile 失败'))
          assert.equal(await evaluate('fixture.starts.length'), 1)
        },
      )

      await runScenario(
        '20 and 40 a deep link can bootstrap web beside a headless Profile',
        async () => {
          await goto('launch-headless', '#/instances/i-main')
          await check('typeof fixture.notify === "function"')
          await evaluate(`fixture.actions.push({
            kind: 'deep_link', value: 'dsh-launcher://launch?instance=i-main',
          }); fixture.notify()`)
          await check('fixture.starts.length === 1')
          assert.deepEqual(await evaluate('fixture.starts'), [
            { id: 'i-main', profile: 'web' },
          ])
          await click('button', '启动')
          await check('fixture.starts.length === 2')
          assert.equal(await evaluate('fixture.starts[1].profile'), 'headless')
        },
      )

      await runScenario(
        '24 deep links open after reaching a usable address',
        async () => {
          await goto('launch-success', '#/instances/i-main')
          await check('typeof fixture.notify === "function"')
          await evaluate(
            `fixture.actions.push({ kind: 'deep_link', value: 'dsh-launcher://launch?instance=i-main' }); fixture.notify()`,
          )
          await check('typeof fixture.finishLaunch === "function"')
          assert.deepEqual(await evaluate('fixture.opens'), [])
          await evaluate('fixture.finishLaunch()')
          await check('fixture.opens.length === 1')
          assert.deepEqual(await evaluate('fixture.opens'), ['i-main'])
        },
      )

      await runScenario(
        '24 a deep link with no usable address reports a timeout',
        async () => {
          await goto('launch-timeout', '#/instances/i-main')
          await check('typeof fixture.notify === "function"')
          await evaluate(
            `fixture.actions.push({ kind: 'deep_link', value: 'dsh-launcher://launch?instance=i-main' }); fixture.notify()`,
          )
          await check('typeof fixture.finishLaunch === "function"')
          await delay(550)
          await evaluate(`(() => {
          const now = Date.now
          Date.now = () => now() + 125_000
        })()`)
          await check(hasText('等待实例可以打开超时'))
          assert.deepEqual(await evaluate('fixture.opens'), [])
        },
      )

      await runScenario(
        'preview task snapshots retain running and cancelled logs and omit successful logs',
        async () => {
          await goto('mock-tasks', '#/settings')
          await evaluate(`await (async () => {
            const { api } = await import('/api/index.ts')
            fixture.taskApi = api
            fixture.cancelledId = await api.startInstallVersionTask('9.8.1-fixture', 'host-local')
            fixture.doneId = await api.startInstallVersionTask('9.8.2-fixture', 'host-local')
          })()`)
          const task = (id) =>
            `(await fixture.taskApi.listTasks()).find(task => task.id === fixture.${id})`
          await check(`${task('cancelledId')}.logs.length > 0`)
          const running = await evaluate(task('cancelledId'))
          assert.equal(running.state, 'running')
          assert.ok(running.logs[0].includes('npm http fetch'))
          await evaluate(
            'await fixture.taskApi.cancelTask(fixture.cancelledId)',
          )
          const cancelled = await evaluate(task('cancelledId'))
          assert.equal(cancelled.state, 'cancelled')
          assert.deepEqual(
            cancelled.logs.slice(0, running.logs.length),
            running.logs,
          )
          await check(`${task('doneId')}.state === 'done'`)
          assert.deepEqual(await evaluate(`${task('doneId')}.logs`), [])

          const logs = Array.from({ length: 60 }, (_, i) => `line ${i + 1}`)
          const tails = await evaluate(`await (async () => {
            const { snapshotTaskLogs } = await import('/api/mock.ts')
            const logs = ${JSON.stringify(logs)}
            return ['running', 'error', 'cancelled', 'done']
              .map(state => snapshotTaskLogs({ state, logs }))
          })()`)
          assert.deepEqual(tails, [logs, logs.slice(-50), logs.slice(-50), []])
        },
      )

      await runScenario(
        '28 and 29 keep terminal logs when a stale startup snapshot resolves',
        async () => {
          await goto('tasks', '#/install', false)
          await check('typeof fixture.finishOldSnapshot === "function"')
          await evaluate(`fixture.progress({ id: 'fixture-task', state: 'error',
        percent: 21, message: '模拟安装失败', instance_id: null })`)
          await evaluate('fixture.finishOldSnapshot()')
          await check(hasText('模拟安装失败'))
          await click('.install-item button', '查看日志')
          await check(hasText('保留下来的错误详情', '.install-log'))
        },
      )

      await runScenario(
        '29 a completion event moves the version into the installed list',
        async () => {
          await goto('complete', '#/install')
          await check(hasText('8.0.0-fixture', '.install-item'))
          await check(hasText('正在安装', '.install-item'))
          await evaluate('fixture.finishTask()')
          await check(`[...document.querySelectorAll('.list-row')].some(
          row => row.innerText.includes('8.0.0-fixture') && !row.closest('.install-item')
        )`)
          assert.equal(
            await evaluate(`[...document.querySelectorAll('.install-item')]
          .some(row => row.innerText.includes('8.0.0-fixture'))`),
            false,
          )
        },
      )

      await runScenario(
        '28 a cancelled installation still shows its log',
        async () => {
          await goto('cancel', '#/install')
          await click('.install-item button', '取消安装')
          await check(hasText('安装已取消'))
          await click('.install-item button', '查看日志')
          await check(hasText('安装进行中', '.install-log'))
        },
      )

      await runScenario(
        '34 and 07 refresh profiles and warn which running instance uses a profile',
        async () => {
          await goto('profiles', '#/data')
          await check(hasText('demo', '.profile-pane'))
          await evaluate(`fixture.profiles = ['web', '刷新后出现的配置']; document.body.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'r', metaKey: true, bubbles: true }))`)
          await check(hasText('刷新后出现的配置', '.profile-pane'))
          assert.equal(await evaluate(hasText('demo', '.profile-pane')), false)
          await evaluate(`fixture.status({ id: 'i-main', profile: 'web',
        state: 'running', url: null, exit_code: null })`)
          await check(
            hasText('实例「主实例」正在使用这个 Profile', '.profile-pane'),
          )
          const profileMenu = () =>
            evaluate(`[...document.querySelectorAll('.profile-row')]
            .find(el => el.querySelector('.profile-name').innerText === 'web')
            .querySelector('button[title="更多"]').click()`)
          await profileMenu()
          await click(dropdown, '重命名')
          await check(hasText('请先停止这些实例', '.arco-message'))
          assert.equal(
            await evaluate('!!document.querySelector(".profile-edit")'),
            false,
          )
          await profileMenu()
          await click(dropdown, '删除')
          await check(hasText('请先停止这些实例', '.arco-message'))
          assert.equal(await evaluate(hasText('删除 Profile「web」？')), false)
          await click('.rail-nav button', '机器')
          await check(
            'location.hash === "#/machines" && !document.querySelector(".profile-pane")',
          )
          await evaluate(`fixture.profiles = ['web', '离开数据页后新增的配置']`)
          await click('.rail-nav button', '数据')
          await check(hasText('离开数据页后新增的配置', '.profile-pane'))
          await click('button', '新建数据目录')
          assert.deepEqual(
            await evaluate(`[...document.querySelectorAll('${modal} label')]
        .filter(el => el.getBoundingClientRect().width).map(el => [el.innerText, !!el.control])`),
            [
              ['名称', true],
              ['目录路径', true],
            ],
          )
        },
      )

      await runScenario(
        '17 restart targets the actual responder and never starts the entry instance',
        async () => {
          await goto('plugins', '#/instances/i-main')
          await click('button.tab', '插件')
          await check(hasText('由实例「应答实例」提供补丁层管理'))
          await click('.plugin-panel .arco-switch')
          await check(hasText('请重启实例「应答实例」'))
          await click('.plugin-panel button', '重启实例')
          await check('fixture.restarts.length === 1')
          assert.deepEqual(await evaluate('fixture.restarts'), ['i-responder'])
          await click('.plugin-panel button', '移除')
          await click(`${modal} button`, '移除')
          await check(hasText('请重启实例「应答实例」'))
          await click('.plugin-panel button', '重启实例')
          await check('fixture.restarts.length === 2')
          assert.deepEqual(await evaluate('fixture.restarts'), [
            'i-responder',
            'i-responder',
          ])
          assert.deepEqual(await evaluate('fixture.starts'), [])
        },
      )

      await runScenario(
        'plugins follow the instance through startup',
        async () => {
          await goto('plugins-starting', '#/instances/i-main')
          await click('button.tab', '插件')
          await check('typeof fixture.finishPlugins === "function"')
          await evaluate(`fixture.status({
          id: 'i-main', state: 'starting', profile: 'demo', url: null, exit_code: null
        });
          fixture.finishPlugins();
          fixture.finishPlugins = null`)
          await check(hasText('启动中', '.detail-page'))
          await check(hasText('实例正在启动', '.plugin-panel'))
          assert.equal(
            await evaluate(hasText('实例没有在运行', '.plugin-panel')),
            false,
          )
          assert.equal(
            await evaluate(hasText('重启实例', '.plugin-panel')),
            false,
          )
          assert.equal(
            await evaluate(hasText('启动实例', '.plugin-panel')),
            false,
          )
          await evaluate(`fixture.status({
            id: 'i-main', state: 'running', profile: 'demo', url: null, exit_code: null
          })`)
          await check('typeof fixture.finishPlugins === "function"')
          await evaluate('fixture.finishPlugins()')
          await check(hasText('补丁层管理尚未就绪', '.plugin-panel'))
          assert.equal(
            await evaluate(hasText('重启实例', '.plugin-panel')),
            false,
          )
          await evaluate(`fixture.pluginsReady = true;
          fixture.status({
            id: 'i-main', state: 'running', profile: 'demo', url: 'http://127.0.0.1:45100', exit_code: null
          })`)
          await check(hasText('由实例「应答实例」提供补丁层管理'))
        },
      )

      await runScenario(
        '19 and 67 display the actual local path and associate visible labels',
        async () => {
          await goto('machine', '#/machines/host-local')
          await check(hasText('Application Support/dsh-launcher'))
          assert.equal(
            await evaluate(hasText('/fixture/stale-local-path')),
            false,
          )
          await click('button', '编辑')
          await check(hasText('编辑本机', modal))
          const labels = () =>
            evaluate(`[...document.querySelectorAll('${modal} label')]
          .filter(el => el.getBoundingClientRect().width).map(el => [el.innerText, !!el.control])`)
          assert.deepEqual(await labels(), [
            ['显示名', true],
            ['registry（可选）', true],
            ['额外环境变量（可选）', true],
          ])
          await click(`${modal} button`, '取消')
          await evaluate(`location.hash = '#/machines/host-aliyun'`)
          await check(hasText('阿里云服务器'))
          await click('button', '编辑')
          assert.deepEqual(await labels(), [
            ['显示名', true],
            ['SSH 目标', true],
            ['registry（可选）', true],
            ['数据目录（可选）', true],
            ['额外环境变量（可选）', true],
          ])
        },
      )

      await runScenario(
        '60 browser preview distinguishes missing samples and desktop actions',
        async () => {
          await goto('preview-contract', '#/machines/host-local')
          const toolPath = (path) =>
            `!!document.querySelector('.env-path[title="${path}"]')`
          await check(toolPath('/usr/local/bin/node'))
          await check(toolPath('/usr/local/bin/pnpm'))
          await evaluate(`location.hash = '#/machines/host-aliyun'`)
          await check(
            toolPath('/home/demo/.nvm/versions/node/v22.14.0/bin/node'),
          )
          await check(toolPath('/home/demo/.local/share/pnpm/pnpm'))
          const override = await evaluate(`await (async () => {
            const { api } = await import('/api/index.ts')
            return api.setToolchainOverride('pnpm', '/fixture/pnpm', 'host-aliyun')
          })()`)
          assert.equal(override.host_id, 'host-aliyun')
          assert.equal(override.pnpm.manual_path, '/fixture/pnpm')
          await evaluate(`location.hash = '#/machines/host-no-sample'`)
          await check(hasText('无模拟探测样本', '.env-error'))
          assert.equal(await evaluate(hasText('未安装')), false)
          await evaluate(`location.hash = '#/machines/host-local'`)
          await check(toolPath('/usr/local/bin/node'))
          await check(toolPath('/usr/local/bin/pnpm'))
          assert.equal(
            await evaluate('!!document.querySelector(".env-error")'),
            false,
          )

          for (const [action, scenario] of [
            ['打开目录', 'open-data-dir'],
            ['查看运行日志', 'open-launcher-log'],
          ]) {
            await goto(scenario, '#/settings')
            await click('button', action)
            await check(hasText('仅桌面支持', '.arco-message-error'))
            assert.equal(await evaluate(hasText('已打开')), false)
          }
          await goto('open-instance-list-log')
          await click('.instance-row [title="更多操作"]')
          await click(dropdown, '查看日志')
          await check(hasText('仅桌面支持', '.arco-message-error'))
          assert.equal(await evaluate(hasText('已在访达中定位日志')), false)

          await goto('open-instance-detail-log', '#/instances/i-main')
          await more()
          await click(dropdown, '查看日志')
          await check(hasText('仅桌面支持', '.arco-message-error'))
          assert.equal(await evaluate(hasText('已在访达中定位日志')), false)
        },
      )

      await runScenario(
        '63 preview uses hostId and ignores host_id when reading runtime status',
        async () => {
          await goto('host-parameter-contract')
          const samples = await evaluate(`await (async () => {
            const { api } = await import('/api/index.ts')
            const { call } = await import('/api/tauri.ts')
            const remote = await api.getRuntimeStatus(false, 'host-aliyun')
            const misspelled = await call('get_runtime_status', { host_id: 'host-aliyun' })
            return [remote, misspelled].map(({ host_id, node }) => [host_id, node.path])
          })()`)
          assert.deepEqual(samples, [
            ['host-aliyun', '/home/demo/.nvm/versions/node/v22.14.0/bin/node'],
            ['host-local', '/usr/local/bin/node'],
          ])
        },
      )

      await runScenario(
        '63 preview opens the instance directory only for a valid local instanceId',
        async () => {
          await goto('instance-directory-contract')
          const openDirectory = (id) =>
            `await (await import('/api/index.ts')).api.openInstanceDirectory(${JSON.stringify(id)})`
          assert.equal(
            await evaluate(openDirectory('i-main')),
            '/Users/demo/Library/Application Support/dsh-launcher',
          )
          await assert.rejects(
            evaluate(openDirectory('i-remote')),
            /DSH_HOME 目录不在本机/,
          )
          for (const args of [undefined, { instance_id: 'i-main' }]) {
            await assert.rejects(
              evaluate(
                `await (await import('/api/tauri.ts')).call('open_instance_directory', ${JSON.stringify(args)})`,
              ),
              /instanceId/,
            )
          }
          await assert.rejects(
            evaluate(openDirectory('missing-instance')),
            /实例不存在/,
          )
        },
      )

      await runScenario(
        'preview reads the remote location using instanceId',
        async () => {
          await goto('remote-location-contract')
          const location = await evaluate(
            `await (await import('/api/index.ts')).api.instanceRemoteLocation('i-remote')`,
          )
          assert.equal(location.host_id, 'host-aliyun')
          await assert.rejects(
            evaluate(
              `await (await import('/api/tauri.ts')).call('instance_remote_location', { instance_id: 'i-remote' })`,
            ),
            /instanceId/,
          )
        },
      )

      await runScenario(
        'preview downloads report progress through the public API',
        async () => {
          await goto('download-contract')
          const progress = await evaluate(`await (async () => {
          const { api } = await import('/api/index.ts')
          const values = []
          await api.downloadLauncherUpdate('1.0.0', value => values.push(value))
          return values
        })()`)
          assert.ok(progress.some((value) => value > 0 && value <= 100))
        },
      )

      await runScenario(
        '60 desktop API forwards file-opening calls and returns the native paths',
        async () => {
          await goto('desktop-contract', '#/', false)
          const result = await evaluate('await window.fixture')
          assert.deepEqual(result, {
            calls: [
              ['open_launcher_directory', {}],
              ['open_launcher_log', {}],
              ['open_instance_log', { instanceId: 'i-main' }],
            ],
            results: [
              '/fixture/data',
              '/fixture/data/logs/latest.log',
              '/fixture/data/logs',
            ],
          })
        },
      )

      await runScenario(
        '54 theme settings call the window API for main',
        async () => {
          await goto('theme', '#/settings')
          await click('button', '深色')
          await check(
            `fixture.themes.some(({ label, value }) => label === 'main' && value === 'dark')`,
          )
          assert.equal(
            await evaluate('document.body.getAttribute("arco-theme")'),
            'dark',
          )
          await click('button', '浅色')
          await check(
            `fixture.themes.some(({ label, value }) => label === 'main' && value === 'light')`,
          )
          await click('button', '跟随系统')
          await check(`fixture.themes.at(-1)?.value === null`)
        },
      )

      await runScenario(
        '36 show an invalid saved proxy and clear the error after repair',
        async () => {
          await goto('invalid-proxy', '#/settings')
          const alert = '.proxy-body [role="alert"]'
          await check(hasText('代理地址无效', alert))
          const address = '.proxy-body input[placeholder="http://127.0.0.1"]'
          await fill(address, 'http://127.0.0.1')
          await evaluate(`document.querySelector(${JSON.stringify(address)})
            .dispatchEvent(new Event('change', { bubbles: true }))`)
          await check(`!document.querySelector(${JSON.stringify(alert)})`)
          const saved = await evaluate(
            `(await (await import('/api/index.ts')).api.getSettings())`,
          )
          assert.equal(saved.proxy_url, 'http://127.0.0.1')
          assert.equal(saved.proxy_enabled, true)
          assert.equal(saved.proxy_status.state, 'configured')
        },
      )

      await runScenario(
        '52 host edits invalidate outstanding resource and catalog requests',
        async () => {
          await goto('host-cache', '#/settings')
          const snapshot = await evaluate(`await (async () => {
            const { useLauncherStore } = await import('/stores/launcher.ts')
            const { api } = await import('/api/index.ts')
            const store = useLauncherStore()
            await store.init()
            const hostId = store.currentHostId
            const homes = [], versions = [], catalog = []
            const queue = (requests) => () => new Promise((resolve, reject) => {
              requests.push({ resolve, reject })
            })
            api.listHomes = queue(homes)
            api.listVersions = queue(versions)
            api.fetchAvailableVersions = queue(catalog)
            api.fetchGithubVersions = async () => []

            const oldResources = store.loadHostResources(hostId)
            const oldCatalog = store.refreshRemoteVersions(true)
            store.setHosts(store.hosts.map(host => host.id === hostId
              ? { ...host, data_dir: '/fixture/new-data', registry: 'https://fixture.invalid' }
              : host))
            const newCatalog = store.refreshRemoteVersions(true)
            const catalogRequestCount = catalog.length
            homes[1].resolve([{ id: 'new-home' }])
            versions[1].resolve([{ id: 'new-version' }])
            homes[0].resolve([{ id: 'stale-home' }])
            versions[0].reject('stale version error')
            catalog[0].reject('stale catalog error')
            await Promise.all([oldResources, oldCatalog])
            const whileLoading = { loading: store.remoteLoading, error: store.remoteError }
            catalog[1]?.resolve([{ version: 'new-catalog' }])
            await newCatalog

            return {
              catalogRequestCount, whileLoading,
              homes: store.homes.map(home => home.id),
              versions: store.versions.map(version => version.id),
              versionError: store.versionError,
              catalog: store.remoteVersions.map(version => version.version),
              loading: store.remoteLoading,
            }
          })()`)
          assert.deepEqual(snapshot, {
            catalogRequestCount: 2,
            whileLoading: { loading: true, error: '' },
            homes: ['new-home'],
            versions: ['new-version'],
            versionError: '',
            catalog: ['new-catalog'],
            loading: false,
          })
        },
      )

      await runScenario(
        '55 release lists keep independent loading and clear offscreen errors',
        async () => {
          await goto('catalog', '#/install')
          await check('!!fixture.catalog["host-local"]')
          await evaluate(
            `fixture.catalog['host-local'].reject('模拟本机列表读取失败')`,
          )
          await check(hasText('模拟本机列表读取失败'))
          await click('.host-bar button', '阿里云服务器')
          await check('!!fixture.catalog["host-aliyun"]')
          await click('.host-bar button', '本机')
          await check(hasText('模拟本机列表读取失败'))
          await click('.host-bar button', '阿里云服务器')
          await evaluate(
            `fixture.catalog['host-local'].resolve([{ version: '9.8.1-fixture' }])`,
          )
          await check(hasText('正在向这台机器查询可安装的版本'))
          await evaluate(
            `fixture.catalog['host-aliyun'].resolve([{ version: '9.8.2-fixture' }])`,
          )
          await check(hasText('9.8.2-fixture'))
          await click('.host-bar button', '本机')
          await check(hasText('9.8.1-fixture'))
          assert.equal(await evaluate(hasText('模拟本机列表读取失败')), false)
        },
      )

      await runScenario(
        'changing the local npm registry and switching back reads a fresh list',
        async () => {
          await goto('local-registry-cache', '#/settings')
          const queries = await evaluate(`await (async () => {
            const { useLauncherStore } = await import('/stores/launcher.ts')
            const { api } = await import('/api/index.ts')
            const store = useLauncherStore()
            await store.init()
            const hostId = store.currentHostId
            const calls = []
            api.fetchGithubVersions = async () => []
            api.fetchAvailableVersions = async () => {
              const { registry } = store.hostById(hostId)
              calls.push(registry)
              return [{ version: '1.2.' + calls.length }]
            }
            for (const registry of ['https://a.invalid', 'https://b.invalid', 'https://a.invalid']) {
              store.setHosts(store.hosts.map(host => host.id === hostId ? { ...host, registry } : host))
              await store.refreshRemoteVersions()
            }
            return [calls, store.remoteVersions[0].version]
          })()`)
          assert.deepEqual(queries, [
            ['https://a.invalid', 'https://b.invalid', 'https://a.invalid'],
            '1.2.3',
          ])
        },
      )

      await runScenario(
        'shared registries reuse one request and render before GitHub',
        async () => {
          await goto('catalog-shared', '#/install')
          await check('!!fixture.catalog["host-local"] && !!fixture.github')
          await click('.host-bar button', '阿里云服务器')
          await evaluate(
            `fixture.catalog['host-local'].resolve([{ version: '9.8.1-fixture' }])`,
          )
          await check(hasText('9.8.1-fixture', '.install-item'))
          assert.deepEqual(await evaluate('fixture.catalogCalls'), [
            'host-local',
          ])
          await evaluate(`fixture.github([
            { version: '9.8.1-fixture', source: 'github' },
            { version: '9.8.2-fixture', source: 'github' },
          ])`)
          await check(hasText('9.8.2-fixture', '.install-item'))
          assert.deepEqual(
            await evaluate(`[...document.querySelectorAll('.install-item')].map(row => [
              row.querySelector('.version-name').textContent.trim(),
              row.innerText.includes('源码构建'),
            ])`),
            [
              ['9.8.2-fixture', true],
              ['9.8.1-fixture', false],
            ],
          )
        },
      )

      await runScenario(
        '61 retain the file avatar on HOME change and refresh it on replacement',
        async () => {
          await goto('avatar', '#/instances/i-main')
          await settings()
          const readInstance = `(await (await import('/api/index.ts')).api.listInstances(null, true))
          .find(instance => instance.id === 'i-main')`
          const avatars = `[...document.querySelectorAll('.detail-page .dl-avatar img')]`
          const images = () => evaluate(`${avatars}.map(img => img.src)`)
          async function allAvatars(src) {
            await check(`${avatars}.length === 2 && ${avatars}.every(
            img => img.src === ${JSON.stringify(src)} && img.naturalWidth > 0
          )`)
          }

          await fill('.icon-input', '/fixture/avatar-a.png')
          await click('.icon-field button', '应用')
          await check(`${avatars}.length === 2 && ${avatars}.every(
          img => img.src.startsWith('data:image/png') && img.naturalWidth > 0
        )`)
          const [original] = await images()
          const before = await evaluate(readInstance)
          await click('button.tab', '概览')
          await check('!document.querySelector(".icon-field")')
          await evaluate('fixture.holdNextIconRead = true')
          await settings()
          await check('typeof fixture.finishOldIcon === "function"')
          assert.equal(await evaluate('fixture.delayedIcon'), original)
          const reads = await evaluate('fixture.iconReads')
          await chooseHome('实验室环境 — /Users/demo/dsh-homes/lab')
          await click('.save-bar button', '保存')
          await check(hasText('没有改动', '.save-bar'))
          await check(`fixture.iconReads >= ${reads + 2}`)
          await allAvatars(original)
          const after = await evaluate(readInstance)
          assert.equal(after.home_id, 'h-lab')
          assert.match(after.icon, /^local:/)
          assert.notEqual(after.icon, before.icon)

          await fill('.icon-input', '/fixture/avatar-b.png')
          await click('.icon-field button', '应用')
          await check(`${avatars}.length === 2 && ${avatars}.every(
          img => img.src.startsWith('data:image/png') && img.naturalWidth > 0 &&
            img.src !== ${JSON.stringify(original)}
        )`)
          const [replacement] = await images()
          await evaluate('fixture.finishOldIcon()')
          await evaluate(
            'new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))',
          )
          assert.deepEqual(await images(), [replacement, replacement])
          assert.notEqual((await evaluate(readInstance)).icon, after.icon)
        },
      )

      await runScenario(
        '35 show icon cleanup warnings after deleting an instance and allow discarding the record',
        async () => {
          await goto('icon-cleanup', '#/instances/i-main')
          await settings()
          await click('.danger-card button', '删除实例')
          await click(`${modal} button`, '删除')
          await check(hasText('图标文件清理待重试', '.arco-message-warning'))
          await check(
            hasText('/fixture/icons/i-main.png', '.icon-cleanup-notice'),
          )
          await check(hasText('权限不足', '.icon-cleanup-notice'))
          await check('location.hash === "#/"')

          await click('.icon-cleanup-notice button', '移除记录')
          await check(`[...document.querySelectorAll('${modal}')].some(
            (dialog) => dialog.getBoundingClientRect().width && dialog.innerText.includes('如果文件仍在')
          )`)
          await click(`${modal} button`, '移除记录')
          await check('!document.querySelector(".icon-cleanup-notice")')
          assert.equal(await evaluate('fixture.pendingIcons.length'), 0)
        },
      )

      await runScenario(
        '51 copy the latest backend address before the next status event',
        async () => {
          await goto('address', '#/instances/i-remote')
          async function status(port, emit = true) {
            await evaluate(`fixture.address = { id: 'i-remote', state: 'running', profile: 'web',
              url: 'http://127.0.0.1:' + ${port}, exit_code: null };
              if (${emit}) fixture.status(fixture.address)`)
          }
          await status(45101)
          await more()
          await click(dropdown, '复制地址')
          await check('fixture.clipboard.length === 1')
          await status(45102, false)
          await evaluate(
            `fixture.reachableAddress = { ...fixture.address, url: 'http://127.0.0.1:45112' }`,
          )
          await more()
          await click(dropdown, '复制地址')
          await check('fixture.clipboard.length === 2')
          await evaluate('delete fixture.reachableAddress')
          const remoteMenu =
            '.instance-row:has(.inst-name[title="服务器实例"]) [title="更多操作"]'
          await evaluate(`location.hash = '#/instances'`)
          await status(45103, false)
          await click(remoteMenu)
          await click(dropdown, '复制地址')
          await check('fixture.clipboard.length === 3')
          assert.deepEqual(await evaluate('fixture.clipboard'), [
            'http://127.0.0.1:45101',
            'http://127.0.0.1:45112',
            'http://127.0.0.1:45103',
          ])
          await evaluate(`fixture.addressError = '当前没有可复制的本机地址'`)
          await click(remoteMenu)
          await click(dropdown, '复制地址')
          await check(
            hasText('当前没有可复制的本机地址', '.arco-message-error'),
          )
          assert.equal(await evaluate('fixture.clipboard.length'), 3)
          await evaluate('delete fixture.addressError')
          await evaluate(`location.hash = '#/instances/i-main'`)
          await check(hasText('主实例', '.detail-page'))
          await evaluate(`fixture.address = {
            id: 'i-main', state: 'running', profile: 'web',
            url: 'http://127.0.0.1:45104', exit_code: null
          };
          fixture.status({ ...fixture.address, url: 'http://127.0.0.1:45100' })`)
          await more()
          await click(dropdown, '复制地址')
          await check('fixture.clipboard.length === 4')
          assert.equal(
            await evaluate('fixture.clipboard[3]'),
            'http://127.0.0.1:45104',
          )
        },
      )

      await runScenario(
        '50 在实例详情区分远端位置与本机可达的地址',
        async () => {
          await goto('remote-address', '#/instances/i-remote')
          async function showAddresses(
            remoteAddress,
            localAddress,
            id = 'i-remote',
          ) {
            await evaluate(`fixture.address = {
              id: ${JSON.stringify(id)}, state: 'running', profile: 'web', exit_code: null,
              remote_url: ${JSON.stringify(remoteAddress)},
              url: ${JSON.stringify(localAddress)},
            }; fixture.status(fixture.address)`)
          }
          const addressRow = (label) =>
            `[...document.querySelectorAll('.detail-page .field-row')].find(
              row => row.querySelector('.field-label')?.innerText === ${JSON.stringify(label)})`
          async function expectAddress(label, address) {
            await check(
              `${addressRow(label)}?.querySelector('.field-value')?.innerText.trim() === ${JSON.stringify(address)}`,
            )
          }

          await showAddresses(
            'http://remote-user:remote-pass@127.0.0.1:3080/dsh?token=remote-token#private',
            'http://127.0.0.1:3080/dsh?token=local-token',
          )
          await expectAddress('远端位置', 'http://127.0.0.1:3080/dsh')
          await expectAddress(
            '本机可达的地址',
            'http://127.0.0.1:3080/dsh?token=local-token',
          )

          const forwarded = 'http://127.0.0.1:41080/dsh?token=local-token'
          await showAddresses(
            'http://192.0.2.10:80/dsh?token=remote-token',
            forwarded,
          )
          await expectAddress('远端位置', 'http://192.0.2.10:80/dsh')
          await expectAddress('本机可达的地址', forwarded)
          await click('.detail-page .field-value [title="复制地址"]')
          await check('fixture.clipboard.length === 1')
          assert.deepEqual(await evaluate('fixture.clipboard'), [forwarded])
          await click('.detail-page .field-value [title="打开"]')
          await check('fixture.opens[0] === "i-remote"')

          await showAddresses(
            'http://192.0.2.10:3080/dsh?token=remote-token',
            null,
          )
          await expectAddress('远端位置', 'http://192.0.2.10:3080/dsh')
          await expectAddress('本机可达的地址', '不可用')
          assert.equal(
            await evaluate(
              `${addressRow('本机可达的地址')}?.querySelectorAll('button').length`,
            ),
            0,
          )

          await showAddresses(null, forwarded)
          await expectAddress('本机可达的地址', forwarded)
          await check(`!(${addressRow('远端位置')})`)
          await showAddresses(null, null)
          await expectAddress('本机可达的地址', '不可用')

          await showAddresses('http://192.0.2.10:3080/dsh', null)
          await expectAddress('远端位置', 'http://192.0.2.10:3080/dsh')
          await evaluate("location.hash = '#/instances'")
          await check(hasText('服务器实例', '.instance-row.is-live'))
          assert.equal(
            await evaluate(hasText('192.0.2.10:3080', '.app-shell')),
            false,
          )

          await evaluate("location.hash = '#/instances/i-main'")
          await check(hasText('主实例', '.detail-page'))
          await showAddresses(null, 'http://127.0.0.1:45104', 'i-main')
          await expectAddress('地址', 'http://127.0.0.1:45104')
          await check(
            `!(${addressRow('远端位置')}) && !(${addressRow('本机可达的地址')})`,
          )
        },
      )

      await runScenario(
        '01 preview removal preserves a differently cased HOME',
        async () => {
          await goto('remove-version-case', '#/settings')
          const result = await evaluate(`await (async () => {
            const { api } = await import('/api/index.ts')
            const version = (await api.listVersions('host-local')).find(v => v.id === 'v-rc6')
            const error = await api.removeVersion(version.id, 'host-local', '/fixture/old-home')
              .then(() => null, String)
            await api.removeVersion(version.id, 'host-local', version.dedicated_home)
            const remaining = (await api.listHomes('host-local'))
              .filter(home => home.id.startsWith('fixture-')).map(home => home.id)
            return { remaining, error }
          })()`)
          assert.deepEqual(result.remaining, ['fixture-case-variant'])
          assert.match(result.error, /请重新确认删除版本/)
        },
      )

      await runScenario(
        '01 uninstall confirmation names the surviving HOME user',
        async () => {
          await goto('uninstall', '#/install')
          const remove = `[...document.querySelectorAll('.list-row')]
            .find(el => el.innerText.includes('0.1.0-rc.6'))
            ?.querySelector('button.btn--danger')`
          await check(`!!(${remove})`)
          await evaluate(`${remove}.click()`)
          await check(hasText('仍被实例「实验实例」使用，会保留该目录', modal))
          await click(`${modal} button`, '删除')
          await check(hasText('版本 0.1.0-rc.6 已删除'))
          assert.ok(
            await evaluate(`(await (await import('/api/index.ts')).api.listHomes('host-local'))
        .some(home => home.id === 'fixture-dedicated')`),
          )
        },
      )
    } catch (error) {
      if (!failures.length) await reportFailure('browser harness', error)
      throw error
    } finally {
      socket?.close()
      if (chrome?.pid && chrome.exitCode == null && chrome.signalCode == null) {
        const exited = once(chrome, 'exit')
        chrome.kill('SIGTERM')
        const killTimer = setTimeout(() => chrome.kill('SIGKILL'), 3000)
        try {
          await exited
        } finally {
          clearTimeout(killTimer)
        }
      }
      await diagnosticFile?.close()
      http?.close()
      http?.closeAllConnections()
      await vite?.close()
      if (failures.length)
        t.diagnostic(`Browser failure artifacts retained in ${profileDir}`)
      else await removeBrowserProfile(profileDir)
    }
  },
)
