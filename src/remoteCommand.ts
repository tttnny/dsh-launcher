import { sshDestination, sshTargetError } from './sshTarget'

function word(value: string): string {
  return `'${value.replace(/'/g, "'\\''")}'`
}

export function directoryCommand(target: string, path: string): string {
  const error = sshTargetError(target)
  if (error) throw new Error(error)
  const destination = (target.match(/[^\p{White_Space}]+/gu) ?? [])
    .map(sshDestination)
    .map((part) => (/^[a-z0-9_.+@:%-]+$/i.test(part) ? part : word(part)))
    .join(' ')
  const script =
    'case "$1" in "~") set -- "$HOME" ;; "~/"*) set -- "$HOME/${1:2}" ;; esac; ls -la -- "$1"'
  const remote = `/bin/bash -ilc ${word(script)} bash ${word(path)}`
  return `ssh ${destination} ${word(remote)}`
}
