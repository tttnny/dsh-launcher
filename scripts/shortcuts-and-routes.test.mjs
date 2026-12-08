import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import ts from 'typescript'

const { equal: eq, deepEqual: deq } = assert
const mod = (p) => {
  const src = readFileSync(new URL(`../${p}`, import.meta.url), 'utf8')
  const { outputText: o } = ts.transpileModule(src, {
    compilerOptions: { module: ts.ModuleKind.ESNext },
  })
  return import(
    `data:text/javascript;base64,${Buffer.from(o).toString('base64')}`
  )
}

test('resolveMenuRoute maps current destinations and rejects legacy routes', async () => {
  const { resolveMenuRoute: go } = await mod('src/shortcuts.ts')
  const ps =
    '/|instances instances|instances /instances/abc|instances install|install data|data machines|machines settings|settings'
  const ok = [
    ...ps.split(' ').map((s) => s.split('|')),
    [{ route: 'machines' }, 'machines'],
    [{ name: '/install' }, 'install'],
  ]
  const old =
    '/home /versions /tasks /library?tab=versions /homes /profiles /library /library?tab=homes /hosts unknown-route'
  for (const [i, e] of ok) eq(go(i), e, JSON.stringify(i))
  for (const i of [...old.split(' '), 123]) eq(go(i), null, String(i))
})

test('handleAppKeydown dispatches shortcuts and respects Escape in editable fields', async () => {
  const { handleAppKeydown: on } = await mod('src/shortcuts.ts')
  const calls = []
  const act = {
    go: (r) => calls.push(`go:${r}`),
    refresh: () => calls.push('refresh'),
    back: () => calls.push('back'),
  }
  class El {
    constructor(tagName, isContentEditable = false) {
      Object.assign(this, { tagName, isContentEditable, blurred: false })
    }
    blur() {
      this.blurred = true
    }
  }
  const prev = globalThis.HTMLElement
  globalThis.HTMLElement = El
  try {
    const base = JSON.parse(
      '{"defaultPrevented":false,"isComposing":false,"keyCode":0,"metaKey":true,"ctrlKey":false,"altKey":false,"shiftKey":false,"target":null}',
    )
    const ev = (o) => ({ ...base, ...o })
    const ks =
      '1|go:instances 2|go:install 3|go:data 4|go:machines ,|go:settings r|refresh R|refresh'
    for (const [key, exp] of ks.split(' ').map((s) => s.split('|'))) {
      calls.length = 0
      eq(on(ev({ key }), act), true, key)
      deq(calls, [exp], key)
    }
    calls.length = 0
    eq(on(ev({ key: '1', shiftKey: true }), act), false)
    deq(calls, [])
    const inp = new El('INPUT')
    const esc = (target) =>
      on(ev({ key: 'Escape', metaKey: false, target }), act)
    eq(esc(inp), true)
    eq(inp.blurred, true)
    deq(calls, [])
    eq(esc(new El('DIV')), true)
    deq(calls, ['back'])
  } finally {
    prev === undefined
      ? delete globalThis.HTMLElement
      : (globalThis.HTMLElement = prev)
  }
})
