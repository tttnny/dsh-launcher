import type * as T from './types'
import type { Listener } from './mock'
import { call, isTauri, subscribeTauri } from './tauri'

type S = string
type O = S | null
type MSub =
  | 'subscribeMockInstanceStatus'
  | 'subscribeMockTaskProgress'
  | 'subscribeMockTaskLog'
let fdaQ: Promise<unknown> = Promise.resolve()
const qFda = (fn: () => Promise<void>) => {
  const next = fdaQ.then(fn)
  return ((fdaQ = next.catch(() => {})), next)
}
async function sub<V>(ev: S, mk: MSub, cb: Listener<V>) {
  if (isTauri) return subscribeTauri(ev, cb)
  if (!import.meta.env.DEV) throw new Error('浏览器预览仅在开发模式可用')
  return ((await import('./mock'))[mk] as (fn: Listener<V>) => () => void)(cb)
}
const subV = (ev: S, cb: () => void) =>
  isTauri ? subscribeTauri(ev, () => cb()) : Promise.resolve(() => {})
export const api = {
  isTauri,
  getRuntimeStatus: (force = false, h?: O) =>
    call<T.RuntimeStatus>('get_runtime_status', { force, hostId: h ?? null }),
  setToolchainOverride: (tool: 'node' | 'pnpm', path: O, h?: O) =>
    call<T.RuntimeStatus>('set_toolchain_override', {
      tool,
      path,
      hostId: h ?? null,
    }),
  listHosts: () => call<T.HostWithStatus[]>('list_hosts'),
  createHost: (input: T.HostInput) => call<T.Host>('create_host', { input }),
  updateHost: (id: S, input: T.HostInput) =>
    call<T.Host>('update_host', { id, input }),
  deleteHost: (id: S) => call<void>('delete_host', { id }),
  testHostConnection: (id: S) =>
    call<T.ConnectionTest>('test_host_connection', { id }),
  setHostAutoConnect: (id: S, enabled: boolean) =>
    call<void>('set_host_auto_connect', { id, enabled }),
  onHostStatus: (cb: () => void) => subV('host://status', cb),
  listSshAliases: () => call<T.SshAlias[]>('list_ssh_aliases'),
  listHomes: (hostId?: S, registeredOnly = false) =>
    call<T.DshHome[]>('list_homes', { hostId, registeredOnly }),
  createHome: (name: S, path: S, hostId?: S) =>
    call<T.DshHome>('create_home', { name, path, hostId }),
  removeHome: (id: S, hostId?: S) => call<void>('remove_home', { id, hostId }),
  defaultDedicatedHomePath: (name: S, hostId?: S) =>
    call<S>('default_dedicated_home_path', { name, hostId }),
  listVersions: (hostId?: S) =>
    call<T.DshVersion[]>('list_versions', { hostId }),
  fetchAvailableVersions: (hostId?: S) =>
    call<T.RemoteVersion[]>('fetch_available_versions', { hostId }),
  fetchGithubVersions: () => call<T.RemoteVersion[]>('fetch_github_versions'),
  removeVersion: (id: S, hostId?: S, exp?: S, keep?: boolean) =>
    call<void>('remove_version', {
      id,
      hostId,
      expectedDedicatedHome: exp,
      keepDedicatedHome: keep,
    }),
  setVersionPathLink: (id: O, hostId?: S) =>
    call<void>('set_version_path_link', { id, hostId }),
  startInstallVersionTask: (version: S, h?: S) =>
    call<S>('start_install_version_task', { version, host_id: h }),
  listTasks: () => call<T.TaskInfo[]>('list_tasks'),
  removeTask: (id: S) => call<void>('remove_task', { id }),
  cancelTask: (id: S) => call<void>('cancel_task', { id }),
  listInstances: (h?: O, allHosts = false) =>
    call<T.DshInstanceView[]>('list_instances', {
      hostId: h ?? null,
      allHosts,
    }),
  createInstance: (name: S, versionId: S, homeId: S, hostId?: S) =>
    call<T.DshInstance>('create_instance', { name, versionId, homeId, hostId }),
  deleteInstance: (id: S, h?: O) =>
    call<void>('delete_instance', { id, hostId: h ?? null }),
  updateInstance: (input: T.DshInstance, h?: O) =>
    call<T.DshInstance>('update_instance', { input, hostId: h ?? null }),
  listProfiles: (h: S) => call<S[]>('list_profiles', { home_id: h }),
  createProfile: (h: S, name: S) =>
    call<S>('create_profile', { home_id: h, name }),
  copyProfile: (h: S, source: S, name: S) =>
    call<S>('copy_profile', { home_id: h, source, name }),
  renameProfile: (h: S, o: S, n: S) =>
    call<S>('rename_profile', { home_id: h, old_name: o, new_name: n }),
  deleteProfile: (h: S, name: S) =>
    call<void>('delete_profile', { home_id: h, name }),
  peekWindowAction: () =>
    call<{ id: S; action: T.WindowAction } | null>('peek_window_action'),
  acknowledgeWindowAction: (id: S) =>
    call<void>('acknowledge_window_action', { id }),
  subscribeWindowActions: (cb: () => void) => subV('window-actions-ready', cb),
  previewLaunchAddress: (
    hostId: O | undefined,
    mode: S,
    value: O,
    port: number | null,
  ) =>
    call<T.LaunchAddressPreview>('preview_launch_address', {
      hostId: hostId ?? null,
      mode,
      value,
      port,
    }),
  startInstance: (id: S, profile: S) =>
    call<void>('start_instance', { id, profile }),
  checkInstanceHealth: (id: S, profile: S) =>
    call<T.DoctorReport>('check_instance_health', { instance_id: id, profile }),
  stopInstance: (id: S) => call<void>('stop_instance', { id }),
  restartInstance: (id: S) => call<void>('restart_instance', { id }),
  getInstanceAddress: (id: S) => call<S>('get_instance_address', { id }),
  openInstanceWindow: (id: S) => call<void>('open_instance_window', { id }),
  openExternal: (url: S) => call<void>('open_external', { url }),
  listInstanceStatus: () => call<T.InstanceStatus[]>('list_instance_status'),
  refreshInstanceStatus: (id: S) =>
    call<void>('refresh_instance_status', { id }),
  getSettings: () => call<T.LauncherSettings>('get_settings'),
  updateSettings: (
    settings: Partial<Omit<T.LauncherSettings, 'proxy_status'>>,
  ) => call<T.LauncherSettings>('update_settings', { settings }),
  fullDiskAccessStatus: () =>
    call<T.FullDiskAccessStatus>('full_disk_access_status'),
  openFullDiskAccessSettings: () =>
    call<void>('open_full_disk_access_settings'),
  showFullDiskAccessDragPanel: () =>
    qFda(() => call<void>('show_full_disk_access_drag_panel')),
  closeFullDiskAccessDragPanel: () =>
    qFda(() => call<void>('close_full_disk_access_drag_panel')),
  revealAppBundle: () => call<void>('reveal_app_bundle'),
  checkLauncherUpdate: () =>
    call<T.LauncherUpdateInfo>('check_launcher_update'),
  restartLauncherUpdate: () => call<void>('restart_launcher_update'),
  async downloadLauncherUpdate(version: S, onProgress: Listener<number>) {
    if (!isTauri) {
      for (const p of [20, 45, 70, 99]) {
        await new Promise((r) => setTimeout(r, 250))
        onProgress(p)
      }
      return
    }
    const { Channel } = await import('@tauri-apps/api/core')
    await call<void>('download_launcher_update', {
      version,
      onProgress: new Channel<number>(onProgress),
    })
  },
  getLauncherDirectory: () => call<S>('get_launcher_directory'),
  openLauncherDirectory: () => call<S>('open_launcher_directory'),
  openLauncherLog: () => call<S>('open_launcher_log'),
  openInstanceLog: (instanceId: S) =>
    call<S>('open_instance_log', { instanceId }),
  openInstanceDirectory: (instanceId: S) =>
    call<S>('open_instance_directory', { instanceId }),
  instanceRemoteLocation: (instanceId: S) =>
    call<T.InstanceLocation>('instance_remote_location', { instanceId }),
  hostDirectoryCommand: (hostId: S, path: S) =>
    call<S>('host_directory_command', { hostId, path }),
  openHomeDirectory: (homeId: S) => call<S>('open_home_directory', { homeId }),
  getLauncherVersion: async () =>
    isTauri ? (await import('@tauri-apps/api/app')).getVersion() : '0.0.1-rc.1',
  listPlugins: (h: S, profile: S, id?: S) =>
    call<T.PluginView>('list_plugins', {
      home_id: h,
      profile,
      instance_id: id ?? null,
    }),
  setBundleEnabled: (input: T.SetBundleEnabledInput) =>
    call<T.ChangeOutcome>('set_bundle_enabled', { input }),
  removeBundle: (input: T.RemoveBundleInput) =>
    call<T.ChangeOutcome>('remove_bundle', { input }),
  openInstanceTerminal: (instanceId: S) =>
    call<S>('open_instance_terminal', { instanceId }),
  onInstanceStatus: (cb: Listener<T.InstanceStatus>) =>
    sub('instance://status', 'subscribeMockInstanceStatus', cb),
  onTaskProgress: (cb: Listener<T.TaskProgress>) =>
    sub('task://progress', 'subscribeMockTaskProgress', cb),
  onTaskLog: (cb: Listener<T.TaskLog>) =>
    sub('task://log', 'subscribeMockTaskLog', cb),
}
