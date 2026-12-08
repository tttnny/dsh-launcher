import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const root = fileURLToPath(new URL('..', import.meta.url))
const walk = (d, exts, out = []) => {
  for (const e of readdirSync(join(root, d), { withFileTypes: true })) {
    const p = join(d, e.name)
    e.isDirectory()
      ? walk(p, exts, out)
      : exts.some((x) => e.name.endsWith(x)) && out.push(p)
  }
  return out.sort()
}
const FORBIDDEN = (
  '专属 DSH_HOME|专属数据目录;远端数据目录|远端启动器数据目录;' +
  '远端 home|远端启动器数据目录 / 数据目录;独立 home|专属数据目录;' +
  '私有目录|专属数据目录;全局安装|PATH 登记;快捷方式|PATH 登记;' +
  '实例数据|数据目录 (DSH_HOME);实例目录|数据目录 (DSH_HOME);' +
  '缓存目录|启动器数据目录;状态文件|运行记录;pid 文件|运行记录;' +
  '隧道端口|端口转发;本地地址|本机可达的地址;外部地址|远端位置;' +
  'patch 文件|补丁文档;配置覆盖|补丁文档;插件包|补丁层;' +
  '只能停用不能删除|只能停用不能移除;设置 → 环境|机器 → 运行环境;' +
  '在设置里对它点一次|在「机器」页对它点一次;Profile（配置）|Profile'
)
  .split(';')
  .map((s) => s.split('|'))

test('source code and README do not use forbidden glossary synonyms or stale navigation paths', () => {
  const hits = []
  const files = [
    ...walk('src', ['.ts', '.vue']),
    ...walk('src-tauri/src', ['.rs']),
    'README.md',
  ]
  for (const rel of files)
    readFileSync(join(root, rel), 'utf8')
      .split('\n')
      .forEach((line, i) => {
        for (const [term, pref] of FORBIDDEN)
          if (line.includes(term))
            hits.push(`${rel}:${i + 1} uses "${term}" (use "${pref}")`)
      })
  assert.deepEqual(hits, [])
})
