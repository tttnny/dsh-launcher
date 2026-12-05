import { execFileSync, spawnSync } from 'node:child_process'
import { existsSync, lstatSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const [pathsFile, prettier] = process.argv.slice(2)
const { analyzeSource, collectFiles, compareBaseline, loadBaseline } =
  await import(pathToFileURL(resolve('scripts/check-comments.mjs')))
const files = readFileSync(pathsFile, 'utf8')
  .split('\0')
  .filter(
    (file) => file && lstatSync(file, { throwIfNoEntry: false })?.isFile(),
  )
const staged = new Set(files)
const sources = collectFiles('.').filter((file) => staged.has(file))
const rows = Object.fromEntries(
  sources.map((file) => [
    file,
    analyzeSource(file, readFileSync(file, 'utf8')),
  ]),
)

const violations = compareBaseline(
  rows,
  loadBaseline('scripts/comment-baseline.json'),
)
for (const { file, actual, allowed } of violations) {
  console.error(`${file}：暂存内容有 ${actual} 行注释，基线为 ${allowed} 行。`)
}

let failed = violations.length > 0
const rustFiles = files.filter(
  (file) => file.startsWith('src-tauri/') && file.endsWith('.rs'),
)

if (rustFiles.length > 0) {
  const manifest = 'src-tauri/Cargo.toml'
  const metadata = JSON.parse(
    execFileSync(
      'cargo',
      [
        'metadata',
        '--offline',
        '--no-deps',
        '--format-version',
        '1',
        '--manifest-path',
        manifest,
      ],
      { encoding: 'utf8' },
    ),
  )
  const { edition } = metadata.packages.find(
    (pkg) => pkg.manifest_path === `${process.cwd()}/${manifest}`,
  )
  const defaultConfig = join(dirname(pathsFile), 'rustfmt.toml')
  writeFileSync(defaultConfig, '')
  const filesByConfig = new Map()
  for (const file of rustFiles) {
    const config = rustConfigFor(file) ?? defaultConfig
    if (!filesByConfig.has(config)) filesByConfig.set(config, [])
    filesByConfig.get(config).push(file)
  }
  for (const [config, paths] of filesByConfig) {
    const rust = spawnSync(
      'rustfmt',
      [
        '--check',
        '--edition',
        edition,
        '--config-path',
        config,
        '--config',
        'skip_children=true',
        ...paths,
      ],
      { stdio: 'inherit' },
    )
    if (rust.status !== 0) {
      console.error(rust.error ?? '请用 cargo fmt 修复 Rust 格式并重新暂存。')
      failed = true
    }
  }
}

function rustConfigFor(file) {
  let directory = dirname(file)
  for (;;) {
    for (const name of ['.rustfmt.toml', 'rustfmt.toml']) {
      const path = join(directory, name)
      if (existsSync(path)) return path
    }
    if (directory === '.') return undefined
    directory = dirname(directory)
  }
}

if (files.length > 0) {
  const config = existsSync('prettier.config.mjs')
    ? ['--config', './prettier.config.mjs']
    : ['--no-config']
  const format = spawnSync(
    process.execPath,
    [
      prettier,
      '--check',
      '--ignore-unknown',
      ...config,
      ...files.map((file) => `./${file}`),
    ],
    { stdio: 'inherit' },
  )
  if (format.status !== 0) {
    console.error(
      format.error ??
        '请修复 Prettier 格式并重新暂存。缺少依赖时先运行 pnpm install。',
    )
    failed = true
  }
}

if (failed) process.exitCode = 1
