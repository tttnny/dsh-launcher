const fs = require('node:fs')
const { join, sep } = require('node:path')
const { createRequire } = require('node:module')
const { spawnSync } = require('node:child_process')

function resolveAnimator(root, modules, version, parent) {
  let dir = root
  for (const name of ['dsh', parent, 'dsh-cua-animations']) {
    const id = '@deepseek-ai/' + name
    const paths = createRequire(join(dir, 'package.json')).resolve.paths(id)
    const base = paths.find(p => fs.existsSync(join(p, id, 'package.json')))
    if (!base) return
    dir = fs.realpathSync(join(base, id))
    if (!dir.startsWith(modules + sep)) return
    const pkg = JSON.parse(fs.readFileSync(join(dir, 'package.json'), 'utf8'))
    if (pkg.name !== id || pkg.version !== version) return
  }
  return dir
}

function prepare(root, version, platform, arch, run) {
  if (!['darwin', 'win32'].includes(platform) || !['arm64', 'x64'].includes(arch)) return
  const modules = fs.realpathSync(join(root, 'node_modules'))
  const dir = resolveAnimator(root, modules, version, 'dsh-web-app')
    ?? resolveAnimator(root, modules, version, 'dsh-cua-bundle')
  if (!dir) return console.log(`未找到安装目录内版本匹配的 dsh-cua-animations@${version}，跳过可选的电脑操作动画`)
  const exe = join(dir, 'native', 'bin', `${platform}-${arch}`, platform === 'win32' ? 'dsh-cua-animator.exe' : 'dsh-cua-animator')
  const script = join(dir, 'native', 'build.mjs')
  if (fs.existsSync(exe)) return console.log('电脑操作动画已就绪')
  if (!fs.existsSync(script)) return console.log('缺少 native/build.mjs，跳过可选的电脑操作动画')
  const probe = run(script, ['--check-toolchain'])
  if (probe === 2) return console.log('缺少 ' + (platform === 'darwin' ? 'Swift' : '.NET SDK') + '，跳过可选的电脑操作动画')
  if (probe !== 0) throw Error('无法检查动画构建环境')
  console.log('正在编译电脑操作动画…')
  if (run(script, []) !== 0 || !fs.existsSync(exe)) throw Error('未能生成动画程序')
  console.log('电脑操作动画已就绪')
}

if (module.id === '[eval]' || require.main === module) {
  const [root, version] = module.id === '[eval]' ? [process.cwd(), process.argv[1]] : process.argv.slice(2)
  if (!root || !version) throw Error('用法：node cua-animator.cjs <安装目录> <版本号>')
  prepare(fs.realpathSync(root), version, process.platform, process.arch, (script, args) =>
    spawnSync(process.execPath, [script, ...args], { stdio: 'inherit' }).status,
  )
} else module.exports = prepare
