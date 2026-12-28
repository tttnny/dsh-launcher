import type * as T from './types'
import { LOCAL_HOST_ID as LOCAL } from './types'
import { directoryCommand } from '../remoteCommand'
import { sshTargetError } from '../sshTarget'

export type Listener<V> = (payload: V) => void
type Saved = Omit<T.LauncherSettings, 'proxy_status'>
type Args = Record<string, unknown> | undefined
type St = T.InstanceStatus
type Inst = T.DshInstance
type Db = {
  pausedHostChecks?: string[]
  hosts: T.Host[]
  homes: T.DshHome[]
  versions: T.DshVersion[]
  instances: Inst[]
  settings: Saved
  running: Record<string, St>
  path_link: Record<string, string | null>
}

const MOCK_KEY = 'dsh-launcher.mock.v1'
const FDA_KEY = 'dsh-launcher.mock.full-disk-access'
const REMOTE = 'host-aliyun'
const LDIR = '/Users/demo/Library/Application Support/dsh-launcher'
const RDIR = '/home/demo/.local/share/dsh-launcher'
const collator = new Intl.Collator('en', { numeric: true })
const verRe = /^(\d+\.\d+\.\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/
const jp = <V>(s: string) => JSON.parse(s) as V
const DEF_RAW =
  '{"minimize_to_tray":true,"autostart":false,"last_instance_id":"i-main","theme":"system","log_level":"info","terminal":"system","proxy_enabled":false,"proxy_url":"http://127.0.0.1","proxy_port":7890,"no_proxy":"127.0.0.1,localhost,::1","proxy_apply_dsh":false}'
const SEED_JSON = `{"hosts":[{"id":"${LOCAL}","display_name":"本机","ssh_target":"","registry":null,"extra_env":{},"data_dir":null,"builtin":true},{"id":"${REMOTE}","display_name":"阿里云服务器","ssh_target":"zjq_aliyun","registry":null,"extra_env":{},"data_dir":"${RDIR}","builtin":false}],"homes":[{"id":"h-default","name":"默认 DSH_HOME","path":"/Users/demo/.dsh","host_id":"${LOCAL}"},{"id":"h-lab","name":"实验室环境","path":"/Users/demo/dsh-homes/lab","host_id":"${LOCAL}"},{"id":"h-remote","name":"服务器默认","path":"/home/demo/.dsh","host_id":"${REMOTE}"}],"versions":[{"id":"v-rc6","version":"0.1.0-rc.6","dir":"${LDIR}/versions/0.1.0-rc.6","dedicated_home":"${LDIR}/homes/0.1.0-rc.6","bin_ready":true,"path_linked":true,"host_id":"${LOCAL}"},{"id":"v-rc5","version":"0.1.0-rc.5","dir":"${LDIR}/versions/0.1.0-rc.5","dedicated_home":"${LDIR}/homes/0.1.0-rc.5","bin_ready":true,"path_linked":false,"host_id":"${LOCAL}"},{"id":"v-remote","version":"0.1.0-rc.6","dir":"${RDIR}/versions/0.1.0-rc.6","dedicated_home":"${RDIR}/homes/0.1.0-rc.6","bin_ready":true,"path_linked":false,"host_id":"${REMOTE}"}],"instances":[{"id":"i-main","name":"主实例","version_id":"v-rc6","home_id":"h-default","host_id":"${LOCAL}","env_overrides":{"DSH_TELEMETRY_DISABLED":"1"},"default_profile":"web","last_profile":"web"},{"id":"i-exp","name":"实验实例","version_id":"v-rc5","home_id":"h-lab","host_id":"${LOCAL}","env_overrides":{},"default_profile":null,"last_profile":null},{"id":"i-remote","name":"服务器实例","version_id":"v-remote","home_id":"h-remote","host_id":"${REMOTE}","env_overrides":{},"default_profile":"web","last_profile":"web"}],"settings":${DEF_RAW},"running":{},"path_link":{"${LOCAL}":"v-rc6"}}`
const BUNDLES_JSON =
  '[{"name":"@deepseek-ai/dsh-base","rowCount":9,"title":"DSH 基础","description":null,"version":"0.2.1-alpha.2","enabled":true,"installed":true,"removable":false,"optional":false,"availability":"installation","readOnlyReason":"management-required","errorCode":null},{"name":"@deepseek-ai/dsh-web-app","rowCount":3,"title":"DSH Web App","description":null,"version":"0.2.1-alpha.2","enabled":true,"installed":true,"removable":false,"optional":false,"availability":"installation","readOnlyReason":"management-required","errorCode":null},{"name":"@canglongcl/ds-bot","rowCount":1,"title":"ds-bot","description":null,"version":"^0.9.4","enabled":true,"installed":true,"removable":true,"optional":true,"availability":"profile","readOnlyReason":null,"errorCode":null},{"name":"@deepseek-ai/dsh-llm-anthropic","rowCount":2,"title":"Anthropic LLM","description":null,"version":"0.2.1-alpha.2","enabled":false,"installed":false,"removable":false,"optional":true,"availability":"installation","readOnlyReason":null,"errorCode":null},{"name":"ds-better-sidebar","rowCount":1,"title":"侧边栏增强","description":null,"version":"^1.2.0","enabled":false,"installed":true,"removable":true,"optional":true,"availability":"profile","readOnlyReason":null,"errorCode":null},{"name":"@example/dsh-missing","rowCount":0,"title":"缺失的层","description":null,"version":null,"enabled":false,"installed":false,"removable":true,"optional":true,"availability":"missing","readOnlyReason":null,"errorCode":"unknown-plugin"}]'
const D = jp<Record<string, any>>(
  `{"set":${DEF_RAW},"down":{"state":"unreachable","message":"ssh: connect to host zjq_aliyun port 22: Connection refused。确认 ssh zjq_aliyun 这台机器开着、地址没写错"},"tools":{"${LOCAL}":["v22.14.0","/usr/local/bin/node","11.17.0","/usr/local/bin/pnpm","brew"],"${REMOTE}":["v22.14.0","/home/demo/.nvm/versions/node/v22.14.0/bin/node","11.17.0","/home/demo/.local/share/pnpm/pnpm","nvm"]},"reqL":{"min_pnpm_major":11,"recommended_node_major":20,"pnpm_install_command":"npm install -g pnpm","node_install_command":"brew install node"},"reqR":{"min_pnpm_major":11,"recommended_node_major":20,"pnpm_install_command":"ssh zjq_aliyun '/bin/bash -ilc \\"curl -fsSL https://get.pnpm.io/install.sh | sh -\\"'","node_install_command":"ssh zjq_aliyun '/bin/bash -ilc \\"nvm install --lts\\"'"},"blank":{"title":null,"description":null,"rowCount":0,"removable":false,"optional":false,"availability":null,"readOnlyReason":null,"errorCode":null},"refusals":{"management-required":"该条目由 DSH 自身管理，不能在这里改动","unaddressable":"该条目由 DSH 自身管理，不能在这里改动","not-removable":"该补丁层随 DSH 发布，只能停用不能移除","unknown-plugin":"实例里找不到这个插件"},"st":{"url":null,"profile":null,"exit_code":null},"pg":{"message":null,"instance_id":null},"inst":{"default_profile":null,"last_profile":null},"ver":{"bin_ready":true,"path_linked":false},"out":{"errorCode":null,"diagnostic":null,"warnings":[]},"host":{"registry":null,"extra_env":{},"data_dir":null,"builtin":false},"conn":{"ok":true,"kind":null,"message":null,"system":{"os":"Linux","release":"6.8.0-45-generic","arch":"x86_64"},"node":{"path":"/home/linuxbrew/.linuxbrew/bin/node","version":"v26.0.0"},"pnpm":{"path":"/home/demo/.local/share/pnpm/pnpm","version":"11.1.2"}},"skips":[{"tool":"node","path":"/usr/bin/node","version":"v18.19.1","reason":"below-minimum","major":18},{"tool":"pnpm","path":"/usr/bin/pnpm","version":"9.15.0","reason":"below-minimum","major":9}],"upd":{"current":"0.0.1-rc.1","channel":"dev","up_to_date":false,"latest":"0.0.1-rc.2","url":"https://github.com/tttnny/dsh-launcher/releases/tag/v0.0.1-rc.2","has_installer":true,"ready_to_restart":false},"aliases":[{"alias":"zjq_aliyun","host_name":"47.98.1.2","user":"root","port":2222},{"alias":"lab-gpu","host_name":"10.0.0.7","user":"deploy","port":null}],"verReg":[{"version":"0.1.0-rc.6","released_at":"2026-08-01T12:00:00Z","source":"npm"},{"version":"0.0.9-mirror.2","released_at":"2026-05-20T08:00:00Z","source":"npm"}],"verDef":[{"version":"0.1.0-rc.6","released_at":"2026-08-01T12:00:00Z"},{"version":"0.1.0-rc.5","released_at":"2026-07-15T09:30:00Z"},{"version":"0.1.0-rc.4","released_at":"2026-07-01T10:00:00Z"},{"version":"0.1.0-rc.3","released_at":"2026-06-15T08:00:00Z"}],"verGh":[{"version":"0.1.2-alpha.1","released_at":"2026-10-01T08:00:00Z","source":"github"}],"task":{"kind":"install-version","state":"running","percent":0,"message":null,"instance_id":null,"logs":[]}}`,
)
const SNAKE_CASE_COMMANDS = new Set([
  'start_install_version_task',
  'list_profiles',
  'create_profile',
  'copy_profile',
  'rename_profile',
  'delete_profile',
  'check_instance_health',
  'list_plugins',
  'set_bundle_enabled',
  'remove_bundle',
])

const hostSt: Record<string, T.HostStatus> = { [REMOTE]: D.down }
const hostHomes: Record<string, string> = { [REMOTE]: '/home/demo' }
const tasks = new Map<string, T.TaskInfo>()
const profiles: Record<string, string[]> = {}
const nativeStore: Record<string, T.PluginView> = {}
const overrides: Record<string, Record<string, string | undefined>> = {}
const statusSubs = new Set<Listener<St>>()
const progSubs = new Set<Listener<T.TaskProgress>>()
const logSubs = new Set<Listener<T.TaskLog>>()

function fail(msg: string): never {
  throw new Error(msg)
}
const uid = (p: string) =>
  `${p}-${'xxxxxxxx-xxxx-4xxx'.replace(/x/g, () => ((Math.random() * 16) | 0).toString(16))}`
const hid = (x: { host_id?: string }) => x.host_id ?? LOCAL
const onH = (x: { host_id?: string }, id: string) => hid(x) === id
const isDown = (id: string) =>
  (hostSt[id]?.state ?? 'reachable') === 'unreachable'
const isOn = (st?: St) => st?.state === 'running' || st?.state === 'starting'
const normLa = (m: unknown, local: boolean): T.LaunchAddressMode => {
  const s = typeof m === 'string' ? m.trim() : ''
  if (!s) return local ? 'loopback' : 'direct'
  if (local) {
    if (s === 'lan' || s === 'direct' || s === 'tailscale') return 'lan'
    if (s === 'public') return 'public'
    return 'loopback'
  }
  if (s === 'forward' || s === 'default' || s === 'custom') return 'forward'
  return 'direct'
}
const mockLocalLanIp = () =>
  (globalThis as unknown as { __mockLocalLanIp?: string }).__mockLocalLanIp ??
  '172.20.10.2'
const mockLocalPublicIp = (): string | null =>
  (
    globalThis as unknown as {
      __mockLocalPublicIp?: string | null
    }
  ).__mockLocalPublicIp === undefined
    ? null
    : (globalThis as unknown as { __mockLocalPublicIp?: string | null })
        .__mockLocalPublicIp || null

const emit = <V>(s: Set<Listener<V>>, v: V) => s.forEach((fn) => fn(v))
const saveDb = <V = undefined>(db: Db, val?: V) => (
  localStorage.setItem(MOCK_KEY, JSON.stringify(db)),
  val as V
)
const byId = <X extends { id: string }>(xs: X[], id: string, m: string) =>
  xs.find((x) => x.id === id) ?? fail(m)
const mkSt = (id: string, state: T.InstanceState, ex?: object): St => ({
  ...D.st,
  id,
  state,
  ...ex,
})
const unreach = (id: string, i?: Inst) =>
  mkSt(id, 'unreachable', {
    remote_url: null,
    profile: i?.last_profile ?? i?.default_profile ?? null,
  })
const mkPg = (id: string, state: T.TaskState, percent: number, ex?: object) =>
  ({ ...D.pg, id, state, percent, ...ex }) as T.TaskProgress
const mkInst = (p: Partial<Inst>) =>
  ({ ...D.inst, id: uid('i'), env_overrides: {}, ...p }) as Inst
const dedPath = (h: T.Host, name: string) => {
  const dir = h.data_dir ?? LDIR
  const sep = dir.includes('\\') ? '\\' : '/'
  return `${dir}${sep}homes${sep}${name.replace(/[^\w一-龥.-]+/g, '_')}`
}
const openWin = (url: string) => (
  window.open(url, '_blank', 'noopener,noreferrer'),
  undefined
)

function cmpVer(a: string, b: string) {
  const [l, r] = [verRe.exec(a), verRe.exec(b)]
  if (!l || !r) return Number(!!l) - Number(!!r)
  const c = collator.compare(l[1], r[1])
  if (c || !l[2] || !r[2]) return c || Number(!l[2]) - Number(!r[2])
  const [ls, rs] = [l[2].split('.'), r[2].split('.')]
  for (let i = 0; i < Math.min(ls.length, rs.length); i++) {
    const [x, y] = [ls[i], rs[i]]
    if (x === y) continue
    const [xn, yn] = [/^\d+$/.test(x), /^\d+$/.test(y)]
    return xn && yn ? +x - +y : xn !== yn ? (xn ? -1 : 1) : x < y ? -1 : 1
  }
  return ls.length - rs.length
}

function proxyStatus(s: Saved): T.ProxyStatus {
  if (!s.proxy_enabled) return { state: 'disabled' }
  const addr = s.proxy_url.trim()
  const bad = (message: string): T.ProxyStatus => ({
    state: 'invalid',
    message,
  })
  try {
    const u = new URL(addr)
    if (u.protocol === 'http:' || u.protocol === 'https:') {
      const host = addr.split('://')[1]?.split(/[/?#]/)[0] ?? ''
      return u.port !== '0' && (/:\d+$/.test(host) || s.proxy_port > 0)
        ? { state: 'configured' }
        : bad('代理端口无效，请在设置中填写 1 至 65535 之间的端口。')
    }
  } catch {}
  return bad('代理地址无效，请在设置中填写有效的 http:// 或 https:// 地址。')
}

function loadDb(): Db {
  try {
    const raw = localStorage.getItem(MOCK_KEY)
    if (raw) {
      const db = jp<Db>(raw)
      db.settings = { ...D.set, ...db.settings }
      for (const v of db.versions) {
        v.dedicated_home ??= `${LDIR}/homes/${v.version}`
        v.bin_ready ??= true
        v.path_linked ??= false
      }
      if (typeof db.path_link === 'string' || db.path_link == null)
        db.path_link = { [LOCAL]: db.path_link ?? null }
      const seed = jp<Db>(SEED_JSON).hosts
      const had = Array.isArray(db.hosts)
      db.hosts ??= [seed[0]]
      for (const x of [...db.homes, ...db.versions, ...db.instances])
        x.host_id ??= LOCAL
      if (!had) db.hosts.push(seed[1])
      return db
    }
  } catch {}
  return saveDb(jp<Db>(SEED_JSON), jp<Db>(SEED_JSON))
}

const hostOf = (db: Db, id: string) =>
  db.hosts.find((h) => h.id === id) ?? db.hosts[0] ?? jp<Db>(SEED_JSON).hosts[0]
const argOf = (a: Args, cmd: string, k: string) =>
  a?.[
    SNAKE_CASE_COMMANDS.has(cmd)
      ? k.replace(/[A-Z]/g, (c) => `_${c.toLowerCase()}`)
      : k
  ]
const hidOf = (cmd: string, a: Args) =>
  String(argOf(a, cmd, 'hostId') ?? '').trim() || LOCAL
const checkUp = (h: T.Host) => {
  if (isDown(h.id))
    fail(`连不上：${hostSt[h.id]?.message ?? `ssh ${h.ssh_target} 没有回应`}`)
}
const checkLocal = (h: T.Host) => {
  if (!h.builtin)
    fail(`「${h.display_name}」上的DSH_HOME 目录不在本机，启动器不会在本机动它`)
}

function settlePath(h: T.Host, raw: string) {
  const home = hostHomes[h.id] ?? '/home/demo'
  const req =
    raw === '~'
      ? home
      : raw.startsWith('~/')
        ? `${home}/${raw.slice(2)}`
        : raw.startsWith('~')
          ? fail(`不支持 ~用户名 形式的路径：${raw}`)
          : raw
  if (!req.startsWith('/')) fail(`请填写绝对路径（以 / 开头）：${raw}`)
  const out: string[] = []
  for (const s of req.split('/'))
    s === '..' ? out.pop() : s && s !== '.' && out.push(s)
  return `/${out.join('/')}`
}

function validProf(raw: unknown) {
  const n = String(raw ?? '').trim()
  if (!n) fail('Profile 名称不能为空')
  if (n === '__temp__' || n === 'node_modules')
    fail(`「${n}」为保留名称，不能使用`)
  if (!/^[A-Za-z0-9._-]+$/.test(n))
    fail('Profile 名称只能包含字母、数字、-、_、.')
  return n
}

export const snapshotTaskLogs = (t: Pick<T.TaskInfo, 'state' | 'logs'>) =>
  t.state === 'done' ? [] : t.logs.slice(t.state === 'running' ? 0 : -50)
const sample = (id: string): string[] =>
  Object.prototype.hasOwnProperty.call(D.tools, id)
    ? D.tools[id]
    : fail('无模拟探测样本')

function runtimeOf(id: string, t = sample(id)): T.RuntimeStatus {
  const ov = (overrides[id] ??= {})
  const rem = id !== LOCAL
  const mk = (k: 'node' | 'pnpm', i: number, fb: T.ToolSource) => ({
    installed: true,
    version: t[i],
    path: ov[k] ?? t[i + 1],
    source: (ov[k] ? 'manual' : fb) as T.ToolSource,
    manual_path: ov[k] ?? null,
  })
  return {
    host_id: id,
    node: mk('node', 0, 'system'),
    pnpm: mk('pnpm', 2, rem ? 'fallback' : 'system'),
    managers: [t[4]],
    node_below_recommended: false,
    requirements: rem ? D.reqR : D.reqL,
    system_env_shell: rem ? '/bin/bash' : '/bin/zsh',
    skipped_candidates: rem ? D.skips : [],
  }
}

const bundlesFor = (k: string) =>
  (nativeStore[k] ??= {
    mode: 'managed',
    instanceId: null,
    reason: null,
    bundles: jp(BUNDLES_JSON),
  }).bundles
const downMsg = (h: T.Host) =>
  `主机「${h.display_name}」现在连不上（${hostSt[h.id]?.message?.trim() || '那台机器没有回应'}）。那台机器上的实例问不到，Profile 文件也读不到；恢复连接后点「重试」。`
const downHome = (db: Db, homeId: string) => {
  const hm = db.homes.find((h) => h.id === homeId)
  const h = hm ? hostOf(db, hid(hm)) : undefined
  return h && isDown(h.id) ? h : null
}
function liveId(db: Db, homeId: string, prof: string, prefer?: string | null) {
  const own = db.instances.filter((i) => i.home_id === homeId)
  const ok = (i: Inst) =>
    db.running[i.id]?.state === 'running' && db.running[i.id]?.profile === prof
  const hit = prefer ? own.find((i) => i.id === prefer && ok(i)) : undefined
  return (hit ?? own.find(ok))?.id ?? null
}
function viewOf(db: Db, homeId: string, prof: string, iid: string | null) {
  const bs = bundlesFor(`${homeId}:${prof}`)
  const down = downHome(db, homeId)
  if (down)
    return {
      mode: 'unreachable',
      instanceId: null,
      reason: downMsg(down),
      bundles: [],
    }
  if (!iid)
    return {
      mode: 'not-running',
      instanceId: null,
      reason: '实例未在运行：启动该实例后即可在这里管理它的补丁层。',
      bundles: bs.map((b) => ({ ...b, ...D.blank }) as T.BundleItem),
    }
  return { mode: 'managed', instanceId: iid, reason: null, bundles: bs }
}

const outMsg = (ok: boolean, stage: string, target: string, ex?: object) =>
  ({
    ...D.out,
    changed: ok,
    application: ok ? 'applied' : 'failed',
    stage,
    target,
    ...ex,
  }) as T.ChangeOutcome
const refusal = (st: string, tg: string, code: string) =>
  outMsg(false, st, tg, {
    errorCode: code,
    diagnostic: D.refusals[code] ?? (code || '实例未说明原因'),
  })
const dedHomes = (db: Db, h: T.Host, v: T.DshVersion) =>
  db.homes.filter((x) => onH(x, h.id) && x.path === v.dedicated_home)
function dedUsers(db: Db, h: T.Host, v: T.DshVersion) {
  const ids = new Set(dedHomes(db, h, v).map((x) => x.id))
  return db.instances
    .filter((i) => onH(i, h.id) && i.version_id !== v.id && ids.has(i.home_id))
    .map((i) => i.name)
}
function profState(db: Db, homeId: string) {
  const home = db.homes.find((h) => h.id === homeId)
  checkUp(hostOf(db, home ? hid(home) : LOCAL))
  const base = home?.path.endsWith('.dsh') ? ['web', 'demo', 'pack'] : []
  const extras = (profiles[homeId] ??= [])
  return {
    home,
    base,
    extras,
    has: (n: string) => base.includes(n) || extras.includes(n),
  }
}

function runInstall(db: Db, ver: string, h: T.Host) {
  checkUp(h)
  if (!ver) fail('版本号不能为空')
  if (db.instances.some((i) => i.name === ver && onH(i, h.id)))
    fail('同名实例已存在')
  for (const t of tasks.values()) {
    if (t.state !== 'running' || t.host_id !== h.id) continue
    if (t.instance_name === ver) fail('同名实例的下载任务已在进行中')
    if (t.kind === 'install-version' && t.version === ver)
      fail(`版本 ${ver} 的下载任务已在进行中`)
  }
  const dir = h.data_dir ?? LDIR
  const sep = dir.includes('\\') ? '\\' : '/'
  const ded = dedPath(h, ver)
  const id = uid('t')
  tasks.set(id, {
    ...D.task,
    id,
    label: `下载 DSH ${ver} 并创建实例「${ver}」`,
    version: ver,
    host_id: h.id,
    created_at: Date.now(),
    instance_name: ver,
    logs: [],
  })
  emit(progSubs, mkPg(id, 'running', 0))
  const logs =
    `npm http fetch GET 200 https://registry.npmjs.org/@deepseek-ai%2fdsh 120ms\nnpm http fetch GET 200 https://registry.npmjs.org/@deepseek-ai/dsh/-/dsh-${ver}.tgz 480ms\nnpm info ok\nadded 213 packages in 2s`.split(
      '\n',
    )
  let step = 0
  const timer = setInterval(() => {
    const t = tasks.get(id)
    if (!t || t.state !== 'running') return clearInterval(timer)
    if (step < logs.length) {
      const line = logs[step++]
      t.logs.push(line)
      t.percent = Math.min(95, t.percent + 20)
      emit(logSubs, { id, line })
      return emit(progSubs, mkPg(id, 'running', t.percent))
    }
    clearInterval(timer)
    const cur = loadDb()
    const elig = cur.instances.flatMap((i) => {
      const v =
        onH(i, h.id) &&
        cur.versions.find((x) => x.id === i.version_id && onH(x, h.id))
      return v && cur.homes.some((x) => x.id === i.home_id && onH(x, h.id))
        ? [{ i, ver: v.version }]
        : []
    })
    const prev = elig.reverse().sort((x, y) => cmpVer(y.ver, x.ver))[0]?.i
    const norm = (p: string) =>
      h.id === LOCAL ? p.replace(/\\/g, '/').toLowerCase() : p
    let homeId =
      prev?.home_id ??
      cur.homes.find((x) => onH(x, h.id) && norm(x.path) === norm(ded))?.id
    if (!homeId)
      cur.homes.push({
        id: (homeId = uid('h')),
        name: ver,
        path: ded,
        host_id: h.id,
      })
    let vObj = cur.versions.find((v) => v.version === ver && onH(v, h.id))
    if (!vObj) {
      vObj = {
        ...D.ver,
        id: uid('v'),
        version: ver,
        dir: `${dir}${sep}versions${sep}${ver}`,
        dedicated_home: ded,
        host_id: h.id,
      } as T.DshVersion
      cur.versions.push(vObj)
    }
    const inst = mkInst({
      name: ver,
      version_id: vObj.id,
      home_id: homeId,
      host_id: h.id,
      default_profile: prev?.default_profile ?? null,
      last_profile: prev?.last_profile ?? null,
      port: prev?.port,
    })
    cur.instances.push(inst)
    saveDb(cur)
    Object.assign(t, { state: 'done', percent: 100, instance_id: inst.id })
    emit(progSubs, mkPg(id, 'done', 100, { instance_id: inst.id }))
  }, 600)
  return id
}

function mutateProf(db: Db, cmd: string, a: Args) {
  const homeId = String(a?.home_id ?? '')
  const { extras, has } = profState(db, homeId)
  const ren = cmd === 'rename_profile'
  const oldN = String(a?.[ren ? 'old_name' : 'name'] ?? '')
  const busy = db.instances.filter(
    (i) =>
      i.home_id === homeId &&
      db.running[i.id]?.profile === oldN &&
      isOn(db.running[i.id]),
  )
  if (busy.length)
    fail(
      `请先停止正在使用该 Profile 的实例：${busy.map((i) => i.name).join('、')}`,
    )
  if (!ren && (oldN === '__temp__' || oldN === 'node_modules'))
    fail(`「${oldN}」为保留名称，不能删除`)
  const newN = ren ? validProf(a?.new_name) : null
  if (!has(oldN)) fail(`Profile「${oldN}」不存在`)
  if (newN && has(newN)) fail(`Profile「${newN}」已存在`)
  if (ren) {
    const idx = extras.indexOf(oldN)
    if (idx >= 0) extras[idx] = newN!
  } else profiles[homeId] = extras.filter((x) => x !== oldN)
  for (const i of db.instances) {
    if (i.home_id !== homeId) continue
    if (i.default_profile === oldN) i.default_profile = newN
    if (i.last_profile === oldN) i.last_profile = newN
  }
  return saveDb(db, ren ? newN : undefined)
}

function mutateHost(db: Db, add: boolean, id: string, inp: T.HostInput) {
  const h = add ? null : byId(db.hosts, id, `主机不存在: ${id}`)
  const name = String(inp.display_name ?? '').trim()
  const target = String(inp.ssh_target ?? '').trim()
  if (add && !name) fail('主机的显示名不能为空')
  if (!h?.builtin) {
    const err = sshTargetError(target)
    if (err) fail(err)
    if (add && db.hosts.some((x) => x.ssh_target === target))
      fail('已经有一台主机用这个 ssh 目标')
  }
  const next = (h ?? { ...D.host, id: uid('host') }) as T.Host
  if (!next.builtin) next.ssh_target = target
  next.display_name = name || next.display_name
  next.registry = inp.registry ?? null
  next.extra_env = inp.extra_env ?? {}
  next.data_dir = inp.data_dir ?? null
  if (add) db.hosts.push(next)
  return saveDb(db, next)
}

export async function mockCall<R>(cmd: string, a?: Args): Promise<R> {
  const db = loadDb()
  const str = (k: string) => String(a?.[k] ?? '')
  const hostArg = () => hostOf(db, hidOf(cmd, a))
  const dropInst = (id: string) => (
    delete db.running[id],
    db.settings.last_instance_id === id && (db.settings.last_instance_id = null)
  )

  switch (cmd) {
    case 'list_hosts':
      return db.hosts.map((h) => ({
        ...h,
        status: hostSt[h.id] ?? null,
        auto_connect: !db.pausedHostChecks?.includes(h.id),
      })) as R
    case 'create_host':
    case 'update_host':
      return mutateHost(
        db,
        cmd === 'create_host',
        str('id'),
        (a?.input ?? {}) as T.HostInput,
      ) as R
    case 'delete_host': {
      const id = str('id')
      if (byId(db.hosts, id, `主机不存在: ${id}`).builtin)
        fail('本机是内置的，不能删除')
      db.hosts = db.hosts.filter((x) => x.id !== id)
      db.homes = db.homes.filter((x) => x.host_id !== id)
      db.versions = db.versions.filter((x) => x.host_id !== id)
      db.instances = db.instances.filter((x) => x.host_id !== id)
      delete hostSt[id]
      return saveDb(db) as R
    }
    case 'test_host_connection': {
      const id = str('id')
      const h = byId(db.hosts, id, `主机不存在: ${id}`)
      if (h.builtin) fail('本机就在这台 Mac 上，不需要测试连接')
      const err = sshTargetError(h.ssh_target)
      if (err) fail(err)
      let [dir, problem]: [string | null, string | null] = [null, null]
      try {
        dir = settlePath(
          h,
          (h.data_dir ?? '').trim() || '~/.local/share/dsh-launcher',
        )
      } catch (e) {
        problem = e instanceof Error ? e.message : String(e)
      }
      const home = (hostHomes[id] ??= '/home/demo')
      hostSt[id] = { state: 'reachable', message: null }
      if (dir && h.data_dir !== dir) ((h.data_dir = dir), saveDb(db))
      return {
        ...D.conn,
        home,
        data_dir: dir,
        data_dir_problem: problem,
        data_dir_exists: dir !== null,
      } as R
    }
    case 'set_host_auto_connect': {
      const id = str('id')
      if (byId(db.hosts, id, `主机不存在: ${id}`).builtin)
        fail('本机不需要自动检测')
      const p = new Set(db.pausedHostChecks)
      a?.enabled ? p.delete(id) : p.add(id)
      db.pausedHostChecks = [...p]
      saveDb(db)
      if (a?.enabled) await mockCall('test_host_connection', { id })
      return undefined as R
    }
    case 'list_ssh_aliases':
      return D.aliases as R
    case 'list_homes': {
      const h = hostArg()
      if (!a?.registeredOnly && !h.builtin && !isDown(h.id)) {
        const path = `${hostHomes[h.id] ?? '/home/demo'}/.dsh`
        if (!db.homes.some((x) => onH(x, h.id) && x.path === path)) {
          const item = {
            id: `home-user-dsh-${h.id}`,
            name: '用户默认 (~/.dsh)',
            path,
            host_id: h.id,
          }
          ;(db.homes.push(item), saveDb(db))
        }
      }
      return db.homes.filter((x) => onH(x, h.id)) as R
    }
    case 'default_dedicated_home_path':
      return dedPath(hostArg(), String(a?.name ?? 'instance')) as R
    case 'create_home': {
      const h = hostArg()
      const [name, raw] = [str('name').trim(), str('path').trim()]
      if (!name || !raw) fail('名称与路径不能为空')
      const path = h.builtin ? raw : settlePath(h, raw)
      const hit = db.homes.find((x) => onH(x, h.id) && x.path === path)
      if (hit) return hit as R
      const home = { id: uid('h'), name, path, host_id: h.id }
      db.homes.push(home)
      return saveDb(db, home) as R
    }
    case 'remove_home': {
      const [id, hostId] = [str('id'), hidOf(cmd, a)]
      if (db.instances.some((i) => i.home_id === id))
        fail('该 DSH_HOME 仍被实例引用，无法删除')
      const hm = db.homes.find((x) => x.id === id)
      if (!hm || !onH(hm, hostId)) fail('该主机下没有这个 DSH_HOME')
      db.homes = db.homes.filter((x) => x.id !== id)
      return saveDb(db) as R
    }
    case 'list_versions': {
      const h = hostArg()
      checkUp(h)
      return db.versions
        .filter((v) => onH(v, h.id))
        .map((v) => ({
          ...v,
          dedicated_home_users: dedUsers(db, h, v),
          bin_ready: v.bin_ready ?? true,
          path_linked: (db.path_link[h.id] ?? null) === v.id,
        })) as R
    }
    case 'fetch_available_versions': {
      const h = hostArg()
      if (h.registry) checkUp(h)
      return (h.registry ? D.verReg : D.verDef) as R
    }
    case 'fetch_github_versions':
      return D.verGh as R
    case 'start_install_version_task':
      return runInstall(db, str('version').trim(), hostArg()) as R
    case 'get_runtime_status':
      return runtimeOf(hidOf(cmd, a)) as R
    case 'set_toolchain_override': {
      const tool = a?.tool
      if (tool !== 'node' && tool !== 'pnpm') fail('工具名必须是 node 或 pnpm')
      const id = hidOf(cmd, a)
      const t = sample(id)
      ;(overrides[id] ??= {})[tool] =
        typeof a?.path === 'string' ? a.path.trim() || undefined : undefined
      return runtimeOf(id, t) as R
    }
    case 'list_tasks':
      return [...tasks.values()]
        .sort((x, y) => y.created_at - x.created_at)
        .map((t) => ({ ...t, logs: snapshotTaskLogs(t) })) as R
    case 'remove_task':
    case 'cancel_task': {
      const id = str('id')
      const t = tasks.get(id) ?? fail('任务不存在')
      if (cmd === 'remove_task') {
        if (t.state === 'running') fail('任务仍在运行中，请先取消')
        tasks.delete(id)
      } else {
        Object.assign(t, { state: 'cancelled', message: '已取消' })
        emit(progSubs, mkPg(id, 'cancelled', t.percent, { message: '已取消' }))
      }
      return undefined as R
    }
    case 'remove_version': {
      const [id, h] = [str('id'), hostArg()]
      checkUp(h)
      const rm =
        db.versions.find((v) => v.id === id && onH(v, h.id)) ??
        fail('该主机下没有这个版本')
      if (
        a?.expectedDedicatedHome &&
        rm.dedicated_home !== a.expectedDedicatedHome
      )
        fail('专属数据目录已更改，请重新确认删除版本')
      if (!a?.keepDedicatedHome && !dedUsers(db, h, rm).length) {
        const ids = new Set(dedHomes(db, h, rm).map((x) => x.id))
        db.homes = db.homes.filter((x) => !ids.has(x.id))
      }
      db.instances
        .filter((x) => x.version_id === id)
        .forEach((i) => dropInst(i.id))
      db.instances = db.instances.filter((i) => i.version_id !== id)
      db.versions = db.versions.filter((v) => v.id !== id)
      if (db.path_link[h.id] === id) db.path_link[h.id] = null
      return saveDb(db) as R
    }
    case 'set_version_path_link': {
      const h = hostArg()
      checkUp(h)
      const id = a?.id == null ? null : String(a.id)
      if (id !== null && !db.versions.some((v) => v.id === id && onH(v, h.id)))
        fail('版本不存在')
      db.path_link[h.id] = id
      return saveDb(db) as R
    }
    case 'list_instances': {
      const hostId = a?.allHosts ? null : hidOf(cmd, a)
      return db.instances
        .filter((i) => hostId === null || onH(i, hostId))
        .map((i) => ({
          ...i,
          launch_address_mode: normLa(
            i.launch_address_mode,
            !!hostOf(db, hid(i)).builtin,
          ),
          version_name:
            db.versions.find((x) => x.id === i.version_id && onH(x, hid(i)))
              ?.version ?? null,
        })) as R
    }
    case 'create_instance': {
      const [name, vid, homeId, hostId] = [
        str('name').trim(),
        str('versionId'),
        str('homeId'),
        hidOf(cmd, a),
      ]
      if (!name) fail('实例名称不能为空')
      if (db.instances.some((i) => i.name === name && onH(i, hostId)))
        fail('同名实例已存在')
      if (!onH(byId(db.versions, vid, 'DSH 版本不存在'), hostId))
        fail('DSH 版本不属于该主机')
      if (!onH(byId(db.homes, homeId, 'DSH_HOME 不存在'), hostId))
        fail('DSH_HOME 不属于该主机')
      const isLocal = hostId === LOCAL
      const inst = mkInst({
        name,
        version_id: vid,
        home_id: homeId,
        host_id: hostId,
        launch_address_mode: isLocal ? 'loopback' : 'direct',
      })
      db.instances.push(inst)
      return saveDb(db, inst) as R
    }
    case 'delete_instance': {
      const [id, hostId] = [str('id'), hidOf(cmd, a)]
      const inst = db.instances.find((i) => i.id === id)
      if (!inst || !onH(inst, hostId)) fail('实例不存在')
      db.instances = db.instances.filter((i) => i.id !== id)
      dropInst(id)
      return saveDb(db) as R
    }
    case 'update_instance': {
      const inp = a?.input as Inst
      const cur = db.instances.find((i) => i.id === inp.id)
      if (!cur || !onH(cur, hidOf(cmd, a))) fail('实例不存在')
      if (
        db.instances.some(
          (i) => i.name === inp.name && i.id !== inp.id && onH(i, hid(cur)),
        )
      )
        fail('同名实例已存在')
      const p = inp.port
      const okP =
        typeof p === 'number' && Number.isInteger(p) && p >= 1 && p <= 65535
      const runOn = isOn(db.running[inp.id])
      if (cur.home_id !== inp.home_id && runOn)
        fail('请先停止实例，再更改数据目录')
      const isLocal = !hostOf(db, hid(cur)).builtin
      const curMode = normLa(cur.launch_address_mode, !isLocal)
      const laMode = normLa(inp.launch_address_mode, !isLocal)
      if (runOn && curMode !== laMode) fail('请先停止实例，再更改启动地址')
      const nextP = okP ? p : null
      if (runOn && cur.port !== nextP) fail('请先停止实例，再更改监听端口')
      const next = {
        ...inp,
        port: nextP,
        host_id: cur.host_id,
        launch_address_mode: laMode,
        launch_address_value: null,
      }
      db.instances = db.instances.map((i) => (i.id === inp.id ? next : i))
      return saveDb(db, next) as R
    }
    case 'list_profiles': {
      const { home, base, extras } = profState(db, str('home_id'))
      return [
        ...(home ? (base.length ? base : ['web']) : fail('DSH_HOME 不存在')),
        ...extras,
      ] as R
    }
    case 'create_profile':
    case 'copy_profile': {
      const { extras, has } = profState(db, str('home_id'))
      const n = validProf(a?.name)
      if (cmd === 'copy_profile' && !has(str('source')))
        fail(`Profile「${str('source')}」不存在`)
      if (has(n)) fail(`Profile「${n}」已存在`)
      return (extras.push(n), n as R)
    }
    case 'rename_profile':
    case 'delete_profile':
      return mutateProf(db, cmd, a) as R
    case 'preview_launch_address': {
      const reqHostId = hidOf('preview_launch_address', a)
      const h =
        db.hosts.find((x) => x.id === reqHostId) ??
        db.hosts.find((x) => x.builtin)!
      const mode = normLa(String(a?.mode ?? ''), h.builtin)
      const port = typeof a?.port === 'number' && a.port > 0 ? a.port : null
      const base = {
        mode,
        address_kind: null as string | null,
        bind_host: null as string | null,
        access_host: null as string | null,
        listen_port: port,
        error: null as string | null,
      }
      if (mode === 'forward')
        return {
          ...base,
          address_kind: '回环地址',
          access_host: '127.0.0.1',
        } as R
      if (h.builtin) {
        if (mode === 'loopback')
          return {
            ...base,
            address_kind: '回环地址',
            bind_host: '127.0.0.1',
            access_host: '127.0.0.1',
          } as R
        if (mode === 'public') {
          const pub = mockLocalPublicIp()
          if (!pub)
            return {
              ...base,
              error: '本机未检测到公网 IP，请改用局域网',
            } as R
          return {
            ...base,
            address_kind: '公网地址',
            bind_host: pub,
            access_host: pub,
          } as R
        }
        const lan = mockLocalLanIp()
        return {
          ...base,
          address_kind: '局域网地址',
          bind_host: lan,
          access_host: lan,
        } as R
      }
      const kindOverride = (
        globalThis as unknown as { __mockSshAddrKind?: string }
      ).__mockSshAddrKind
      const target = h.ssh_target || ''
      const map: Record<string, { ip: string; kind: string }> = {
        tailscale: { ip: '100.101.102.103', kind: 'Tailscale 地址' },
        lan: { ip: '172.20.148.15', kind: '局域网地址' },
        public: { ip: '47.98.1.2', kind: '公网地址' },
      }
      const key =
        kindOverride ||
        (target.includes('tailscale') || target.startsWith('100.')
          ? 'tailscale'
          : (target.match(/^\d+\.\d+\.\d+\.\d+$/) &&
                target.startsWith('192.168.')) ||
              target.startsWith('10.') ||
              target.startsWith('172.')
            ? 'lan'
            : 'public')
      const picked = map[key] || map.public
      if (
        key === 'tailscale' &&
        ((globalThis as unknown as { __mockTailscaleBackend?: string })
          .__mockTailscaleBackend || 'Running') !== 'Running'
      ) {
        const st = (
          globalThis as unknown as { __mockTailscaleBackend?: string }
        ).__mockTailscaleBackend
        return {
          ...base,
          error: `Tailscale 未连接（当前状态 ${st}），请先开启 Tailscale 后重试`,
        } as R
      }
      return {
        ...base,
        address_kind: picked.kind,
        bind_host: picked.ip,
        access_host: picked.ip,
      } as R
    }
    case 'start_instance': {
      const [id, profile] = [str('id'), str('profile')]
      if (isOn(db.running[id])) fail('实例已在运行')
      const inst = byId(db.instances, id, '实例不存在')
      inst.last_profile = profile
      const st = (db.running[id] = mkSt(id, 'starting', { profile }))
      emit(statusSubs, saveDb(db, st))
      const rem = !hostOf(db, hid(inst)).builtin
      setTimeout(() => {
        const cur = loadDb()
        if (cur.running[id]?.state !== 'starting') return
        const mode = normLa(inst.launch_address_mode, !rem)
        const directIp =
          mode === 'lan' || mode === 'public'
            ? mode === 'public'
              ? (mockLocalPublicIp() ?? mockLocalLanIp())
              : mockLocalLanIp()
            : mode === 'direct'
              ? ((globalThis as unknown as { __mockSshDirectIp?: string })
                  .__mockSshDirectIp ?? '100.101.102.103')
              : null
        const portLabel = rem ? 3080 : 3088
        const url = directIp
          ? `http://${directIp}:${portLabel}/?token=demo-token-launch-address`
          : rem
            ? 'http://127.0.0.1:41080/?token=demo-token-remote-instance'
            : `http://127.0.0.1:${30000 + Math.floor(Math.random() * 20000)}/?token=demo-token-launch-address`
        const remote_url = directIp
          ? `http://${directIp}:${portLabel}/?token=demo-token-remote-instance`
          : rem
            ? 'http://127.0.0.1:3080/?token=demo-token-remote-instance'
            : null
        const next = (cur.running[id] = mkSt(id, 'running', {
          url,
          remote_url,
          profile,
        }))
        emit(statusSubs, saveDb(cur, next))
      }, 1500)
      return undefined as R
    }
    case 'stop_instance':
    case 'restart_instance': {
      const id = str('id')
      const prev = db.running[id]
      if (cmd === 'restart_instance' && !prev) fail('实例未在运行')
      delete db.running[id]
      saveDb(db)
      emit(statusSubs, mkSt(id, 'stopped', { exit_code: 0 }))
      return cmd === 'restart_instance'
        ? mockCall('start_instance', { id, profile: prev!.profile })
        : (undefined as R)
    }
    case 'refresh_instance_status': {
      const id = str('id')
      const inst = db.instances.find((i) => i.id === id)
      const h = hostOf(db, inst ? hid(inst) : LOCAL)
      const next = isDown(h.id)
        ? unreach(id, inst)
        : (db.running[id] ?? mkSt(id, 'stopped'))
      return (emit(statusSubs, next), undefined as R)
    }
    case 'get_instance_address':
    case 'open_instance_window': {
      const url = db.running[str('id')]?.url ?? fail('实例未在运行或尚未就绪')
      return (cmd === 'get_instance_address' ? url : openWin(url)) as R
    }
    case 'open_external':
      return openWin(str('url')) as R
    case 'open_launcher_directory':
    case 'open_launcher_log':
    case 'open_instance_log':
      fail('仅桌面支持')
    case 'open_instance_directory':
    case 'instance_remote_location': {
      if (typeof a?.instanceId !== 'string') fail('缺少有效的 instanceId 参数')
      const inst = byId(db.instances, a.instanceId, '实例不存在')
      const hm = db.homes.find((x) => x.id === inst.home_id)
      const h = hostOf(db, hm ? hid(hm) : LOCAL)
      if (cmd === 'open_instance_directory') {
        if (!hm) fail('DSH_HOME 不存在')
        return (checkLocal(h), LDIR as R)
      }
      if (h.builtin) fail('本机实例的目录就在这台 Mac 上，用「打开目录」')
      const path = String(hm?.path ?? '')
      const command = directoryCommand(h.ssh_target, path)
      return {
        host_id: h.id,
        host_name: h.display_name,
        ssh_target: h.ssh_target,
        path,
        command,
      } as R
    }
    case 'host_directory_command': {
      const h = hostArg()
      if (h.builtin) fail('本机没有可复制的远程命令')
      const target =
        h.ssh_target.trim() || fail(`「${h.display_name}」还没有 ssh 目标`)
      return directoryCommand(target, str('path')) as R
    }
    case 'open_home_directory': {
      const hm = db.homes.find((x) => x.id === str('homeId'))
      return (checkLocal(hostOf(db, hm ? hid(hm) : LOCAL)), LDIR as R)
    }
    case 'get_launcher_directory':
      return LDIR as R
    case 'peek_window_action':
      return null as R
    case 'acknowledge_window_action':
    case 'open_full_disk_access_settings':
    case 'show_full_disk_access_drag_panel':
    case 'close_full_disk_access_drag_panel':
    case 'reveal_app_bundle':
    case 'restart_launcher_update':
      return undefined as R
    case 'open_instance_terminal':
      return `DSH ${String(argOf(a, cmd, 'instanceId') ?? '')}` as R
    case 'list_instance_status': {
      const rows = Object.values(db.running)
      for (const i of db.instances)
        if (!rows.some((r) => r.id === i.id) && isDown(hid(i)))
          rows.push(unreach(i.id, i))
      return rows as R
    }
    case 'check_instance_health':
      return {
        instance_id: str('instance_id'),
        profile: str('profile'),
        findings: [],
      } as R
    case 'full_disk_access_status': {
      const st = localStorage.getItem(FDA_KEY)
      const error = st === 'unknown' ? '浏览器预览：读不到受保护的目录' : null
      return {
        supported: true,
        granted: st === 'granted',
        app_path: '/Applications/dsh-launcher.app',
        error,
      } as R
    }
    case 'get_settings':
      return { ...db.settings, proxy_status: proxyStatus(db.settings) } as R
    case 'update_settings': {
      const next = { ...db.settings, ...(a?.settings as Partial<Saved>) }
      if (next.proxy_url !== db.settings.proxy_url)
        next.proxy_url = next.proxy_url.trim()
      const proxy_status = proxyStatus(next)
      const ch =
        next.proxy_enabled !== db.settings.proxy_enabled ||
        next.proxy_url !== db.settings.proxy_url ||
        next.proxy_port !== db.settings.proxy_port
      if (proxy_status.state === 'invalid' && ch) fail(proxy_status.message)
      db.settings = next
      return saveDb(db, { ...next, proxy_status }) as R
    }
    case 'check_launcher_update':
      return { ...D.upd, published_at: new Date().toISOString() } as R
    case 'list_plugins': {
      const [homeId, prof] = [str('home_id'), str('profile') || 'web']
      const iid = liveId(
        db,
        homeId,
        prof,
        a?.instance_id as string | null | undefined,
      )
      return viewOf(db, homeId, prof, iid) as R
    }
    case 'set_bundle_enabled':
    case 'remove_bundle': {
      const inp = a?.input as T.SetBundleEnabledInput
      const down = downHome(db, inp.homeId)
      if (down) fail(downMsg(down))
      const iid =
        liveId(db, inp.homeId, inp.profile, inp.instanceId) ??
        fail('实例未在运行，请先启动实例')
      const view = viewOf(db, inp.homeId, inp.profile, iid)
      const stage = cmd === 'remove_bundle' ? 'remove' : 'enable'
      const idx = view.bundles.findIndex((x) => x.name === inp.name)
      if (
        idx < 0 ||
        (stage === 'enable' && view.bundles[idx].availability === 'missing')
      )
        return refusal(stage, inp.name, 'unknown-plugin') as R
      if (stage === 'remove') {
        if (!view.bundles[idx].removable)
          return refusal(stage, inp.name, 'not-removable') as R
        view.bundles.splice(idx, 1)
      } else view.bundles[idx].enabled = inp.enabled
      return outMsg(true, stage, inp.name, { instanceId: iid }) as R
    }
    default:
      fail(`mock: unknown command ${cmd}`)
  }
}

const sub = <V>(set: Set<Listener<V>>, cb: Listener<V>) => (
  set.add(cb),
  () => void set.delete(cb)
)
export const subscribeMockInstanceStatus = (cb: Listener<St>) =>
  sub(statusSubs, cb)
export const subscribeMockTaskProgress = (cb: Listener<T.TaskProgress>) =>
  sub(progSubs, cb)
export const subscribeMockTaskLog = (cb: Listener<T.TaskLog>) =>
  sub(logSubs, cb)
