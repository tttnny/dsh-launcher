import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import ts from 'typescript'

const read = (path) =>
  readFileSync(new URL(`../${path}`, import.meta.url), 'utf8')
const parse = (path) =>
  ts.createSourceFile(path, read(path), ts.ScriptTarget.Latest, true)

function findNodes(node, predicate) {
  const matches = []
  function visit(child) {
    if (predicate(child)) matches.push(child)
    ts.forEachChild(child, visit)
  }
  visit(node)
  return matches
}

const rust = read('src-tauri/src/lib.rs')
const registration = rust.match(/tauri::generate_handler!\[([^\]]+)\]/)?.[1]
assert.ok(registration, 'Tauri command registration must be present')
const registered = [...registration.matchAll(/(\w+)::(\w+)\s*,/g)]
const commandNames = registered.map(([, , name]) => name).sort()
const modules = [...new Set(registered.map(([, module]) => module))]
const rustModules = new Map(
  modules.map((module) => [module, read(`src-tauri/src/${module}.rs`)]),
)
const frontend = parse('src/api/index.ts')
const preview = parse('src/api/mock.ts')
const calls = findNodes(
  frontend,
  (node) => ts.isCallExpression(node) && node.expression.getText() === 'call',
).map((node) => {
  assert.ok(ts.isStringLiteral(node.arguments[0]), 'Use a literal command name')
  return { name: node.arguments[0].text, args: node.arguments[1] }
})

test('desktop registration, frontend API and browser preview agree on commands', () => {
  assert.deepEqual(
    [...new Set(calls.map(({ name }) => name))].sort(),
    commandNames,
  )
  const [dispatch] = findNodes(
    preview,
    (node) => ts.isSwitchStatement(node) && node.expression.getText() === 'cmd',
  )
  assert.ok(dispatch, 'Browser preview command dispatch must be present')
  const previewCommands = dispatch.caseBlock.clauses
    .filter(ts.isCaseClause)
    .map((clause) => clause.expression.text)

  const frontendOnlyPreview = 'download_launcher_update'
  assert.deepEqual(
    previewCommands.sort(),
    commandNames.filter((name) => name !== frontendOnlyPreview),
  )
})

test('browser preview follows desktop command casing rules', () => {
  const desktopSnakeCase = [...rustModules.values()]
    .flatMap((source) =>
      [
        ...source.matchAll(
          /#\[tauri::command\(rename_all = "snake_case"\)\]\s*pub (?:async )?fn (\w+)/g,
        ),
      ].map(([, name]) => name),
    )
    .filter((name) => commandNames.includes(name))
  const [casing] = findNodes(
    preview,
    (node) =>
      ts.isVariableDeclaration(node) &&
      node.name.getText() === 'SNAKE_CASE_COMMANDS',
  )
  const [commands] = casing.initializer.arguments
  assert.deepEqual(
    commands.elements.map((node) => node.text).sort(),
    desktopSnakeCase.sort(),
  )
})

test('every frontend API call sends the parameter keys declared by Rust', () => {
  const serverInjected = [
    'State',
    'AppHandle',
    'tauri::AppHandle',
    'tauri::WebviewWindow',
  ]
  for (const [, module, name] of registered) {
    const signature = rustModules
      .get(module)
      .match(
        new RegExp(
          `(#\\[tauri::command[^\\]]*\\])\\s*pub(?:\\([^)]*\\))?\\s+(?:async\\s+)?fn\\s+${name}\\s*\\(([^)]*)\\)`,
        ),
      )
    assert.ok(signature, `Missing Rust signature for ${module}::${name}`)
    const [, attribute, params] = signature
    const rustParams = [...params.matchAll(/(\w+)\s*:\s*([^,\n]+)/g)]
      .filter(
        ([, , type]) =>
          !serverInjected.some((prefix) => type.trim().startsWith(prefix)),
      )
      .map(([, key, type]) => ({
        key: attribute.includes('"snake_case"')
          ? key
          : key.replace(/_([a-z])/g, (_, letter) => letter.toUpperCase()),
        optional: type.trim().startsWith('Option<'),
      }))
    const allRustKeys = rustParams.map((param) => param.key)
    const requiredRustKeys = rustParams
      .filter((param) => !param.optional)
      .map((param) => param.key)

    const matchingCalls = calls.filter((call) => call.name === name)
    assert.ok(matchingCalls.length > 0, `Missing frontend call for ${name}`)
    for (const { args } of matchingCalls) {
      if (args) assert.ok(ts.isObjectLiteralExpression(args), name)
      const frontendKeys =
        args?.properties.map((property) => property.name.getText()) ?? []
      const unknownKeys = frontendKeys.filter(
        (key) => !allRustKeys.includes(key),
      )
      const missingKeys = requiredRustKeys.filter(
        (key) => !frontendKeys.includes(key),
      )
      assert.deepEqual(unknownKeys, [], `${name}: unknown keys`)
      assert.deepEqual(missingKeys, [], `${name}: missing required keys`)
    }
  }
})

