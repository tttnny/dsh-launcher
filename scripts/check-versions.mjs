import { readFileSync } from 'node:fs'

const read = (p) => readFileSync(p, 'utf8')
const pkg = JSON.parse(read('package.json')).version
const checks = [
  [
    'src-tauri/Cargo.toml',
    read('src-tauri/Cargo.toml').match(/^version = "([^"]+)"/m)?.[1],
  ],
  [
    'src-tauri/tauri.conf.json',
    JSON.parse(read('src-tauri/tauri.conf.json')).version,
  ],
]
const errs = checks
  .filter(([, v]) => v !== pkg)
  .map(([f, v]) => `${f} version ${v} != package.json ${pkg}`)
if (errs.length) (console.error(errs.join('\n')), process.exit(1))
console.log(`versions in sync: ${pkg}`)
