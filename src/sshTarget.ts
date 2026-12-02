const targetHelp =
  'SSH 目标只接受 SSH 别名、主机名或 user@host，可用 -p 2222 指定端口。请移除额外选项，密钥或跳板等连接设置可写进 ~/.ssh/config，再填写对应别名。'

function unbracket(host: string): string {
  return host.startsWith('[') && host.endsWith(']') ? host.slice(1, -1) : host
}

export function sshDestination(word: string): string {
  const at = word.indexOf('@') + 1
  return word.slice(0, at) + unbracket(word.slice(at))
}

function validDestination(destination: string): boolean {
  const name = (part: string) =>
    !part.startsWith('-') && /^[\p{Alphabetic}\p{Number}_.+-]+$/u.test(part)
  const [first = '', second, ...remaining] = destination.split('@')
  if (remaining.length || (second !== undefined && !name(first))) return false

  const host = second ?? first
  if (name(host)) return true
  const [address = '', scope, ...rest] = unbracket(host).split('%')
  if (rest.length || (scope !== undefined && !name(scope))) return false
  if (!address.includes(':') || !/^[a-f0-9:.]+$/i.test(address)) return false
  try {
    new URL(`http://[${address}]`)
    return true
  } catch {
    return false
  }
}

export function sshTargetError(target: string): string | null {
  const trimmed = target.replace(/^\p{White_Space}+|\p{White_Space}+$/gu, '')
  if (/[^\S \t]/u.test(trimmed)) return targetHelp
  const words = trimmed.split(/[ \t]+/)
  const [first = '', second = '', third = ''] = words
  let destination: string
  let port: string | undefined

  if (words.length === 1) {
    destination = first
  } else if (words.length === 3 && first === '-p') {
    destination = third
    port = second
  } else if (words.length === 3 && second === '-p') {
    destination = first
    port = third
  } else if (words.length === 2 && first.startsWith('-p')) {
    destination = second
    port = first.slice(2)
  } else if (words.length === 2 && second.startsWith('-p')) {
    destination = first
    port = second.slice(2)
  } else {
    return targetHelp
  }

  if (!validDestination(destination)) return targetHelp
  if (
    port !== undefined &&
    (!/^\d+$/.test(port) || +port < 1 || +port > 65535)
  ) {
    return 'SSH 目标的端口必须是 1 到 65535 的整数，例如 user@host -p 2222。'
  }
  return null
}
