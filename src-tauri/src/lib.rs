mod app_menu;
mod applog;
mod commands;
mod config;
mod doctor;
mod launch;
mod launch_address;
mod native;
mod pathlink;
mod permissions;
mod plugins;
mod process;
mod profile;
mod proxy;
mod remote;
mod runtime;
mod ssh;
mod tasks;
mod tray;
mod tunnel;
mod update;
mod window_actions;
mod windows;

use config::{HostState, HostStatus};
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::{Duration, Instant};
use tauri::Manager;
use tokio::sync::{Mutex as AsyncMutex, OnceCell, OwnedMutexGuard};

pub(crate) fn pstr(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}
pub(crate) fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().into()
}
pub(crate) fn err<E: Display>(m: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{m}: {e}")
}
pub(crate) fn err2<E: Display>(m: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{m}：{e}")
}
pub(crate) fn ser<E: Display>(e: E) -> String {
    e.to_string()
}
pub(crate) fn warn<T, E: Display>(r: Result<T, E>, m: &str) {
    if let Err(e) = r {
        log_warn!("{m}：{e}");
    }
}
#[macro_export]
macro_rules! bail { ($($t:tt)*) => { return Err(format!($($t)*)) }; }
#[macro_export]
macro_rules! ensure { ($c:expr, $($t:tt)*) => { if !($c) { return Err(format!($($t)*)); } }; }
#[derive(Default)]
pub(crate) struct Connections(StdMutex<HashMap<String, Connection>>);
#[derive(Default)]
struct Connection {
    status: Option<HostStatus>,
    next_check: Option<Instant>,
    failures: usize,
    gate: Arc<AsyncMutex<()>>,
    probe: Option<Arc<Probe>>,
}
pub(crate) struct Probe {
    pub gate: Arc<AsyncMutex<()>>,
    pub result: OnceCell<Result<remote::ConnectionTest, String>>,
}
impl Connections {
    fn map(&self) -> MutexGuard<'_, HashMap<String, Connection>> {
        self.0.lock().unwrap()
    }
    pub fn status(&self, id: &str) -> Option<HostStatus> {
        self.map().get(id)?.status.clone()
    }
    pub fn observe(&self, id: &str, st: HostStatus) {
        self.map()
            .entry(id.into())
            .or_default()
            .observe(st, Instant::now());
    }
    pub fn forget(&self, id: &str) {
        self.map().remove(id);
    }
    pub fn resume(&self, id: &str) {
        let mut m = self.map();
        let e = m.entry(id.into()).or_default();
        (e.failures, e.next_check, e.status) = (0, None, Some(HostStatus::connecting()));
    }
    pub fn due(&self, id: &str) -> bool {
        self.map().get(id).is_none_or(|e| e.due(Instant::now()))
    }
    pub fn begin(&self, id: &str, imm: bool) -> Option<Arc<Probe>> {
        let mut m = self.map();
        let e = m.entry(id.into()).or_default();
        if !imm && !e.due(Instant::now()) {
            return None;
        }
        let p = e.probe.get_or_insert_with(|| {
            Arc::new(Probe {
                gate: e.gate.clone(),
                result: OnceCell::new(),
            })
        });
        Some(p.clone())
    }
    pub fn is_current(&self, id: &str, p: &Arc<Probe>) -> bool {
        let m = self.map();
        m.get(id)
            .and_then(|e| e.probe.as_ref())
            .is_some_and(|a| Arc::ptr_eq(a, p))
    }
    pub fn finish(&self, id: &str, p: &Arc<Probe>) {
        let mut m = self.map();
        if let Some(e) = m.get_mut(id) {
            if e.probe.as_ref().is_some_and(|a| Arc::ptr_eq(a, p)) {
                e.probe = None;
            }
        }
    }
    pub fn monitor(&self, id: &str) -> Option<OwnedMutexGuard<()>> {
        let mut m = self.map();
        let e = m.entry(id.into()).or_default();
        let un = e
            .status
            .as_ref()
            .is_some_and(|s| s.state == HostState::Unreachable);
        if e.probe.is_some() || un {
            return None;
        }
        e.gate.clone().try_lock_owned().ok()
    }
}
impl Connection {
    fn due(&self, now: Instant) -> bool {
        self.probe.is_none() && self.next_check.is_none_or(|n| now >= n)
    }
    fn observe(&mut self, st: HostStatus, now: Instant) {
        const RETRY: [u64; 6] = [5, 10, 20, 40, 80, 120];
        let delay = match st.state {
            HostState::Reachable => {
                self.failures = 0;
                Duration::from_secs(60)
            }
            HostState::Unreachable => {
                let i = self.failures.min(5);
                self.failures = i + 1;
                Duration::from_secs(RETRY[i])
            }
            HostState::Connecting => {
                self.status = Some(st);
                return;
            }
        };
        (self.next_check, self.status) = (Some(now + delay), Some(st));
    }
}
#[cfg(test)]
fn test_scratch_path(tag: &str) -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../tmp")
        .join(format!("dsh-{tag}-{}", uuid::Uuid::new_v4()))
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_support {
    use crate::config::{Config, DshHome, DshInstance, DshVersion, Host};
    use crate::ssh::HostTransport;
    use crate::AppState;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex as StdMutex};

    pub const REMOTE_DATA: &str = "/home/demo/.local/share/dsh-launcher";
    pub const REMOTE_HOME: &str = "/home/demo/.dsh";

    pub struct TempDir(pub PathBuf);
    impl TempDir {
        pub fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("dsh-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
            self.0.join(rel)
        }
        pub fn write(&self, rel: impl AsRef<Path>, body: impl AsRef<[u8]>) -> PathBuf {
            let p = self.0.join(rel);
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d).unwrap();
            }
            std::fs::write(&p, body).unwrap();
            p
        }
        pub fn write_exe(&self, rel: impl AsRef<Path>, body: &str) -> PathBuf {
            let p = self.write(rel, body);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        }
    }
    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn host(id: &str, target: &str, data_dir: Option<&str>) -> Host {
        Host {
            id: id.into(),
            display_name: "阿里云服务器".into(),
            ssh_target: target.into(),
            registry: None,
            extra_env: BTreeMap::new(),
            data_dir: data_dir.map(PathBuf::from),
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        }
    }
    pub fn home(id: &str, host_id: &str, path: impl Into<PathBuf>) -> DshHome {
        DshHome {
            id: id.into(),
            name: id.into(),
            path: path.into(),
            host_id: host_id.into(),
        }
    }
    pub fn version(id: &str, ver: &str, host_id: &str, dir: impl Into<PathBuf>) -> DshVersion {
        DshVersion {
            id: id.into(),
            version: ver.into(),
            dir: dir.into(),
            host_id: host_id.into(),
        }
    }
    pub fn instance(id: &str, host_id: &str, version_id: &str, home_id: &str) -> DshInstance {
        DshInstance {
            id: id.into(),
            name: id.into(),
            version_id: version_id.into(),
            home_id: home_id.into(),
            host_id: host_id.into(),
            env_overrides: BTreeMap::new(),
            default_profile: None,
            last_profile: None,
            port: None,
            launch_address_mode: None,
            launch_address_value: None,
        }
    }
    pub fn state_with(
        data_dir: PathBuf,
        cfg: Config,
        transport: Arc<dyn HostTransport>,
    ) -> AppState {
        AppState {
            config_path: data_dir.join("config.json"),
            data_dir,
            config: StdMutex::new(cfg),
            running: tokio::sync::Mutex::new(HashMap::new()),
            lifecycle: Default::default(),
            tasks: tokio::sync::Mutex::new(HashMap::new()),
            host_transport: transport,
            connections: Default::default(),
            remote_scan: StdMutex::new(HashSet::new()),
            forwards: Default::default(),
        }
    }
    pub fn state(cfg: Config) -> AppState {
        state_with(PathBuf::new(), cfg, crate::remote::testing::idle())
    }
}

