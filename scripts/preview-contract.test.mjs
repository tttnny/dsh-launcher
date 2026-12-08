import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import * as fs from 'node:fs'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import ts from 'typescript'

const { ok, equal: eq, deepEqual: deq, match, throws, rejects } = assert
const read = (p) => fs.readFileSync(new URL(`../${p}`, import.meta.url), 'utf8')
const parse = (p) =>
  ts.createSourceFile(p, read(p), ts.ScriptTarget.Latest, true)
const walk = (n, p, o = []) => (
  p(n) && o.push(n),
  ts.forEachChild(n, (c) => void walk(c, p, o)),
  o
)
const reg = read('src-tauri/src/lib.rs').match(
  /tauri::generate_handler!\[([^\]]+)\]/,
)?.[1]
ok(reg)
const registered = [...reg.matchAll(/(\w+)::(\w+)\s*,/g)]
const cmds = registered.map(([, , n]) => n).sort()
const mods = new Map(
  [...new Set(registered.map(([, m]) => m))].map((m) => [
    m,
    read(`src-tauri/src/${m}.rs`),
  ]),
)
const [fe, pv] = [parse('src/api/index.ts'), parse('src/api/mock.ts')]
const calls = walk(
  fe,
  (n) => ts.isCallExpression(n) && n.expression.getText() === 'call',
).map(
  (n) => (
    ok(ts.isStringLiteral(n.arguments[0])),
    { name: n.arguments[0].text, args: n.arguments[1] }
  ),
)
const INJ = ['State', 'AppHandle', 'tauri::AppHandle', 'tauri::WebviewWindow']
const paramsOf = (src, name) => {
  const re = new RegExp(
    `(#\\[tauri::command[^\\]]*\\])\\s*pub(?:\\([^)]*\\))?\\s+(?:async\\s+)?fn\\s+${name}\\s*\\(([^)]*)\\)`,
  )
  const m = src.match(re)
  ok(m, name)
  const params = [...m[2].matchAll(/(\w+)\s*:\s*([^,\n]+)/g)]
    .filter(([, , t]) => !INJ.some((p) => t.trim().startsWith(p)))
    .map(([, key, t]) => ({ key, opt: t.trim().startsWith('Option<') }))
  return { snake: m[1].includes('"snake_case"'), params }
}

test('desktop registration, frontend API and browser preview agree on commands', () => {
  deq([...new Set(calls.map((c) => c.name))].sort(), cmds)
  const [sw] = walk(
    pv,
    (n) => ts.isSwitchStatement(n) && n.expression.getText() === 'cmd',
  )
  ok(sw)
  const cs = sw.caseBlock.clauses
    .filter(ts.isCaseClause)
    .map((c) => c.expression.text)
  deq(
    cs.sort(),
    cmds.filter((n) => n !== 'download_launcher_update'),
  )
})
test('browser preview follows desktop command casing rules', () => {
  const re =
    /#\[tauri::command\(rename_all = "snake_case"\)\]\s*pub (?:async )?fn (\w+)/g
  const snake = [...mods.values()]
    .flatMap((s) => [...s.matchAll(re)].map(([, n]) => n))
    .filter((n) => cmds.includes(n))
  const [v] = walk(
    pv,
    (n) =>
      ts.isVariableDeclaration(n) && n.name.getText() === 'SNAKE_CASE_COMMANDS',
  )
  deq(
    v.initializer.arguments[0].elements.map((n) => n.text).sort(),
    snake.sort(),
  )
})
test('every frontend API call sends the parameter keys declared by Rust', () => {
  for (const [, m, name] of registered) {
    const { snake, params } = paramsOf(mods.get(m), name)
    const mapped = params.map(({ key, opt }) => ({
      key: snake ? key : key.replace(/_([a-z])/g, (_, l) => l.toUpperCase()),
      opt,
    }))
    const [all, req] = [
      mapped.map((p) => p.key),
      mapped.filter((p) => !p.opt).map((p) => p.key),
    ]
    const hits = calls.filter((c) => c.name === name)
    ok(hits.length > 0, name)
    for (const { args } of hits) {
      if (args) ok(ts.isObjectLiteralExpression(args), name)
      const ks = args?.properties.map((p) => p.name.getText()) ?? []
      deq(
        ks.filter((k) => !all.includes(k)),
        [],
        `${name}: unknown`,
      )
      deq(
        req.filter((k) => !ks.includes(k)),
        [],
        `${name}: missing`,
      )
    }
  }
})
test('launcher update commands never accept URL, hash, or path parameters from the UI', () => {
  const u = read('src-tauri/src/update.rs')
  const exp = [
    ['download_launcher_update', ['on_progress', 'version']],
    ['restart_launcher_update', []],
  ]
  for (const [n, w] of exp)
    deq(
      paramsOf(u, n)
        .params.map((p) => p.key)
        .sort(),
      w,
      n,
    )
})

