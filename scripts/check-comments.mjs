#!/usr/bin/env node
import { execFileSync } from 'node:child_process'
import { readFileSync, readdirSync, writeFileSync } from 'node:fs'
import { extname, join } from 'node:path'
import { pathToFileURL } from 'node:url'

const NL = '\n'
const ROOTS = [
  'src',
  'src-tauri/src',
  'src-tauri/build.rs',
  'scripts',
  'prettier.config.mjs',
  'vite.config.ts',
]
const EXTS = new Set('.rs .ts .vue .mjs .js .sh .scss'.split(' '))
const SKIP = new Set('node_modules target dist .git'.split(' '))
const RX_KW = new Set(
  'return typeof case in of new delete void throw do else instanceof yield await'.split(
    ' ',
  ),
)
const isSp = (c) => c === ' ' || c === '\t' || c === '\r' || c === NL
const isId = (c) => !!c && /[A-Za-z0-9_$]/.test(c)
const add = (o, style, start, end) => o.push({ style, start, end })
const sum = (xs, fn = (n) => n) => xs.reduce((a, x) => a + fn(x), 0)
const skipLine = (s, i, end = s.length) => {
  const n = s.indexOf(NL, i)
  return n === -1 || n > end ? end : n
}
const closeBlock = (s, i, end) => {
  const c = s.indexOf('*/', i + 2)
  return c === -1 || c + 2 > end ? end : c + 2
}
const skipQ = (s, i, end = s.length) => {
  for (const q = s[i++]; i < end;) {
    if (s[i] === '\\') i += 2
    else if (s[i++] === q) return i
  }
  return end
}

export function collectFiles(root) {
  const out = []
  const walk = (p) => {
    try {
      for (const e of readdirSync(join(root, p), { withFileTypes: true })) {
        const ch = join(p, e.name)
        if (e.isDirectory()) SKIP.has(e.name) || walk(ch)
        else if (e.isFile() && EXTS.has(extname(e.name))) out.push(ch)
      }
    } catch {}
  }
  for (const r of ROOTS) extname(r) ? out.push(r) : walk(r)
  return out.sort()
}

export function lineStartsOf(src) {
  const s = [0]
  for (let i = 0; i < src.length; i++) if (src[i] === NL) s.push(i + 1)
  return s
}

export function lineOf(starts, off) {
  let [lo, hi] = [0, starts.length - 1]
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1
    starts[mid] <= off ? (lo = mid) : (hi = mid - 1)
  }
  return lo + 1
}

function skipRustQuote(s, st) {
  let i = st + 1
  if (s[i] === '\\') {
    const brace = s[++i] === 'u' && s[i + 1] === '{'
    i = brace ? s.indexOf('}', i + 2) + 1 || s.length : i + 1
    return s[i] === "'" ? i + 1 : st + 1
  }
  if (s[i] === "'") return i + 1
  const cp = s.codePointAt(i)
  const w = cp > 0xffff ? 2 : 1
  return cp !== undefined && s[i + w] === "'" ? i + w + 1 : st + 1
}

function skipRustRaw(s, st) {
  let j = st
  while (s[j] === '#') j++
  if (s[j] !== '"') return -1
  const close = '"' + s.slice(st, j)
  const end = s.indexOf(close, j + 1)
  return end === -1 ? s.length : end + close.length
}

function scanRust(s) {
  const out = []
  for (let i = 0; i < s.length;) {
    const [c, n1] = [s[i], s[i + 1]]
    if (c === '/' && n1 === '/') {
      const to = skipLine(s, i)
      add(out, '/!'.includes(s[i + 2]) ? 'doc-line' : 'line', i, to)
      i = to
    } else if (c === '/' && n1 === '*') {
      const [style, st] = ['*!'.includes(s[i + 2]) ? 'doc-block' : 'block', i]
      i += 2
      for (let d = 1; i < s.length && d > 0;)
        if (s[i] === '/' && s[i + 1] === '*') (d++, (i += 2))
        else if (s[i] === '*' && s[i + 1] === '/') (d--, (i += 2))
        else i++
      add(out, style, st, i)
    } else if (c === '"') i = skipQ(s, i)
    else if (c === "'") i = skipRustQuote(s, i)
    else if ('rbc'.includes(c) && !isId(s[i - 1])) {
      const n =
        c === 'r'
          ? skipRustRaw(s, i + 1)
          : c === 'b' && n1 === 'r'
            ? skipRustRaw(s, i + 2)
            : n1 === '"'
              ? skipQ(s, i + 1)
              : c === 'b' && n1 === "'"
                ? skipRustQuote(s, i + 1)
                : -1
      i = n > i ? n : i + 1
    } else i++
  }
  return out
}