pub struct AppState {
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub config: StdMutex<config::Config>,
    pub running: AsyncMutex<HashMap<String, process::RunningInstance>>,
    pub(crate) lifecycle: process::Lifecycle,
    pub tasks: AsyncMutex<HashMap<String, tasks::TaskInfo>>,
    pub host_transport: Arc<dyn ssh::HostTransport>,
    pub forwards: tunnel::Forwards,
    pub(crate) connections: Connections,
    pub remote_scan: StdMutex<HashSet<String>>,
}
type RunGuard<'a> = tokio::sync::MutexGuard<'a, HashMap<String, process::RunningInstance>>;
type TaskGuard<'a> = tokio::sync::MutexGuard<'a, HashMap<String, tasks::TaskInfo>>;
impl AppState {
    pub(crate) fn cfg(&self) -> MutexGuard<'_, config::Config> {
        self.config.lock().unwrap()
    }
    pub(crate) async fn run(&self) -> RunGuard<'_> {
        self.running.lock().await
    }
    pub(crate) async fn tasks(&self) -> TaskGuard<'_> {
        self.tasks.lock().await
    }
    pub(crate) fn tr(&self) -> &dyn ssh::HostTransport {
        &*self.host_transport
    }
    pub(crate) fn rem<'a>(&'a self, h: &'a ssh::RemoteHost) -> remote::Rem<'a> {
        remote::Rem(&*self.host_transport, h)
    }
    pub(crate) fn commit<T>(
        &self,
        f: impl FnOnce(&mut config::Config) -> Result<T, String>,
    ) -> Result<T, String> {
        config::commit(&self.config_path, &mut self.cfg(), f)
    }
    pub fn host_status(&self, hid: &str) -> Option<HostStatus> {
        self.connections.status(hid)
    }
    pub fn set_host_status(&self, hid: &str, st: HostStatus) {
        self.connections.observe(hid, st);
    }
    pub fn forget_host_status(&self, hid: &str) {
        self.connections.forget(hid);
    }
    pub fn host_unreachable_reason(&self, hid: &str) -> Option<String> {
        let s = self.host_status(hid)?;
        if s.state != HostState::Unreachable {
            return None;
        }
        let m = s
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        Some(m.unwrap_or("那台机器没有回应").into())
    }
    pub fn monitor_host(&self, hid: &str) -> Option<OwnedMutexGuard<()>> {
        let paused = self.cfg().paused_host_checks.contains(hid);
        if paused {
            None
        } else {
            self.connections.monitor(hid)
        }
    }
}
pub(crate) fn deep_link_from_args(args: &[String]) -> Option<String> {
    args.iter()
        .find(|a| a.starts_with("dsh-launcher://"))
        .cloned()
}
fn is_launch_deep_link(raw: &str) -> bool {
    reqwest::Url::parse(raw)
        .is_ok_and(|u| u.scheme() == "dsh-launcher" && u.host_str() == Some("launch"))
}
fn deliver_deep_link(app: &tauri::AppHandle, url: String) {
    crate::log_info!("收到启动器深链接");
    let silent = is_launch_deep_link(&url);
    let act = window_actions::WindowAction::DeepLink(url);
    if silent {
        app.state::<window_actions::WindowActions>().push(act);
        windows::ensure_main_hidden_if_created(app);
        window_actions::notify(app);
    } else {
        window_actions::show_and_enqueue(app, act);
    }
}
fn finish_shutdown(app: &tauri::AppHandle, code: i32, restart: bool) {
    if !app.state::<AppState>().lifecycle.begin_shutdown() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        process::kill_all(&app.state::<AppState>()).await;
        if restart {
            app.request_restart();
        } else {
            app.exit(code);
        }
    });
}
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let _rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(32)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
        .expect("error while building async runtime");
    tauri::async_runtime::set(_rt.handle().clone());
    tauri::Builder::default()
        .manage(window_actions::WindowActions::default())
        .plugin(tauri_plugin_single_instance::init(|app, argv, _| {
            let (link, h) = (deep_link_from_args(&argv), app.clone());
            let r = app.run_on_main_thread(move || match link {
                Some(u) => deliver_deep_link(&h, u),
                None => windows::show_or_create_main(&h),
            });
            warn(r, "处理单实例转发失败");
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .menu(app_menu::build_app_menu)
        .on_menu_event(app_menu::handle_menu_event)
        .setup(|app| {
            #[cfg(desktop)]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                warn(
                    app.deep_link().register("dsh-launcher"),
                    "注册 dsh-launcher:// 协议失败",
                );
                let h = app.handle().clone();
                app.deep_link().on_open_url(move |ev| {
                    for u in ev
                        .urls()
                        .into_iter()
                        .filter(|u| u.scheme() == "dsh-launcher")
                    {
                        deliver_deep_link(&h, u.to_string());
                    }
                });
            }
            if let Some(u) = deep_link_from_args(&std::env::args().collect::<Vec<_>>()) {
                if is_launch_deep_link(&u) {
                    if let Some(w) = app.get_webview_window("main") {
                        let _ = w.hide();
                    }
                }
                window_actions::enqueue(app.handle(), window_actions::WindowAction::DeepLink(u));
            }
            runtime::ensure_macos_paths();
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            let config_path = data_dir.join("config.json");
            let cfg = config::load_config(&config_path).map_err(std::io::Error::other)?;
            proxy::sync_from_settings(&cfg.settings);
            let lv = applog::parse_level(&cfg.settings.log_level).unwrap_or(applog::Level::Info);
            if let Err(e) = applog::init(&data_dir.join("logs"), lv) {
                eprintln!("dsh-launcher: 初始化运行日志失败: {e}");
            }
            let ver = env!("CARGO_PKG_VERSION");
            crate::log_info!("启动器已启动，版本 {ver}，数据目录 {}", data_dir.display());
            app.manage(AppState {
                config_path,
                data_dir,
                config: StdMutex::new(cfg),
                running: Default::default(),
                lifecycle: Default::default(),
                tasks: Default::default(),
                host_transport: Arc::new(ssh::SshTransport::new()),
                connections: Default::default(),
                remote_scan: Default::default(),
                forwards: Default::default(),
            });
            tray::build_tray(app.handle())?;
            process::begin_remote_scan(&app.state::<AppState>());
            let h = app.handle().clone();
            tauri::async_runtime::spawn(
                async move { process::adopt_surviving_instances(&h).await },
            );
            let h = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                process::adopt_surviving_remote_instances(&h).await
            });
            let h = app.handle().clone();
            tauri::async_runtime::spawn(async move { process::watch_remote_instances(&h).await });
            let h = app.handle().clone();
            tauri::async_runtime::spawn(async move { commands::watch_host_connections(&h).await });
            let h = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let b = runtime::refresh_toolchain_binding(&h.state(), false).await;
                let fmt = |t: Option<&config::BoundTool>| {
                    t.map_or_else(
                        || "未找到".into(),
                        |x| format!("{}（{}）", x.version, x.path.display()),
                    )
                };
                crate::log_info!(
                    "工具链绑定：node={}，pnpm={}",
                    fmt(b.node.as_ref()),
                    fmt(b.pnpm.as_ref())
                );
            });
            if let Some(w) = app.get_webview_window("main") {
                windows::attach_close_behavior(app.handle(), &w);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_hosts,
            commands::create_host,
            commands::update_host,
            commands::delete_host,
            commands::test_host_connection,
            commands::set_host_auto_connect,
            commands::list_ssh_aliases,
            commands::list_homes,
            commands::create_home,
            commands::default_dedicated_home_path,
            commands::remove_home,
            commands::list_versions,
            commands::fetch_available_versions,
            commands::fetch_github_versions,
            commands::remove_version,
            commands::set_version_path_link,
            tasks::start_install_version_task,
            tasks::list_tasks,
            tasks::remove_task,
            tasks::cancel_task,
            runtime::get_runtime_status,
            runtime::set_toolchain_override,
            commands::list_instances,
            commands::create_instance,
            commands::delete_instance,
            commands::update_instance,
            commands::list_profiles,
            commands::create_profile,
            commands::copy_profile,
            commands::rename_profile,
            commands::delete_profile,
            commands::start_instance,
            commands::preview_launch_address,
            commands::stop_instance,
            commands::restart_instance,
            commands::check_instance_health,
            commands::list_instance_status,
            commands::refresh_instance_status,
            commands::get_instance_address,
            commands::open_instance_window,
            commands::open_external,
            commands::open_launcher_directory,
            commands::open_launcher_log,
            commands::open_instance_log,
            commands::open_instance_directory,
            commands::instance_remote_location,
            commands::host_directory_command,
            commands::open_home_directory,
            commands::get_launcher_directory,
            permissions::full_disk_access_status,
            permissions::open_full_disk_access_settings,
            permissions::show_full_disk_access_drag_panel,
            permissions::close_full_disk_access_drag_panel,
            permissions::reveal_app_bundle,
            window_actions::peek_window_action,
            window_actions::acknowledge_window_action,
            commands::get_settings,
            commands::update_settings,
            commands::open_instance_terminal,
            update::check_launcher_update,
            update::download_launcher_update,
            update::restart_launcher_update,
            plugins::list_plugins,
            plugins::set_bundle_enabled,
            plugins::remove_bundle,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, ev| match ev {
            tauri::RunEvent::Reopen { .. } => windows::show_or_create_main(app),
            tauri::RunEvent::ExitRequested {
                code: None, api, ..
            } => api.prevent_exit(),
            tauri::RunEvent::ExitRequested {
                code: Some(code),
                api,
                ..
            } => {
                if !app.state::<AppState>().lifecycle.shutdown_finished() {
                    api.prevent_exit();
                    finish_shutdown(app, code, false);
                }
            }
            tauri::RunEvent::Exit => {
                tunnel::close_all_blocking(&app.state::<AppState>());
                update::relaunch_after_exit();
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deep_link_detection_works() {
        let args = vec!["bin".into(), "dsh-launcher://launch?id=i1".into()];
        assert_eq!(
            deep_link_from_args(&args).as_deref(),
            Some("dsh-launcher://launch?id=i1")
        );
        assert!(
            is_launch_deep_link("dsh-launcher://launch?id=i1")
                && !is_launch_deep_link("dsh-launcher://open?id=i1")
        );
    }

    #[test]
    fn backoff_and_probe_sharing_work() {
        let (mut e, now) = (Connection::default(), Instant::now());
        for d in [5, 10, 20, 40, 80, 120, 120] {
            e.observe(HostStatus::unreachable("off"), now);
            assert!(
                !e.due(now + Duration::from_secs(d - 1)) && e.due(now + Duration::from_secs(d))
            );
        }
        e.observe(HostStatus::reachable(), now);
        e.observe(HostStatus::unreachable("off"), now);
        assert!(e.due(now + Duration::from_secs(5)));

        let cs = Connections::default();
        let p = cs.begin("a", false).unwrap();
        assert!(Arc::ptr_eq(&p, &cs.begin("a", true).unwrap()));
        assert!(
            cs.begin("a", false).is_none()
                && cs.monitor("a").is_none()
                && cs.monitor("b").is_some()
        );
        cs.finish("a", &p);
        assert!(cs.monitor("a").is_some());
    }
}
