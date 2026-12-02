import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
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

test('toolchain and file-opening calls send the keys declared by Rust', () => {
  const relevant = [
    'get_runtime_status',
    'set_toolchain_override',
    'open_launcher_directory',
    'open_launcher_log',
    'open_instance_log',
    'open_instance_directory',
  ]
  for (const name of relevant) {
    const [, module] = registered.find((entry) => entry[2] === name)
    const signature = rustModules
      .get(module)
      .match(
        new RegExp(
          `(#\\[tauri::command[^\\]]*\\])\\s*pub (?:async )?fn ${name}\\(([^)]*)\\)`,
        ),
      )
    assert.ok(signature, `Missing Rust signature for ${name}`)
    const [, attribute, params] = signature
    const rustKeys = [...params.matchAll(/(\w+):\s*(\w+(?:::\w+)?)/g)]
      .filter(([, , type]) => type !== 'State' && type !== 'tauri::AppHandle')
      .map(([, key]) =>
        attribute.includes('"snake_case"')
          ? key
          : key.replace(/_([a-z])/g, (_, letter) => letter.toUpperCase()),
      )
    for (const { args } of calls.filter((call) => call.name === name)) {
      if (args) assert.ok(ts.isObjectLiteralExpression(args), name)
      const frontendKeys =
        args?.properties.map((property) => property.name.getText()) ?? []
      assert.deepEqual(frontendKeys.sort(), rustKeys.sort(), name)
    }
  }
})