function skipJsRegex(s, st, end) {
  for (let i = st + 1, cls = false; i < end;) {
    const c = s[i]
    if (c === '\\') i += 2
    else if (c === NL) return st
    else if (cls) ((cls = c !== ']'), i++)
    else if (c === '[') ((cls = true), i++)
    else if (c === '/') {
      while (++i < end && /[a-z]/i.test(s[i])) {}
      return i
    } else i++
  }
  return st
}

function scanJs(s, st, out) {
  const rxOk = () =>
    st.w ? RX_KW.has(st.w) : !st.ch || '([{=,:;!&|?+-*%^~<>'.includes(st.ch)
  while (st.i < st.end) {
    const [c, n1] = [s[st.i], s[st.i + 1]]
    if (c === '}') {
      if ((st.i++, st.d === 0)) return
      ;(st.d--, (st.ch = '}'), (st.w = ''))
    } else if (isSp(c)) st.i++
    else if (c === '/' && (n1 === '/' || n1 === '*')) {
      const blk = n1 === '*'
      const to = blk ? closeBlock(s, st.i, st.end) : skipLine(s, st.i, st.end)
      const doc = s[st.i + 2] === n1 ? 'doc-' : ''
      add(out, doc + (blk ? 'block' : 'line'), st.i, to)
      st.i = to
    } else if (c === '"' || c === "'")
      ((st.i = skipQ(s, st.i)), (st.ch = c), (st.w = ''))
    else if (c === '`') {
      let i = st.i + 1
      for (; i < st.end;)
        if (s[i] === '\\') i += 2
        else if (s[i] === '`') {
          i++
          break
        } else if (s[i] === '$' && s[i + 1] === '{') {
          const sub = { i: i + 2, end: st.end, d: 0, ch: '', w: '' }
          scanJs(s, sub, out)
          i = sub.i
        } else i++
      ;((st.i = i), (st.ch = '`'), (st.w = ''))
    } else if (c === '/' && rxOk() && skipJsRegex(s, st.i, st.end) > st.i)
      ((st.i = skipJsRegex(s, st.i, st.end)), (st.ch = 'x'), (st.w = ''))
    else if (/[A-Za-z_$]/.test(c)) {
      let e = st.i + 1
      while (e < st.end && isId(s[e])) e++
      ;((st.w = s.slice(st.i, e)), (st.ch = ''), (st.i = e))
    } else (c === '{' && st.d++, (st.ch = c), (st.w = ''), st.i++)
  }
}

function scanCss(s, st, end, out = []) {
  for (let i = st; i < end;) {
    const [c, n1] = [s[i], s[i + 1]]
    if (c === '/' && (n1 === '*' || n1 === '/')) {
      const to = n1 === '*' ? closeBlock(s, i, end) : skipLine(s, i, end)
      add(out, n1 === '*' ? 'block' : 'line', i, to)
      i = to
    } else i = c === '"' || c === "'" ? skipQ(s, i, end) : i + 1
  }
  return out
}

function scanVue(s) {
  const out = []
  for (let i = 0; i < s.length;) {
    const hits = ['<!--', '<script', '<style']
      .map((t) => [t, s.indexOf(t, i)])
      .filter(([, a]) => a !== -1)
      .sort((a, b) => a[1] - b[1])
    if (!hits.length) break
    const [tag, at] = hits[0]
    if (tag === '<!--') {
      const c = s.indexOf('-->', at + 4)
      i = c === -1 ? s.length : c + 3
      add(out, 'html', at, i)
      continue
    }
    const open = s.indexOf('>', at)
    if (open === -1) break
    const ct = tag === '<script' ? '</script>' : '</style>'
    const cl = s.indexOf(ct, open + 1)
    const end = cl === -1 ? s.length : cl
    tag === '<script'
      ? scanJs(s, { i: open + 1, end, d: 0, ch: '', w: '' }, out)
      : scanCss(s, open + 1, end, out)
    i = cl === -1 ? s.length : cl + ct.length
  }
  return out
}

