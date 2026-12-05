import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import ts from 'typescript'

function importTs(rel) {
  const source = readFileSync(new URL(`../${rel}`, import.meta.url), 'utf8')
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.ESNext },
  })
  return import(
    `data:text/javascript;base64,${Buffer.from(outputText).toString('base64')}`
  )
}

test('resolveMenuRoute maps five destinations and legacy routes', async () => {
  const { resolveMenuRoute } = await importTs('src/shortcuts.ts')
  const cases = [
    ['/', 'instances'],
    ['instances', 'instances'],
    ['/home', 'instances'],
    ['/instances/abc', 'instances'],
    ['install', 'install'],
    ['/versions', 'install'],
    ['/tasks', 'install'],
    ['/library?tab=versions', 'install'],
    ['data', 'data'],
    ['/homes', 'data'],
    ['/profiles', 'data'],
    ['/library', 'data'],
    ['/library?tab=homes', 'data'],
    ['machines', 'machines'],
    ['/hosts', 'machines'],
    ['settings', 'settings'],
    [{ route: 'machines' }, 'machines'],
    [{ name: '/install' }, 'install'],
    ['unknown-route', null],
    [123, null],
  ]
  for (const [input, expected] of cases) {
    assert.equal(resolveMenuRoute(input), expected, JSON.stringify(input))
  }
})

test('handleAppKeydown dispatches shortcuts and respects Escape in editable fields', async () => {
  const { handleAppKeydown } = await importTs('src/shortcuts.ts')
  const calls = []
  const actions = {
    go: (route) => calls.push(`go:${route}`),
    refresh: () => calls.push('refresh'),
    back: () => calls.push('back'),
  }

  class FakeHTMLElement {
    constructor(tagName, isContentEditable = false) {
      this.tagName = tagName
      this.isContentEditable = isContentEditable
      this.blurred = false
    }
    blur() {
      this.blurred = true
    }
  }
  const previousHTMLElement = globalThis.HTMLElement
  globalThis.HTMLElement = FakeHTMLElement
  try {
    const keyEvent = (overrides) => ({
      defaultPrevented: false,
      isComposing: false,
      keyCode: 0,
      metaKey: true,
      ctrlKey: false,
      altKey: false,
      shiftKey: false,
      target: null,
      ...overrides,
    })

    for (const [key, expected] of [
      ['1', 'go:instances'],
      ['2', 'go:install'],
      ['3', 'go:data'],
      ['4', 'go:machines'],
      [',', 'go:settings'],
      ['r', 'refresh'],
      ['R', 'refresh'],
    ]) {
      calls.length = 0
      assert.equal(handleAppKeydown(keyEvent({ key }), actions), true, key)
      assert.deepEqual(calls, [expected], key)
    }

    calls.length = 0
    assert.equal(
      handleAppKeydown(keyEvent({ key: '1', shiftKey: true }), actions),
      false,
    )
    assert.deepEqual(calls, [])

    const input = new FakeHTMLElement('INPUT')
    calls.length = 0
    assert.equal(
      handleAppKeydown(
        keyEvent({ key: 'Escape', metaKey: false, target: input }),
        actions,
      ),
      true,
    )
    assert.equal(input.blurred, true)
    assert.deepEqual(calls, [])

    const div = new FakeHTMLElement('DIV')
    calls.length = 0
    assert.equal(
      handleAppKeydown(
        keyEvent({ key: 'Escape', metaKey: false, target: div }),
        actions,
      ),
      true,
    )
    assert.deepEqual(calls, ['back'])
  } finally {
    if (previousHTMLElement === undefined) delete globalThis.HTMLElement
    else globalThis.HTMLElement = previousHTMLElement
  }
})
