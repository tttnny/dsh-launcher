import { sshDestination, sshTargetError } from './sshTarget'

const q = (v: string) => `'${v.replace(/'/g, "'\\''")}'`

export function directoryCommand(target: string, path: string): string {
  const err = sshTargetError(target)
  if (err) throw new Error(err)
  const dest = (target.match(/[^\p{White_Space}]+/gu) ?? [])
    .map(sshDestination)
    .map((p) => (/^[a-z0-9_.+@:%-]+$/i.test(p) ? p : q(p)))
    .join(' ')
  const script =
    'case "$1" in "~") set -- "$HOME" ;; "~/"*) set -- "$HOME/${1:2}" ;; esac; ls -la -- "$1"'
  return `ssh ${dest} ${q(`/bin/bash -ilc ${q(script)} bash ${q(path)}`)}`
}