test('launcher update commands never accept URL, hash, or path parameters from the UI', () => {
  const updateRust = read('src-tauri/src/update.rs')
  const expected = {
    download_launcher_update: ['on_progress', 'version'],
    restart_launcher_update: [],
  }
  const serverInjected = [
    'State',
    'AppHandle',
    'tauri::AppHandle',
    'tauri::WebviewWindow',
  ]
  for (const [name, allowed] of Object.entries(expected)) {
    const signature = updateRust.match(
      new RegExp(
        `#\\[tauri::command[^\\]]*\\]\\s*pub(?:\\([^)]*\\))?\\s+(?:async\\s+)?fn\\s+${name}\\s*\\(([^)]*)\\)`,
      ),
    )
    assert.ok(signature, `Missing Rust signature for ${name}`)
    const keys = [...signature[1].matchAll(/(\w+)\s*:\s*([^,\n]+)/g)]
      .filter(
        ([, , type]) =>
          !serverInjected.some((prefix) => type.trim().startsWith(prefix)),
      )
      .map(([, key]) => key)
      .sort()
    assert.deepEqual(keys, allowed, name)
  }
})

function sourceModule(path, dependencies = {}) {
  let { outputText } = ts.transpileModule(read(path), {
    compilerOptions: { module: ts.ModuleKind.ESNext },
  })
  for (const [specifier, url] of Object.entries(dependencies)) {
    outputText = outputText.replace(`from '${specifier}'`, `from '${url}'`)
  }
  return `data:text/javascript;base64,${Buffer.from(outputText).toString('base64')}`
}

const sshTargetModule = sourceModule('src/sshTarget.ts')
const remoteCommandModule = sourceModule('src/remoteCommand.ts', {
  './sshTarget': sshTargetModule,
})

test('the preview directory command lists paths with spaces and quotes', async (t) => {
  const { directoryCommand } = await import(remoteCommandModule)
  const tmp = fileURLToPath(new URL('../tmp/', import.meta.url))
  mkdirSync(tmp, { recursive: true })
  const home = mkdtempSync(join(tmp, 'preview-directory-'))
  t.after(() => rmSync(home, { recursive: true, force: true }))

  const name = `O'Brien "draft notes"`
  const folder = join(home, name)
  mkdirSync(folder)
  writeFileSync(join(folder, 'draft.txt'), '')
  writeFileSync(join(home, 'home.txt'), '')
  mkdirSync(join(home, '-draft'))
  writeFileSync(join(home, '-draft', 'relative.txt'), '')

  for (const [path, file] of [
    [folder, 'draft.txt'],
    [`~/${name}`, 'draft.txt'],
    ['~', 'home.txt'],
    ['-draft', 'relative.txt'],
  ]) {
    const command = directoryCommand('lab', path)
    const result = spawnSync(
      '/bin/sh',
      [
        '-c',
        `ssh() { [ "$#" -eq 2 ] && [ "$1" = lab ] && /bin/sh -c "$2"; }\n${command}`,
      ],
      { cwd: home, env: { ...process.env, HOME: home }, encoding: 'utf8' },
    )
    assert.equal(result.status, 0, `${path}\n${result.stderr}`)
    assert.ok(result.stdout.includes(file), `${path}\n${result.stdout}`)
  }
  const withIpv6 = directoryCommand('dev@[2001:db8::1] -p 2222', '~')
  assert.match(withIpv6, /^ssh dev@2001:db8::1 -p 2222 /)
  assert.throws(
    () => directoryCommand('fixture.invalid -S none', '~'),
    /SSH 目标/,
  )
})

test('preview host commands validate the same SSH targets as the host form', async (t) => {
  const storage = new Map()
  const originalStorage = Object.getOwnPropertyDescriptor(
    globalThis,
    'localStorage',
  )
  Object.defineProperty(globalThis, 'localStorage', {
    configurable: true,
    value: {
      getItem: (key) => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
    },
  })
  t.after(() => {
    if (originalStorage) {
      Object.defineProperty(globalThis, 'localStorage', originalStorage)
    } else {
      delete globalThis.localStorage
    }
  })
  const { mockCall } = await import(
    sourceModule('src/api/mock.ts', {
      './types': sourceModule('src/api/types.ts'),
      '../remoteCommand': remoteCommandModule,
      '../sshTarget': sshTargetModule,
    })
  )
  const input = (ssh_target) => ({ display_name: 'Fixture', ssh_target })

  await assert.rejects(
    mockCall('create_host', { input: input('fixture.invalid -S none') }),
    /SSH 目标.*-p 2222/,
  )
  const { id, ssh_target } = await mockCall('create_host', {
    input: input('fixture-alias'),
  })
  assert.equal(ssh_target, 'fixture-alias')
  await assert.rejects(
    mockCall('update_host', {
      id,
      input: input('fixture.invalid -o ControlMaster=no'),
    }),
    /SSH 目标.*-p 2222/,
  )
  for (const target of [
    'dev@fixture.invalid',
    'dev@fixture.invalid -p 2222',
    '-p 2222 dev@fixture.invalid',
    'dev@fixture.invalid -p2222',
    '-p2222 dev@fixture.invalid',
    'dev@[2001:db8::1] -p 2222',
  ]) {
    const host = await mockCall('update_host', { id, input: input(target) })
    assert.equal(host.ssh_target, target)
  }
})
