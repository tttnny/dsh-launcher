import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from 'node:fs'
import { join, resolve } from 'node:path'
import prepare from '../src-tauri/src/cua-animator.cjs'

for (const parent of ['dsh-web-app', 'dsh-cua-bundle']) {
  test(`${parent} 仅在支持的平台为当前版本补建一次动画`, (t) => {
    checkAnimator(t, parent)
  })
}

function checkAnimator(t, parent) {
  mkdirSync('tmp', { recursive: true })
  const root = mkdtempSync(resolve('tmp/cua-test-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const check = (platform, run, version = '1') =>
    prepare(root, version, platform, 'arm64', run)
  const skip = () => assert.fail('应跳过构建')
  let dir = root
  for (const name of ['dsh', parent, 'dsh-cua-animations']) {
    dir = join(dir, 'node_modules', '@deepseek-ai', name)
    mkdirSync(dir, { recursive: true })
    writeFileSync(
      join(dir, 'package.json'),
      JSON.stringify({ name: '@deepseek-ai/' + name, version: '1' }),
    )
    check('darwin', skip)
  }
  const native = join(dir, 'native')
  mkdirSync(native)
  writeFileSync(join(native, 'build.mjs'), '')
  check('linux', skip)
  check('darwin', skip, '2')
  check('darwin', (_, args) => {
    assert.deepEqual(args, ['--check-toolchain'])
    return 2
  })
  assert.throws(
    () => check('darwin', (_, args) => (args.length ? 0 : 1)),
    /未能生成/,
  )
  assert.throws(() => check('darwin', () => 0), /未能生成/)
  for (const platform of ['darwin', 'win32']) {
    const calls = []
    check(platform, (file, args) => {
      assert.equal(file, join(native, 'build.mjs'))
      calls.push(args)
      if (!args.length) {
        const out = join(native, 'bin', platform + '-arm64')
        mkdirSync(out, { recursive: true })
        writeFileSync(
          join(out, 'dsh-cua-animator' + (platform === 'win32' ? '.exe' : '')),
          'ok',
        )
      }
      return 0
    })
    assert.deepEqual(calls, [['--check-toolchain'], []])
    check(platform, skip)
  }
}