const srcMod = (p, deps = {}) => {
  const { outputText: o } = ts.transpileModule(read(p), {
    compilerOptions: { module: ts.ModuleKind.ESNext },
  })
  const s = Object.entries(deps).reduce(
    (a, [k, u]) => a.replace(`from '${k}'`, `from '${u}'`),
    o,
  )
  return `data:text/javascript;base64,${Buffer.from(s).toString('base64')}`
}
const sshM = srcMod('src/sshTarget.ts')
const remM = srcMod('src/remoteCommand.ts', { './sshTarget': sshM })

test('the preview directory command lists paths with spaces and quotes', async (t) => {
  const { directoryCommand } = await import(remM)
  const tmp = fileURLToPath(new URL('../tmp/', import.meta.url))
  fs.mkdirSync(tmp, { recursive: true })
  const home = fs.mkdtempSync(join(tmp, 'preview-directory-'))
  t.after(() => fs.rmSync(home, { recursive: true, force: true }))
  const nm = `O'Brien "draft notes"`
  const dir = join(home, nm)
  for (const d of [dir, join(home, '-draft')]) fs.mkdirSync(d)
  for (const f of [
    join(dir, 'draft.txt'),
    join(home, 'home.txt'),
    join(home, '-draft', 'relative.txt'),
  ])
    fs.writeFileSync(f, '')
  const cases = [
    [dir, 'draft.txt'],
    [`~/${nm}`, 'draft.txt'],
    ['~', 'home.txt'],
    ['-draft', 'relative.txt'],
  ]
  for (const [p, f] of cases) {
    const sc = `ssh() { [ "$#" -eq 2 ] && [ "$1" = lab ] && /bin/sh -c "$2"; }\n${directoryCommand('lab', p)}`
    const r = spawnSync('/bin/sh', ['-c', sc], {
      cwd: home,
      env: { ...process.env, HOME: home },
      encoding: 'utf8',
    })
    eq(r.status, 0, `${p}\n${r.stderr}`)
    ok(r.stdout.includes(f), `${p}\n${r.stdout}`)
  }
  match(
    directoryCommand('dev@[2001:db8::1] -p 2222', '~'),
    /^ssh dev@2001:db8::1 -p 2222 /,
  )
  throws(() => directoryCommand('fixture.invalid -S none', '~'), /SSH 目标/)
})
test('preview host commands validate the same SSH targets as the host form', async (t) => {
  const st = new Map()
  const prev = Object.getOwnPropertyDescriptor(globalThis, 'localStorage')
  const ls = {
    getItem: (k) => st.get(k) ?? null,
    setItem: (k, v) => st.set(k, v),
  }
  Object.defineProperty(globalThis, 'localStorage', {
    configurable: true,
    value: ls,
  })
  t.after(() =>
    prev
      ? Object.defineProperty(globalThis, 'localStorage', prev)
      : delete globalThis.localStorage,
  )
  const deps = {
    './types': srcMod('src/api/types.ts'),
    '../remoteCommand': remM,
    '../sshTarget': sshM,
  }
  const { mockCall } = await import(srcMod('src/api/mock.ts', deps))
  const inp = (ssh_target) => ({ display_name: 'Fixture', ssh_target })
  const bad = (c, a) => rejects(mockCall(c, a), /SSH 目标.*-p 2222/)
  await bad('create_host', { input: inp('fixture.invalid -S none') })
  const created = await mockCall('create_host', { input: inp('fixture-alias') })
  eq(created.ssh_target, 'fixture-alias')
  const { id } = created
  const badIn = inp('fixture.invalid -o ControlMaster=no')
  await bad('update_host', { id, input: badIn })
  const good =
    'dev@fixture.invalid|dev@fixture.invalid -p 2222|-p 2222 dev@fixture.invalid|dev@fixture.invalid -p2222|-p2222 dev@fixture.invalid|dev@[2001:db8::1] -p 2222'
  for (const t2 of good.split('|'))
    eq((await mockCall('update_host', { id, input: inp(t2) })).ssh_target, t2)
})
