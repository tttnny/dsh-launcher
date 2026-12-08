import test from 'node:test'
import assert from 'node:assert/strict'
import { analyzeSource, compareBaseline } from './check-comments.mjs'

const styles = (f, s) => analyzeSource(f, s).comments.map((c) => c.style)
const lines = (f, s) => analyzeSource(f, s).comments.map((c) => c.startLine)
const texts = (f, s) => analyzeSource(f, s).comments.map((c) => c.text.trim())

test('Rust: line comments, doc comments, strings and raw strings', () => {
  const s =
    '/// 文档\npub fn f() {\nlet a="// x";\nlet b=r#"// x"#;\nlet c=b"// x";\nlet d=\'/\';\n// 行内\nlet e=1; // 行尾\n}'
  assert.deepEqual(styles('d.rs', s), ['doc-line', 'line', 'line'])
  assert.deepEqual(lines('d.rs', s), [1, 7, 8])
})

test('Rust: nested block comments and lifetimes', () => {
  const s = "fn f<'a>(x: &'a str) {\n/* 外 /* 内 */ 外 */\nlet y = 1;\n}"
  const { comments: c } = analyzeSource('d.rs', s)
  assert.deepEqual(
    [c.length, c[0].style, c[0].startLine, c[0].endLine],
    [1, 'block', 2, 2],
  )
})

test('JS: template literals, regexes and comments inside interpolation', () => {
  const s = `const a="${'// x'}"\nconst b=\`${'// y'}\`\nconst r=/a\\/\\/b/\nconst c=\`x \${1 /* 内 */} y\`\n// 真`
  assert.deepEqual(texts('d.ts', s), ['/* 内 */', '// 真'])
})

test('Vue: script, style and template comments', () => {
  const s =
    '<template>\n<!-- 模 -->\n<div>{{x}}</div>\n</template>\n<script setup lang="ts">\n// 脚\nconst x=1\n</script>\n<style lang="scss">\n/* 样 */\n.a{}\n</style>'
  assert.deepEqual(styles('D.vue', s), ['html', 'line', 'block'])
  assert.deepEqual(lines('D.vue', s), [2, 6, 10])
})

test('Shell: heredocs, quotes and comments', () => {
  const s =
    '#!/usr/bin/env bash\necho "# q"\ncat <<\'T\'\n# h\nT\n# 真\nx="${y#p}"\nT=$((5+${#L[@]}+1))\necho ok # 尾'
  assert.deepEqual(texts('d.sh', s), ['# 真', '# 尾'])
})

test('Baseline semantics: new comments break the ratchet, deletions pass', () => {
  const cur = {
    'a.rs': { commentLines: 5 },
    'b.rs': { commentLines: 0 },
    'c.rs': { commentLines: 3 },
  }
  assert.deepEqual(compareBaseline(cur, { 'a.rs': 5, 'c.rs': 2 }), [
    { file: 'c.rs', actual: 3, allowed: 2 },
  ])
})
