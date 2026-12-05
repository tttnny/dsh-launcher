import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const root = fileURLToPath(new URL('..', import.meta.url))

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

const FORBIDDEN_TERMS = [
  { term: '专属 DSH_HOME', preferred: '专属数据目录' },
  { term: '远端数据目录', preferred: '远端启动器数据目录' },
  { term: '远端 home', preferred: '远端启动器数据目录 / 数据目录' },
  { term: '独立 home', preferred: '专属数据目录' },
  { term: '私有目录', preferred: '专属数据目录' },
  { term: '全局安装', preferred: 'PATH 登记' },
  { term: '快捷方式', preferred: 'PATH 登记' },
  { term: '实例数据', preferred: '数据目录 (DSH_HOME)' },
  { term: '实例目录', preferred: '数据目录 (DSH_HOME)' },
  { term: '缓存目录', preferred: '启动器数据目录' },
  { term: '状态文件', preferred: '运行记录' },
  { term: 'pid 文件', preferred: '运行记录' },
  { term: '隧道端口', preferred: '端口转发' },
  { term: '本地地址', preferred: '本机可达的地址' },
  { term: '外部地址', preferred: '远端位置' },
  { term: 'patch 文件', preferred: '补丁文档' },
  { term: '配置覆盖', preferred: '补丁文档' },
  { term: '插件包', preferred: '补丁层' },
  { term: '只能停用不能删除', preferred: '只能停用不能移除' },
  { term: '设置 → 环境', preferred: '机器 → 运行环境' },
  { term: '在设置里对它点一次', preferred: '在「机器」页对它点一次' },
  { term: 'Profile（配置）', preferred: 'Profile' },
]

test('source code and README do not use forbidden glossary synonyms or stale navigation paths', () => {
  const targets = [
    ...walkFiles('src', ['.ts', '.vue']),
    ...walkFiles('src-tauri/src', ['.rs']),
    'README.md',
  ]
  const violations = []
  for (const rel of targets) {
    const lines = readFileSync(join(root, rel), 'utf8').split('\n')
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i]
      for (const { term, preferred } of FORBIDDEN_TERMS) {
        if (line.includes(term)) {
          violations.push(`${rel}:${i + 1} uses "${term}" (use "${preferred}")`)
        }
      }
    }
  }
  assert.deepEqual(violations, [])
})
