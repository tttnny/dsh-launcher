const help =
  'SSH 目标只接受 SSH 别名、主机名或 user@host，可用 -p 2222 指定端口。请移除额外选项，密钥或跳板等连接设置可写进 ~/.ssh/config，再填写对应别名。'
const unb = (h: string) =>
  h.startsWith('[') && h.endsWith(']') ? h.slice(1, -1) : h

export function sshDestination(w: string) {
  const at = w.indexOf('@') + 1
  return w.slice(0, at) + unb(w.slice(at))
}

function validDest(dest: string) {
  const ok = (s: string) =>
    !s.startsWith('-') && /^[\p{Alphabetic}\p{Number}_.+-]+$/u.test(s)
  const [a = '', b, ...more] = dest.split('@')
  if (more.length || (b !== undefined && !ok(a))) return false
  const host = b ?? a
  if (ok(host)) return true
  const [addr = '', sc, ...rest] = unb(host).split('%')
  if (rest.length || (sc !== undefined && !ok(sc))) return false
  if (!addr.includes(':') || !/^[a-f0-9:.]+$/i.test(addr)) return false
  try {
    new URL(`http://[${addr}]`)
    return true
  } catch {
    return false
  }
}

export function sshTargetError(target: string): string | null {
  const t = target.replace(/^\p{White_Space}+|\p{White_Space}+$/gu, '')
  if (/[^\S \t]/u.test(t)) return help
  const [a = '', b = '', c = '', ...extra] = t.split(/[ \t]+/)
  if (extra.length) return help
  let [dest, port]: [string, string | undefined] = [a, undefined]
  if (c) {
    if (a === '-p') [port, dest] = [b, c]
    else if (b === '-p') port = c
    else return help
  } else if (b) {
    if (a.startsWith('-p')) [port, dest] = [a.slice(2), b]
    else if (b.startsWith('-p')) port = b.slice(2)
    else return help
  }
  if (!validDest(dest)) return help
  if (port !== undefined && (!/^\d+$/.test(port) || +port < 1 || +port > 65535))
    return 'SSH 目标的端口必须是 1 到 65535 的整数，例如 user@host -p 2222。'
  return null
}
