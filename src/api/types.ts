export const LOCAL_HOST_ID = 'host-local'
type S = string
type O = S | null
type B = boolean
type N = number
type R<K extends S, V = S> = Record<K, V>
type Opt<K extends S, V = O> = Partial<R<K, V>>
export type ThemeMode = 'light' | 'dark' | 'system'
export type InstanceState =
  'stopped' | 'starting' | 'running' | 'exited' | 'unreachable'
export type ToolSource = 'manual' | 'system' | 'fallback' | 'unknown'
export type TaskState = 'running' | 'done' | 'error' | 'cancelled'
export type ProxyStatus =
  { state: 'disabled' | 'configured' } | { state: 'invalid'; message: S }
export type Host = R<'id' | 'display_name' | 'ssh_target'> &
  Opt<'registry' | 'data_dir'> & { extra_env?: R<S>; builtin: B }
export type HostInput = Omit<Host, 'id' | 'builtin'>
export type HostStatus = Opt<'message'> & {
  state: 'connecting' | 'reachable' | 'unreachable'
}
export type HostWithStatus = Host & {
  status: HostStatus | null
  auto_connect: B
}
export type RemoteTool = R<'path' | 'version'>
export type ConnectionTest = R<'ok' | 'data_dir_exists', B> &
  R<'kind' | 'message' | 'home' | 'data_dir' | 'data_dir_problem', O> &
  R<'node' | 'pnpm', RemoteTool | null> & {
    system: R<'os' | 'release' | 'arch'> | null
  }
export type SshAlias = R<'host_name' | 'user', O> & { alias: S; port: N | null }
export type DshHome = R<'id' | 'name' | 'path'> & Opt<'host_id', S>
export type DshVersion = R<'id' | 'version' | 'dir' | 'dedicated_home'> &
  R<'bin_ready' | 'path_linked', B> & {
    dedicated_home_users?: S[]
    host_id?: S
  }
export type LaunchAddressMode =
  'loopback' | 'lan' | 'public' | 'forward' | 'direct'
export type DshInstance = R<'id' | 'name' | 'version_id' | 'home_id'> &
  R<'default_profile' | 'last_profile', O> & {
    host_id?: S
    env_overrides: R<S>
    port?: N | null
    launch_address_mode?:
      LaunchAddressMode | 'default' | 'tailscale' | 'custom' | null
    launch_address_value?: O
  }
export type LaunchAddressPreview = {
  mode: S
  address_kind: O
  bind_host: O
  access_host: O
  listen_port: N | null
  error: O
}
export type DshInstanceView = DshInstance & { version_name: O }
export type InstanceLocation = R<
  'host_id' | 'host_name' | 'ssh_target' | 'path' | 'command'
>
export type LauncherSettings = R<
  'minimize_to_tray' | 'autostart' | 'proxy_enabled' | 'proxy_apply_dsh',
  B
> &
  R<'terminal' | 'proxy_url' | 'no_proxy'> & {
    last_instance_id: O
    theme: ThemeMode
    log_level: 'debug' | 'info' | 'warn' | 'error'
    proxy_port: N
    proxy_status: ProxyStatus
  }
export type DoctorReport = R<'instance_id' | 'profile'> & {
  findings: (R<'code' | 'message'> & { level: 'warn' | 'error' })[]
}
export type WindowAction =
  | { kind: 'navigate' | 'deep_link'; value: S }
  | { kind: 'health'; value: DoctorReport }
  | { kind: 'local_instance_port'; value: R<'instance_id' | 'message'> }
  | { kind: 'open_help' | 'check_update' }
export type FullDiskAccessStatus = R<'supported' | 'granted', B> &
  R<'app_path' | 'error', O>
export type LauncherUpdateInfo = R<
  'up_to_date' | 'has_installer' | 'ready_to_restart',
  B
> &
  R<'latest' | 'url' | 'published_at', O> & {
    current: S
    channel: 'dev' | 'stable'
  }
export type InstanceStatus = R<'url' | 'profile', O> &
  Opt<'remote_url'> & { id: S; state: InstanceState; exit_code: N | null }
export type ToolStatus = R<'version' | 'path' | 'manual_path', O> & {
  installed: B
  source: ToolSource | null
}
export type SkippedCandidate = R<'path' | 'reason'> &
  Opt<'version', S> & { tool: 'node' | 'pnpm'; major?: N }
export type RuntimeStatus = R<'node' | 'pnpm', ToolStatus> & {
  host_id: S
  managers: S[]
  node_below_recommended: B
  requirements: R<'min_pnpm_major' | 'recommended_node_major', N> &
    R<'pnpm_install_command' | 'node_install_command'>
  system_env_shell: O
  skipped_candidates: SkippedCandidate[]
}
export type TaskProgress = R<'message' | 'instance_id', O> & {
  id: S
  state: TaskState
  percent: N
}
export type TaskInfo = TaskProgress &
  R<'kind' | 'label' | 'version' | 'host_id'> & {
    created_at: N
    instance_name: O
    logs: S[]
  }
export type TaskLog = R<'id' | 'line'>
export type RemoteVersion = {
  version: S
  released_at: O
  source?: 'npm' | 'github' | null
}
type BO =
  | 'title'
  | 'description'
  | 'version'
  | 'availability'
  | 'readOnlyReason'
  | 'errorCode'
export type BundleItem = R<
  'enabled' | 'installed' | 'removable' | 'optional',
  B
> &
  Opt<BO> & { name: S; rowCount: N }
export type PluginView = Opt<'instanceId' | 'reason'> & {
  mode: 'managed' | 'not-running' | 'adopted' | 'unreachable'
  bundles: BundleItem[]
}
export type ChangeOutcome = R<'application' | 'stage' | 'target'> &
  Opt<'instanceId' | 'errorCode' | 'diagnostic'> & { changed: B; warnings: S[] }
export type RemoveBundleInput = R<'homeId' | 'profile' | 'name'> &
  Opt<'instanceId'>
export type SetBundleEnabledInput = RemoveBundleInput & { enabled: B }