function scanShell(s) {
  const out = []
  const hd = []
  const hash = (i) => i === 0 || isSp(s[i - 1]) || ';|&({'.includes(s[i - 1])
  const sq = (i) => s.indexOf("'", i + 1) + 1 || s.length
  const br = (i) => {
    for (let d = 1; i < s.length;)
      if (s[i] === '\\') i += 2
      else if (s[i] === '{') (d++, i++)
      else if (s[i++] === '}' && --d === 0) return i
    return s.length
  }
  const qt = (i, q, c) => {
    for (i++; i < s.length;)
      if (s[i] === '\\') i += 2
      else if (s[i] === q) return i + 1
      else if (s[i] === '$' && s[i + 1] === '(') i = par(i + 2, c, true)
      else if (q === '"' && s[i] === '$' && s[i + 1] === '{') i = br(i + 2)
      else if (q === '"' && s[i] === '`') i = qt(i, '`', c)
      else i++
    return s.length
  }
  const par = (i, c, keep) => {
    const tgt = keep ? c : []
    for (let d = 1; i < s.length;) {
      const ch = s[i]
      if (ch === '\\') i += 2
      else if (ch === "'") i = sq(i)
      else if (ch === '"' || ch === '`') i = qt(i, ch, tgt)
      else if (ch === '$' && s[i + 1] === '{') i = br(i + 2)
      else if (ch === '$' && s[i + 1] === '(') i = par(i + 2, tgt, keep)
      else if (ch === '#' && hash(i)) {
        const to = skipLine(s, i)
        if (keep) add(c, 'line', i, to)
        i = to
      } else if (ch === '(') (d++, i++)
      else if (ch === ')' && --d === 0) return i + 1
      else i++
    }
    return s.length
  }
  for (let i = 0; i < s.length;) {
    const c = s[i]
    if (c === NL) {
      for (const h of (i++, hd))
        while (i < s.length) {
          const to = skipLine(s, i)
          const ln = h.t ? s.slice(i, to).replace(/^\t+/, '') : s.slice(i, to)
          i = to < s.length ? to + 1 : s.length
          if (ln === h.d) break
        }
      hd.length = 0
    } else if (c === '#' && hash(i)) {
      const to = skipLine(s, i)
      if (!(i === 0 && s[1] === '!')) add(out, 'line', i, to)
      i = to
    } else if (c === '\\') i += 2
    else if (c === "'") i = sq(i)
    else if (c === '"' || c === '`') i = qt(i, c, out)
    else if (c === '<' && s[i + 1] === '<' && !'<='.includes(s[i + 2] ?? '')) {
      let j = i + 2
      const t = s[j] === '-'
      if (t) j++
      while (s[j] === ' ' || s[j] === '\t') j++
      let d = ''
      if (s[j] === "'" || s[j] === '"') {
        const q = s[j++]
        while (j < s.length && s[j] !== q) d += s[j++]
        if (s[j] === q) j++
      } else
        while (j < s.length && !isSp(s[j]) && !';|&()<>'.includes(s[j]))
          d += s[j++]
      d ? (hd.push({ d, t }), (i = j)) : i++
    } else if (c === '$' && s[i + 1] === '(') i = par(i + 2, out, true)
    else if (c === '$' && s[i + 1] === '{') i = br(i + 2)
    else i = c === '(' ? par(i + 1, out, false) : i + 1
  }
  return out
}

export function scanSource(file, s) {
  const e = extname(file)
  if (e === '.rs') return scanRust(s)
  if (e === '.vue') return scanVue(s)
  if (e === '.sh') return scanShell(s)
  if (e === '.scss') return scanCss(s, 0, s.length)
  if (e === '.mjs' || e === '.js' || e === '.ts') {
    const out = []
    scanJs(s, { i: 0, end: s.length, d: 0, ch: '', w: '' }, out)
    return out
  }
  return []
}

export function analyzeSource(file, s) {
  const cs = scanSource(file, s)
  const starts = lineStartsOf(s)
  const cov = new Uint8Array(s.length)
  for (const c of cs) cov.fill(1, c.start, c.end)
  const totalLines = s ? starts.length - (s.endsWith(NL) ? 1 : 0) : 0
  let [commentLines, pureCommentLines] = [0, 0]
  for (const st of starts) {
    const to = skipLine(s, st)
    let [hc, hd] = [false, false]
    for (let k = st; k < to; k++)
      cov[k] ? (hc = true) : !isSp(s[k]) && (hd = true)
    if (hc) commentLines++
    if (hc && !hd) pureCommentLines++
  }
  const comments = cs.map((c) => ({
    ...c,
    startLine: lineOf(starts, c.start),
    endLine: lineOf(starts, Math.max(c.start, c.end - 1)),
    text: s.slice(c.start, c.end),
  }))
  const blocks = cs.length
  return { file, totalLines, blocks, commentLines, pureCommentLines, comments }
}

export function loadBaseline(path) {
  try {
    const d = JSON.parse(readFileSync(path, 'utf8'))
    const es = d && typeof d === 'object' ? Object.entries(d) : []
    return Object.fromEntries(es.filter(([, v]) => typeof v === 'number'))
  } catch {
    return {}
  }
}

