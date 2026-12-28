import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const root = fileURLToPath(new URL('..', import.meta.url))
const read = (p) => readFileSync(join(root, p), 'utf8')
const walk = (d, exts, out = []) => {
  for (const e of readdirSync(join(root, d), { withFileTypes: true })) {
    const p = join(d, e.name)
    e.isDirectory()
      ? walk(p, exts, out)
      : exts.some((x) => e.name.endsWith(x)) && out.push(p)
  }
  return out.sort()
}
const prod = (p) => read(p).split('#[cfg(test)]')[0]

test('frontend isolates Tauri IPC, events, clipboard, and dev-only preview mock', () => {
  const rules = [
    ['@tauri-apps/api/core', new Set(['src/api/tauri.ts', 'src/api/index.ts'])],
    ['@tauri-apps/api/event', new Set(['src/api/tauri.ts'])],
    ['navigator.clipboard', new Set(['src/composables/useCopy.ts'])],
  ]
  for (const f of walk('src', ['.ts', '.vue'])) {
    const c = read(f)
    for (const [tok, ok] of rules)
      if (c.includes(tok)) assert.ok(ok.has(f), `${f}: ${tok}`)
  }
  const t = read('src/api/tauri.ts')
  assert.match(t, /import\.meta\.env\.DEV[\s\S]*import\('\.\/mock'\)/)
})

test('macOS menu, window close-vs-quit, and tray invariants hold', () => {
  const m = prod('src-tauri/src/app_menu.rs')
  assert.ok(!m.includes('PredefinedMenuItem::quit'))
  assert.ok(m.includes('WINDOW_SUBMENU_ID') && m.includes('HELP_SUBMENU_ID'))
  assert.ok(prod('src-tauri/src/windows.rs').includes('attach_close_behavior'))
  assert.match(
    prod('src-tauri/src/tray.rs'),
    /MENU_RESTART[\s\S]{0,160}None::<&str>/,
  )
})

test('plugin state, remote protocol, and DSH invocation boundaries stay centralized', () => {
  const plg = prod('src-tauri/src/plugins.rs')
  assert.ok(!plg.includes('cordis.patch.yml') && !plg.includes('Command::new'))
  const nat = prod('src-tauri/src/native.rs')
  assert.ok(nat.includes('.no_proxy()') && nat.includes('Policy::none()'))
  const allow = new Set(['src-tauri/src/remote.rs', 'src-tauri/src/ssh.rs'])
  for (const f of walk('src-tauri/src', ['.rs'])) {
    if (allow.has(f)) continue
    const full = read(f)
    assert.ok(
      !full.includes('RemoteCall::new') && !full.includes('RemoteCall::within'),
      f,
    )
    if (f !== 'src-tauri/src/launch.rs') {
      const p = prod(f)
      assert.ok(
        !p.includes('"--public-url"') && !p.includes('"--trusted-host"'),
        f,
      )
    }
  }
  const launch = prod('src-tauri/src/launch.rs')
  const blk = launch.match(/pub fn instance_flags[\s\S]*?\n\}/)?.[0] ?? ''
  for (const flag of [
    '"--host"',
    '"--public-url"',
    '"--trusted-host"',
    '"--patch"',
  ])
    assert.ok(blk.includes(flag), 'instance_flags: ' + flag)
  assert.ok(launch.includes('pub fn address_overlay_yaml'))
})

test('verify.sh is the single verification gate and all shell scripts parse cleanly', () => {
  const ci = read('.github/workflows/ci.yml')
  assert.ok(
    ci.includes('pnpm verify') &&
      !ci.includes('cargo test') &&
      !ci.includes('cargo clippy'),
  )
  assert.ok(read('scripts/build-release-dmg.sh').includes('pnpm verify'))
  assert.ok(read('scripts/verify.sh').includes('SUITES=(scripts/*.test.mjs)'))
  const shs = walk('scripts', ['.sh'])
  assert.ok(shs.length >= 3)
  for (const s of shs) {
    const r = spawnSync('bash', ['-n', join(root, s)], { encoding: 'utf8' })
    assert.equal(r.status, 0, `${s}: ${r.stderr}`)
    assert.ok(!/Developer ID Application:\s+[^"$\\]+/.test(read(s)), s)
  }
  assert.ok(
    !/Apple Development:|Developer ID Application:/.test(
      read('src-tauri/tauri.conf.json'),
    ),
  )
})
