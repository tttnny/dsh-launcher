mod app_menu;
mod applog;
mod bounded_http;
mod commands;
mod config;
mod connections;
mod doctor;
mod icons;
mod launch;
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
mod toolchain;
mod tray;
mod tunnel;
mod update;
mod window_actions;
mod windows;

#[cfg(test)]
fn test_scratch_path(tag: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../tmp")
        .join(format!("dsh-{tag}-{}", uuid::Uuid::new_v4()))
}

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use tauri::Manager;

pub struct AppState {
    pub config_path: std::path::PathBuf,
    pub data_dir: std::path::PathBuf,
    pub config: StdMutex<config::Config>,
    pub running: tokio::sync::Mutex<HashMap<String, process::RunningInstance>>,
    pub(crate) lifecycle: process::Lifecycle,
    pub tasks: tokio::sync::Mutex<HashMap<String, tasks::TaskInfo>>,
    pub host_transport: Arc<dyn ssh::HostTransport>,
    pub forwards: tunnel::Forwards,
    pub(crate) connections: connections::Connections,
    pub remote_scan: StdMutex<std::collections::HashSet<String>>,
}

impl AppState {
    pub fn host_status(&self, host_id: &str) -> Option<config::HostStatus> {
        self.connections.status(host_id)
    }

    pub fn set_host_status(&self, host_id: &str, status: config::HostStatus) {
        self.connections.observe(host_id, status);
    }

    pub fn host_unreachable_reason(&self, host_id: &str) -> Option<String> {
        match self.host_status(host_id) {
            Some(status) if status.state == config::HostState::Unreachable => Some(
                status
                    .message
                    .map(|message| message.trim().to_string())
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| "那台机器没有回应".to_string()),
            ),
            _ => None,
        }
    }

    pub fn forget_host_status(&self, host_id: &str) {
        self.connections.forget(host_id);
    }

    pub fn monitor_host(&self, host_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let cfg = self.config.lock().unwrap();
        if cfg.paused_host_checks.contains(host_id) {
            return None;
        }
        self.connections.monitor(host_id)
    }
}

pub(crate) fn deep_link_from_args(args: &[String]) -> Option<String> {
    args.iter()
        .find(|a| a.starts_with("dsh-launcher://"))
        .cloned()
}

fn is_launch_deep_link(raw: &str) -> bool {
    reqwest::Url::parse(raw)
        .is_ok_and(|url| url.scheme() == "dsh-launcher" && url.host_str() == Some("launch"))
}

fn deliver_deep_link(app: &tauri::AppHandle, url: String) {
    crate::log_info!("收到启动器深链接");
    let silent = is_launch_deep_link(&url);
    let action = window_actions::WindowAction::DeepLink(url);
    if silent {
        app.state::<window_actions::WindowActions>().push(action);
        windows::ensure_main_hidden_if_created(app);
        window_actions::notify(app);
    } else {
        window_actions::show_and_enqueue(app, action);
    }
}

