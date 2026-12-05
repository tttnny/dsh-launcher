import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const root = fileURLToPath(new URL('..', import.meta.url))
const read = (rel) => readFileSync(join(root, rel), 'utf8')

function walkFiles(dir, extensions, out = []) {
  for (const entry of readdirSync(join(root, dir), { withFileTypes: true })) {
    const rel = join(dir, entry.name)
    if (entry.isDirectory()) {
      walkFiles(rel, extensions, out)
    } else if (extensions.some((ext) => entry.name.endsWith(ext))) {
      out.push(rel)
    }
  }
  return out.sort()
}

function productionRust(rel) {
  const source = read(rel)
  const testMarker = source.indexOf('#[cfg(test)]')
  return testMarker === -1 ? source : source.slice(0, testMarker)
}

test('frontend isolates Tauri IPC, events, clipboard, and dev-only preview mock', () => {
  const files = walkFiles('src', ['.ts', '.vue'])
  const allowedCore = new Set(['src/api/tauri.ts', 'src/api/index.ts'])
  const allowedEvent = new Set(['src/api/tauri.ts'])
  const allowedClipboard = new Set(['src/composables/useCopy.ts'])

  for (const file of files) {
    const content = read(file)
    if (content.includes('@tauri-apps/api/core')) {
      assert.ok(
        allowedCore.has(file),
        `${file} must call backend commands via src/api instead of importing @tauri-apps/api/core`,
      )
    }
    if (content.includes('@tauri-apps/api/event')) {
      assert.ok(
        allowedEvent.has(file),
        `${file} must subscribe to backend events via src/api/tauri.ts`,
      )
    }
    if (content.includes('navigator.clipboard')) {
      assert.ok(
        allowedClipboard.has(file),
        `${file} must use useCopy() instead of calling navigator.clipboard directly`,
      )
    }
  }

  const tauriBridge = read('src/api/tauri.ts')
  assert.match(
    tauriBridge,
    /import\.meta\.env\.DEV[\s\S]*import\('\.\/mock'\)/,
    'src/api/tauri.ts must gate mock import behind import.meta.env.DEV',
  )
})

test('macOS menu, window close-vs-quit, and tray invariants hold', () => {
  const appMenu = productionRust('src-tauri/src/app_menu.rs')
  assert.ok(
    !appMenu.includes('PredefinedMenuItem::quit'),
    'app_menu.rs must use a custom quit MenuItem calling app.exit(0), never PredefinedMenuItem::quit',
  )
  assert.ok(
    appMenu.includes('WINDOW_SUBMENU_ID') &&
      appMenu.includes('HELP_SUBMENU_ID'),
    'app_menu.rs must set WINDOW_SUBMENU_ID and HELP_SUBMENU_ID for macOS Window/Help menus',
  )

  const windows = productionRust('src-tauri/src/windows.rs')
  assert.ok(
    windows.includes('attach_close_behavior'),
    'windows.rs must attach close behavior to recreated main windows',
  )

  const tray = productionRust('src-tauri/src/tray.rs')
  assert.match(
    tray,
    /MENU_RESTART[\s\S]{0,160}None::<&str>/,
    'tray.rs must not bind a keyboard accelerator to MENU_RESTART',
  )
})

test('plugin state, remote protocol, and DSH invocation boundaries stay centralized', () => {
  const plugins = productionRust('src-tauri/src/plugins.rs')
  assert.ok(
    !plugins.includes('cordis.patch.yml'),
    'plugins.rs must never read or write cordis.patch.yml directly',
  )
  assert.ok(
    !plugins.includes('Command::new'),
    'plugins.rs must talk to running DSH over HTTP, never shell out to dsh CLI',
  )

  const native = productionRust('src-tauri/src/native.rs')
  assert.ok(
    native.includes('.no_proxy()'),
    'native.rs loopback HTTP client must bypass user proxy via .no_proxy()',
  )
  assert.ok(
    native.includes('Policy::none()'),
    'native.rs must disable automatic redirect following so 303 Set-Cookie is captured',
  )

  const rustFiles = walkFiles('src-tauri/src', ['.rs'])
  const allowedRemoteCall = new Set([
    'src-tauri/src/remote.rs',
    'src-tauri/src/ssh.rs',
  ])
  for (const file of rustFiles) {
    if (allowedRemoteCall.has(file)) continue
    const prod = productionRust(file)
    assert.ok(
      !prod.includes('RemoteCall::new') && !prod.includes('RemoteCall::within'),
      `${file} must construct remote scripts inside src-tauri/src/remote.rs`,
    )
  }

  const launch = productionRust('src-tauri/src/launch.rs')
  const instanceFlagsBlock = launch.match(
    /pub fn instance_flags[\s\S]*?\n\}/,
  )?.[0]
  assert.ok(instanceFlagsBlock, 'launch.rs must define instance_flags')
  assert.ok(
    !instanceFlagsBlock.includes('"--host"'),
    'instance_flags must never pass --host',
  )
})

test('verify.sh is the single verification gate and all shell scripts parse cleanly', () => {
  const ci = read('.github/workflows/ci.yml')
  assert.ok(ci.includes('pnpm verify'), 'CI must invoke pnpm verify')
  assert.ok(
    !ci.includes('cargo test') && !ci.includes('cargo clippy'),
    'CI must delegate checks to pnpm verify instead of duplicating steps',
  )

  const releaseScript = read('scripts/build-release-dmg.sh')
  assert.ok(
    releaseScript.includes('pnpm verify'),
    'build-release-dmg.sh must invoke pnpm verify',
  )

  const verifyScript = read('scripts/verify.sh')
  assert.ok(
    verifyScript.includes('SUITES=(scripts/*.test.mjs)'),
    'verify.sh must discover scripts/*.test.mjs by wildcard',
  )

  const shellScripts = walkFiles('scripts', ['.sh'])
  assert.ok(shellScripts.length >= 3)
  for (const script of shellScripts) {
    const parsed = spawnSync('bash', ['-n', join(root, script)], {
      encoding: 'utf8',
    })
    assert.equal(parsed.status, 0, `${script}: ${parsed.stderr}`)
    const content = read(script)
    assert.ok(
      !/Developer ID Application:\s+[^"$\\]+/.test(content),
      `${script} must not hardcode a signing identity`,
    )
  }

  const tauriConf = read('src-tauri/tauri.conf.json')
  assert.ok(
    !/Apple Development:|Developer ID Application:/.test(tauriConf),
    'tauri.conf.json must not hardcode a personal signing identity',
  )
})
