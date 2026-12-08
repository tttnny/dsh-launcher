import { execFileSync, spawnSync } from 'node:child_process'
import { existsSync, lstatSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const [pathsFile, prettier] = process.argv.slice(2)
const mod = await import(pathToFileURL(resolve('scripts/check-comments.mjs')))
const files = readFileSync(pathsFile, 'utf8')
  .split('\0')
  .filter((f) => f && lstatSync(f, { throwIfNoEntry: false })?.isFile())
const staged = new Set(files)
const rows = Object.fromEntries(
  mod
    .collectFiles('.')
    .filter((f) => staged.has(f))
    .map((f) => [f, mod.analyzeSource(f, readFileSync(f, 'utf8'))]),
)
const viol = mod.compareBaseline(
  rows,
  mod.loadBaseline('scripts/comment-baseline.json'),
)
for (const { file, actual, allowed } of viol)
  console.error(`${file}：暂存内容有 ${actual} 行注释，基线为 ${allowed} 行。`)

let failed = viol.length > 0
const run = (cmd, args, msg) => {
  const r = spawnSync(cmd, args, { stdio: 'inherit' })
  if (r.status !== 0) (console.error(r.error ?? msg), (failed = true))
}
const rustFiles = files.filter(
  (f) => f.startsWith('src-tauri/') && f.endsWith('.rs'),
)
const cfgFor = (file) => {
  for (let d = dirname(file); ; d = dirname(d)) {
    for (const n of ['.rustfmt.toml', 'rustfmt.toml'])
      if (existsSync(join(d, n))) return join(d, n)
    if (d === '.') return undefined
  }
}

if (rustFiles.length) {
  const m = 'src-tauri/Cargo.toml'
  const a = 'metadata --offline --no-deps --format-version 1 --manifest-path'
  const meta = JSON.parse(
    execFileSync('cargo', [...a.split(' '), m], { encoding: 'utf8' }),
  )
  const { edition } = meta.packages.find(
    (p) => p.manifest_path === `${process.cwd()}/${m}`,
  )
  const defCfg = join(dirname(pathsFile), 'rustfmt.toml')
  writeFileSync(defCfg, '')
  const byCfg = new Map()
  for (const f of rustFiles) {
    const c = cfgFor(f) ?? defCfg
    ;(byCfg.get(c) ?? byCfg.set(c, []).get(c)).push(f)
  }
  for (const [c, ps] of byCfg) {
    const ra = ['--check', '--edition', edition, '--config-path', c]
    run(
      'rustfmt',
      [...ra, '--config', 'skip_children=true', ...ps],
      '请用 cargo fmt 修复 Rust 格式并重新暂存。',
    )
  }
}

if (files.length) {
  const c = existsSync('prettier.config.mjs')
    ? ['--config', './prettier.config.mjs']
    : ['--no-config']
  const pa = [prettier, '--check', '--ignore-unknown', ...c]
  run(
    process.execPath,
    [...pa, ...files.map((f) => `./${f}`)],
    '请修复 Prettier 格式并重新暂存。缺少依赖时先运行 pnpm install。',
  )
}

if (failed) process.exitCode = 1