export const compareBaseline = (cur, base) =>
  Object.keys(cur)
    .sort()
    .flatMap((file) => {
      const [actual, allowed] = [cur[file].commentLines, base[file] ?? 0]
      return actual > allowed ? [{ file, actual, allowed }] : []
    })

const writeBase = (p, rows) => {
  const es = rows
    .filter((r) => r.commentLines > 0)
    .sort((a, b) => a.file.localeCompare(b.file))
    .map((r) => [r.file, r.commentLines])
  const obj = Object.fromEntries(es)
  writeFileSync(p, JSON.stringify(obj, null, 2) + NL)
  return obj
}

function main() {
  const opt = { mode: 'check', baseline: 'scripts/comment-baseline.json' }
  const argv = process.argv.slice(2)
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (/^--(check|report|update|init)$/.test(a)) opt.mode = a.slice(2)
    else if (a === '--json') opt.json = true
    else if (a === '--details') opt.details = true
    else if (a === '--allow-increase') opt.allowIncrease = true
    else if (a === '--baseline') opt.baseline = argv[++i]
    else if (a === '--root') opt.root = argv[++i]
    else if (a === '--help' || a === '-h') opt.mode = 'help'
    else (console.error(`未知参数：${a}`), process.exit(2))
  }
  const usage =
    '用法：node scripts/check-comments.mjs [--check|--report|--update|--init] [--json] [--details] [--baseline PATH] [--root DIR]'
  if (opt.mode === 'help') return console.log(usage)
  const git = () =>
    execFileSync('git', ['rev-parse', '--show-toplevel'], { encoding: 'utf8' })
  const root = opt.root ?? git().trim()
  const rows = collectFiles(root).map((f) =>
    analyzeSource(f, readFileSync(join(root, f), 'utf8')),
  )
  if (opt.mode === 'report') {
    if (opt.json) return console.log(JSON.stringify(rows, null, 2))
    const hit = rows
      .filter((r) => r.commentLines > 0)
      .sort((a, b) => b.commentLines - a.commentLines)
    const w = Math.max(...hit.map((r) => r.file.length), 4)
    const p = (n, k) => String(n).padStart(k)
    const ls = hit.map(
      (r) =>
        `${r.file.padEnd(w)}  ${p(r.commentLines, 6)} 行注释 / ${p(r.pureCommentLines, 6)} 行纯注释 / ${p(r.blocks, 5)} 块 / 共 ${r.totalLines} 行`,
    )
    const s = (k) => sum(rows, (r) => r[k])
    const foot = `合计：${rows.length} 个文件，${s('totalLines')} 行代码，${s('commentLines')} 行含注释，其中 ${s('pureCommentLines')} 行是纯注释行，共 ${s('blocks')} 块注释。`
    return console.log([...ls, '', foot].join(NL))
  }
  if (opt.details) {
    const cs = rows.flatMap((r) =>
      r.comments.map((c) => ({ ...c, file: r.file })),
    )
    return console.log(JSON.stringify(cs, null, 2))
  }
  const bp = join(root, opt.baseline)
  const desc = (o) =>
    `${Object.keys(o).length} 个文件 / ${sum(Object.values(o))} 行`
  if (opt.mode === 'init') {
    const b = writeBase(bp, rows)
    const [k, n] = [Object.keys(b).length, sum(Object.values(b))]
    return console.log(`注释基线已创建：${k} 个文件，${n} 行注释。`)
  }
  const cur = Object.fromEntries(rows.map((r) => [r.file, r]))
  const base = loadBaseline(bp)
  const viol = compareBaseline(cur, base)
  const fail = (head, fmt, tail) => {
    console.error(head)
    viol.forEach((v) => console.error(fmt(v)))
    console.error(tail)
    process.exit(1)
  }
  if (opt.mode === 'update') {
    if (viol.length && !opt.allowIncrease)
      fail(
        '以下文件注释增加了，基线不能上调：',
        (v) => `  ${v.file}：${v.actual} > ${v.allowed}`,
        '如果确实要上调基线，显式加 --allow-increase。',
      )
    return console.log(
      `注释基线已更新：${desc(base)} → ${desc(writeBase(bp, rows))}。`,
    )
  }
  if (viol.length)
    fail(
      '注释基线被突破（禁止新增注释）：',
      (v) => `  ${v.file}：当前 ${v.actual} 行，基线 ${v.allowed} 行。`,
      '删掉新增的注释；确实需要给某个文件留注释时，先把它记进基线并说明理由。',
    )
  console.log(
    `注释基线：通过（${Object.keys(base).length} 个文件，${sum(rows, (r) => r.commentLines)} 行注释）。`,
  )
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href)
  main()