fn finish_shutdown(app: &tauri::AppHandle, code: i32, restart: bool) {
    let state = app.state::<AppState>();
    if !state.lifecycle.begin_shutdown() {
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
    tauri::Builder::default()
        .manage(window_actions::WindowActions::default())
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            let link = deep_link_from_args(&argv);
            let handle = app.clone();
            if let Err(e) = app.run_on_main_thread(move || match link {
                Some(url) => deliver_deep_link(&handle, url),
                None => windows::show_or_create_main(&handle),
            }) {
                crate::log_warn!("处理单实例转发失败：{e}");
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .menu(crate::app_menu::build_app_menu)
        .on_menu_event(crate::app_menu::handle_menu_event)
        .setup(|app| {
            #[cfg(desktop)]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                if let Err(e) = app.deep_link().register("dsh-launcher") {
                    crate::log_warn!("注册 dsh-launcher:// 协议失败: {e}");
                }
                let handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        if url.scheme() == "dsh-launcher" {
                            deliver_deep_link(&handle, url.to_string());
                        }
                    }
                });
            }
            if let Some(url) = deep_link_from_args(&std::env::args().collect::<Vec<_>>()) {
                if is_launch_deep_link(&url) {
                    if let Some(win) = app.get_webview_window("main") {
                        let _ = win.hide();
                    }
                }
                window_actions::enqueue(app.handle(), window_actions::WindowAction::DeepLink(url));
            }
            runtime::ensure_macos_paths();
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            let config_path = data_dir.join("config.json");
            let cfg = config::load_config(&config_path).map_err(std::io::Error::other)?;
            proxy::sync_from_settings(&cfg.settings);

            let log_level =
                applog::parse_level(&cfg.settings.log_level).unwrap_or(applog::Level::Info);
            if let Err(e) = applog::init(&data_dir.join("logs"), log_level) {
                eprintln!("dsh-launcher: 初始化运行日志失败: {e}");
            }
            crate::log_info!(
                "启动器已启动，版本 {}，数据目录 {}",
                env!("CARGO_PKG_VERSION"),
                data_dir.display()
            );

            app.manage(AppState {
                config_path,
                data_dir: data_dir.clone(),
                config: StdMutex::new(cfg),
                running: tokio::sync::Mutex::new(HashMap::new()),
                lifecycle: Default::default(),
                tasks: tokio::sync::Mutex::new(HashMap::new()),
                host_transport: Arc::new(ssh::SshTransport::new()),
                connections: Default::default(),
                remote_scan: StdMutex::new(std::collections::HashSet::new()),
                forwards: tunnel::Forwards::default(),
            });

            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let state = handle.state::<AppState>();
                    let binding = runtime::refresh_toolchain_binding(&state, false).await;
                    crate::log_info!(
                        "工具链绑定：node={}，pnpm={}",
                        binding
                            .node
                            .as_ref()
                            .map(|b| format!("{}（{}）", b.version, b.path.display()))
                            .unwrap_or_else(|| "未找到".to_string()),
                        binding
                            .pnpm
                            .as_ref()
                            .map(|b| format!("{}（{}）", b.version, b.path.display()))
                            .unwrap_or_else(|| "未找到".to_string()),
                    );
                });
            }

            tray::build_tray(app.handle())?;

            {
                let handle = app.handle().clone();
                let state = handle.state::<AppState>();
                crate::process::begin_remote_scan(&state);
                tauri::async_runtime::spawn(async move {
                    crate::process::adopt_surviving_instances(&handle).await;
                });
            }
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    crate::process::adopt_surviving_remote_instances(&handle).await;
                });
            }
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    crate::process::watch_remote_instances(&handle).await;
                });
            }
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    crate::commands::watch_host_connections(&handle).await;
                });
            }
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    icons::watch_pending_icon_cleanup(&handle).await;
                });
            }

            if let Some(win) = app.get_webview_window("main") {
                windows::attach_close_behavior(app.handle(), &win);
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
            icons::set_instance_icon,
            icons::clear_instance_icon,
            icons::read_instance_icon,
            icons::list_pending_icon_cleanup,
            icons::discard_pending_icon_cleanup,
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
        .run(|app_handle, event| match event {
            tauri::RunEvent::Reopen { .. } => {
                windows::show_or_create_main(app_handle);
            }
            tauri::RunEvent::ExitRequested {
                code: None, api, ..
            } => {
                api.prevent_exit();
            }
            tauri::RunEvent::ExitRequested {
                code: Some(code),
                api,
                ..
            } => {
                let state = app_handle.state::<AppState>();
                if !state.lifecycle.shutdown_finished() {
                    api.prevent_exit();
                    finish_shutdown(app_handle, code, false);
                }
            }
            tauri::RunEvent::Exit => {
                let state = app_handle.state::<AppState>();
                tunnel::close_all_blocking(&state);
                update::relaunch_after_exit();
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_link_detection_identifies_silent_launch_urls() {
        let args = vec![
            "dsh-launcher".to_string(),
            "--flag".to_string(),
            "dsh-launcher://launch?id=inst-1".to_string(),
        ];
        assert_eq!(
            deep_link_from_args(&args).as_deref(),
            Some("dsh-launcher://launch?id=inst-1")
        );
        assert!(is_launch_deep_link("dsh-launcher://launch?id=inst-1"));
        assert!(!is_launch_deep_link("dsh-launcher://open?id=inst-1"));
        assert!(!is_launch_deep_link("https://example.com/launch"));
        assert!(!is_launch_deep_link("not a url"));
    }
}
