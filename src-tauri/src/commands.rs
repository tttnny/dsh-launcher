use crate::config::{
    new_id, Config, DshHome, DshInstance, DshVersion, Host, HostStatus, LauncherSettings,
    RemoteVersion, SettingsPatch,
};
use crate::{process, AppState};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, State};

pub(crate) use crate::config::dedicated_home_path;

#[derive(Clone, Debug, serde::Serialize)]
pub struct HostView {
    #[serde(flatten)]
    pub host: Host,
    pub status: Option<HostStatus>,
    pub auto_connect: bool,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct HostInput {
    pub display_name: String,
    #[serde(default)]
    pub ssh_target: String,
    #[serde(default)]
    pub registry: Option<String>,
    #[serde(default)]
    pub extra_env: BTreeMap<String, String>,
    #[serde(default)]
    pub data_dir: Option<String>,
}

#[tauri::command]
pub fn list_hosts(state: State<'_, AppState>) -> Result<Vec<HostView>, String> {
    list_hosts_with_status(&state)
}

pub(crate) fn list_hosts_with_status(state: &AppState) -> Result<Vec<HostView>, String> {
    let cfg = state.config.lock().unwrap();
    Ok(cfg
        .hosts
        .iter()
        .map(|host| HostView {
            status: state.host_status(&host.id),
            auto_connect: !cfg.paused_host_checks.contains(&host.id),
            host: host.clone(),
        })
        .collect())
}

#[tauri::command]
pub fn create_host(state: State<'_, AppState>, input: HostInput) -> Result<Host, String> {
    create_host_record(&state, input)
}

pub(crate) fn create_host_record(state: &AppState, input: HostInput) -> Result<Host, String> {
    let host = Host {
        id: new_id("host"),
        display_name: checked_name(&input.display_name)?,
        ssh_target: checked_target(&input.ssh_target)?,
        registry: cleaned(input.registry),
        extra_env: input.extra_env,
        data_dir: cleaned_path(input.data_dir),
        builtin: false,
        toolchain: Default::default(),
        toolchain_overrides: Default::default(),
    };
    commit_config(state, |cfg| {
        check_unique_target(cfg, &host.id, &host.ssh_target)?;
        cfg.hosts.push(host.clone());
        Ok(host)
    })
}

#[tauri::command]
pub async fn update_host(
    state: State<'_, AppState>,
    id: String,
    input: HostInput,
) -> Result<Host, String> {
    update_host_record(&state, &id, input).await
}

async fn update_host_record(state: &AppState, id: &str, input: HostInput) -> Result<Host, String> {
    let _lifecycle = process::lock_lifecycle(state).await?;
    let name = checked_name(&input.display_name)?;
    let busy = state
        .tasks
        .lock()
        .await
        .values()
        .any(|task| task.host_id == id && task.holds_install_slot());
    let mut cfg = state.config.lock().unwrap();
    let pos = cfg
        .hosts
        .iter()
        .position(|h| h.id == id)
        .ok_or_else(|| format!("主机不存在: {id}"))?;
    let old = &cfg.hosts[pos];
    let mut updated = old.clone();
    updated.display_name = name;
    updated.registry = cleaned(input.registry);
    updated.extra_env = input.extra_env;
    if !old.builtin {
        updated.ssh_target = checked_target(&input.ssh_target)?;
        updated.data_dir = cleaned_path(input.data_dir);
    }
    let old_target = old.ssh_target.trim().to_string();
    let target_repaired = updated.ssh_target != old.ssh_target
        && crate::ssh::is_multiplex_option_repair(&old.ssh_target, &updated.ssh_target);
    if updated.ssh_target != old.ssh_target {
        if !target_repaired
            && cfg
                .pending_icon_cleanup
                .iter()
                .any(|item| item.host_id == id)
        {
            return Err("这台主机还有图标待清理。请等待清理完成，或在「实例」页移除清理记录后再修改 SSH 目标。".to_string());
        }
        check_unique_target(&cfg, id, &updated.ssh_target)?;
        let has_resources = cfg.versions.iter().any(|v| v.host_id == id)
            || cfg.homes.iter().any(|h| h.host_id == id)
            || cfg.instances.iter().any(|i| i.host_id == id)
            || old.toolchain.node.is_some()
            || old.toolchain.pnpm.is_some()
            || old.toolchain_overrides.node.is_some()
            || old.toolchain_overrides.pnpm.is_some();
        if busy || (has_resources && !target_repaired) {
            return Err("这台主机已有资源或正在安装。请为新的 SSH 目标添加一台主机。".to_string());
        }
    }
    let connection_changed = !old.same_connection_settings(&updated);
    if busy && connection_changed {
        return Err("安装进行中，暂时不能修改主机的连接设置。".to_string());
    }
    check_instance_data_dir(&cfg, old, updated.data_dir.as_deref())?;
    crate::config::commit(&state.config_path, &mut cfg, |next| {
        if target_repaired {
            for item in &mut next.pending_icon_cleanup {
                if item.host_id == id && item.ssh_target.as_deref() == Some(old_target.as_str()) {
                    item.ssh_target = Some(updated.ssh_target.clone());
                    item.last_error = None;
                }
            }
        }
        next.hosts[pos] = updated.clone();
        Ok(())
    })?;
    if connection_changed {
        state.forget_host_status(id);
        crate::runtime::forget_host_env(id);
    }
    Ok(updated)
}

fn check_instance_data_dir(cfg: &Config, host: &Host, next: Option<&Path>) -> Result<(), String> {
    if !host.builtin
        && host.data_dir.as_deref().is_some_and(Path::is_absolute)
        && host.data_dir.as_deref() != next
        && cfg
            .instances
            .iter()
            .any(|instance| instance.host_id == host.id)
    {
        return Err("这台主机仍有实例，修改数据目录会丢失停机查证所需的运行记录。请先删除这些实例，再修改数据目录。".to_string());
    }
    Ok(())
}

fn check_unique_target(cfg: &crate::config::Config, id: &str, target: &str) -> Result<(), String> {
    if let Some(existing) = cfg
        .hosts
        .iter()
        .find(|h| h.id != id && h.ssh_target.trim() == target)
    {
        return Err(format!(
            "已经有一台主机用这个 ssh 目标：{}",
            existing.display_name
        ));
    }
    Ok(())
}

pub(crate) async fn delete_host_record(state: &AppState, id: &str) -> Result<(), String> {
    let _lifecycle = process::lock_lifecycle(state).await?;
    if state
        .tasks
        .lock()
        .await
        .values()
        .any(|task| task.host_id == id && task.holds_install_slot())
    {
        return Err("安装进行中，暂时不能删除该主机。".to_string());
    }
    commit_config(state, |cfg| {
        let pos = cfg
            .hosts
            .iter()
            .position(|h| h.id == id)
            .ok_or_else(|| format!("主机不存在: {id}"))?;
        if cfg.hosts[pos].builtin {
            return Err("本机是内置的，不能删除".to_string());
        }
        if cfg
            .pending_icon_cleanup
            .iter()
            .any(|item| item.host_id == id)
        {
            return Err(
                "这台主机还有图标待清理。请等待清理完成，或在「实例」页移除清理记录后再删除主机。"
                    .to_string(),
            );
        }
        cfg.hosts.remove(pos);
        cfg.paused_host_checks.remove(id);
        let last_belongs_to_host = cfg.settings.last_instance_id.as_ref().is_some_and(|last| {
            cfg.instances
                .iter()
                .any(|i| &i.id == last && i.host_id == id)
        });
        if last_belongs_to_host {
            cfg.settings.last_instance_id = None;
        }
        cfg.instances.retain(|i| i.host_id != id);
        cfg.homes.retain(|h| h.host_id != id);
        cfg.versions.retain(|v| v.host_id != id);
        Ok(())
    })?;

    let released = crate::process::release_host_runs(state, id).await;
    crate::tunnel::withdraw_host(state, id).await;
    for instance_id in &released {
        crate::icons::forget_icon(instance_id);
    }
    crate::runtime::forget_host_env(id);
    state.forget_host_status(id);

    Ok(())
}

#[tauri::command]
pub async fn delete_host(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    delete_host_record(&state, &id).await?;
    crate::tray::rebuild_tray_menu(&app).await;
    Ok(())
}

#[tauri::command]
pub async fn test_host_connection(
    state: State<'_, AppState>,
    id: String,
) -> Result<crate::remote::ConnectionTest, String> {
    test_host_connection_for(&state, &id).await
}

pub(crate) async fn test_host_connection_for(
    state: &AppState,
    id: &str,
) -> Result<crate::remote::ConnectionTest, String> {
    probe_host(state, id, true)
        .await?
        .ok_or_else(|| "连接检测没有启动".to_string())
}

async fn probe_host(
    state: &AppState,
    id: &str,
    manual: bool,
) -> Result<Option<crate::remote::ConnectionTest>, String> {
    let (host, target, probe) = {
        let cfg = state.config.lock().unwrap();
        let host = crate::config::resolve_host(&cfg, Some(id))?.clone();
        if host.builtin {
            return Err("本机就在这台 Mac 上，不需要测试连接".to_string());
        }
        if !manual && cfg.paused_host_checks.contains(id) {
            return Ok(None);
        }
        let target = match crate::ssh::RemoteHost::of(&host, &state.data_dir) {
            Ok(target) => target,
            Err(error) => {
                if !manual {
                    state.set_host_status(id, HostStatus::unreachable(error.message.clone()));
                }
                return Err(error.message);
            }
        };
        let Some(probe) = state.connections.begin(id, manual) else {
            return Ok(None);
        };
        (host, target, probe)
    };
    let result = probe
        .result
        .get_or_init(|| async {
            let _checking = probe.gate.lock().await;
            if !state.connections.is_current(id, &probe) {
                return Err("主机连接设置已更新，请重新测试。".to_string());
            }
            if state.host_status(id).is_none() {
                state.set_host_status(id, HostStatus::connecting());
            }
            let configured = host.data_dir.as_ref().map(|dir| dir.to_string_lossy());
            let test = if manual || configured.is_none() {
                crate::remote::connection_test(
                    &*state.host_transport,
                    &target,
                    configured.as_deref(),
                )
                .await
            } else {
                crate::remote::probe_connection(&*state.host_transport, &target).await
            };
            let _lifecycle = process::lock_lifecycle(state).await?;
            if !state.connections.is_current(id, &probe) {
                return Err("主机连接设置已更新，请重新测试。".to_string());
            }
            if !manual && state.config.lock().unwrap().paused_host_checks.contains(id) {
                return Err("机器已停用".to_string());
            }
            publish_connection_test(state, &host, &test)?;
            Ok(test)
        })
        .await
        .clone();
    state.connections.finish(id, &probe);
    result.map(Some)
}

fn publish_connection_test(
    state: &AppState,
    snapshot: &Host,
    test: &crate::remote::ConnectionTest,
) -> Result<(), String> {
    let mut cfg = state.config.lock().unwrap();
    let id = &snapshot.id;
    let current = crate::config::resolve_host(&cfg, Some(id))?;
    if !snapshot.same_connection_settings(current) {
        return Err("主机连接设置或状态已更新，请重新测试。".to_string());
    }
    state.set_host_status(
        id,
        if test.ok {
            HostStatus::reachable()
        } else {
            HostStatus::unreachable(test.message.clone().unwrap_or_default())
        },
    );
    if test.ok {
        if let Some(dir) = test.data_dir.as_deref().map(Path::new) {
            if current.data_dir.as_deref() != Some(dir) {
                check_instance_data_dir(&cfg, current, Some(dir))?;
                crate::config::commit(&state.config_path, &mut cfg, |next| {
                    let host = next
                        .hosts
                        .iter_mut()
                        .find(|host| host.id == *id)
                        .ok_or_else(|| format!("主机不存在: {id}"))?;
                    host.data_dir = Some(dir.to_path_buf());
                    Ok(())
                })?;
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn set_host_auto_connect(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    let _lifecycle = process::lock_lifecycle(&state).await?;
    {
        let mut cfg = state.config.lock().unwrap();
        if crate::config::resolve_host(&cfg, Some(&id))?.builtin {
            return Err("本机不需要自动检测".to_string());
        }
        if enabled != cfg.paused_host_checks.contains(&id) {
            return Ok(());
        }
        crate::config::commit(&state.config_path, &mut cfg, |next| {
            if enabled {
                next.paused_host_checks.remove(&id);
            } else {
                next.paused_host_checks.insert(id.clone());
            }
            Ok(())
        })?;
        if enabled {
            state.connections.resume(&id);
        }
    }
    drop(_lifecycle);
    let _ = app.emit("host://status", ());
    crate::tray::rebuild_tray_menu(&app).await;
    if enabled {
        tauri::async_runtime::spawn(run_automatic_probe(app, id));
    }
    Ok(())
}

async fn run_automatic_probe<R: tauri::Runtime>(app: AppHandle<R>, id: String) {
    let state = app.state::<AppState>();
    let was_reachable = state
        .host_status(&id)
        .is_some_and(|status| status.state == crate::config::HostState::Reachable);
    let result = probe_host(&state, &id, false).await;
    if !matches!(result, Ok(None)) {
        let _ = app.emit("host://status", ());
    }
    if !was_reachable && matches!(result, Ok(Some(test)) if test.ok) {
        process::scan_remote_host(&app, &id).await;
    }
}

pub(crate) async fn watch_host_connections<R: tauri::Runtime>(app: &AppHandle<R>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let state = app.state::<AppState>();
        let due: Vec<_> = {
            let cfg = state.config.lock().unwrap();
            cfg.hosts
                .iter()
                .filter(|host| !host.builtin && !cfg.paused_host_checks.contains(&host.id))
                .filter(|host| state.connections.due(&host.id))
                .map(|host| host.id.clone())
                .collect()
        };
        for id in due {
            tauri::async_runtime::spawn(run_automatic_probe(app.clone(), id));
        }
    }
}

#[tauri::command]
pub fn list_ssh_aliases() -> Result<Vec<crate::ssh::SshAlias>, String> {
    crate::ssh::ssh_aliases()
}

fn checked_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("主机的显示名不能为空".to_string());
    }
    Ok(name.to_string())
}

fn checked_target(raw: &str) -> Result<String, String> {
    let target = raw.trim();
    crate::ssh::validate_target(target).map_err(|error| error.message)?;
    Ok(target.to_string())
}

fn cleaned(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn cleaned_path(value: Option<String>) -> Option<std::path::PathBuf> {
    cleaned(value).map(std::path::PathBuf::from)
}

#[tauri::command]
pub async fn list_homes(
    state: State<'_, AppState>,
    host_id: Option<String>,
    registered_only: Option<bool>,
) -> Result<Vec<DshHome>, String> {
    if registered_only.unwrap_or(false) {
        return list_registered_homes(&state, host_id.as_deref());
    }
    list_homes_for(&state, host_id.as_deref()).await
}

pub(crate) async fn list_homes_for(
    state: &AppState,
    host_id: Option<&str>,
) -> Result<Vec<DshHome>, String> {
    let (host, target) = crate::runtime::env_host(state, host_id)?;
    if let crate::runtime::EnvHost::Remote(target) = &target {
        let _ = adopt_user_dsh_home(state, &host, target).await;
    }
    list_registered_homes(state, Some(&host.id))
}

fn list_registered_homes(state: &AppState, host_id: Option<&str>) -> Result<Vec<DshHome>, String> {
    let cfg = state.config.lock().unwrap();
    let host = crate::config::resolve_host(&cfg, host_id)?;
    Ok(cfg
        .homes
        .iter()
        .filter(|h| h.host_id == host.id)
        .cloned()
        .collect())
}

async fn adopt_user_dsh_home(
    state: &AppState,
    host: &Host,
    target: &crate::ssh::RemoteHost,
) -> Result<(), String> {
    let answer = crate::remote::user_home(&*state.host_transport, target)
        .await
        .map_err(|e| e.to_string())?;
    if !answer.exists || answer.dsh_home.is_empty() {
        return Ok(());
    }
    let home = DshHome {
        id: crate::config::user_dsh_home_id(host),
        name: crate::config::USER_DSH_HOME_NAME.to_string(),
        path: std::path::PathBuf::from(&answer.dsh_home),
        host_id: host.id.clone(),
    };
    let _lifecycle = process::lock_lifecycle(state).await?;
    let mut cfg = state.config.lock().unwrap();
    let current = crate::config::resolve_host(&cfg, Some(&host.id))?;
    if !host.same_connection_settings(current) {
        return Err("主机连接设置已更新，请重新读取 DSH_HOME。".to_string());
    }
    if cfg
        .homes
        .iter()
        .any(|h| h.host_id == host.id && host.paths_equal(&h.path, &home.path))
    {
        return Ok(());
    }
    crate::config::commit(&state.config_path, &mut cfg, |next| {
        next.homes.push(home);
        Ok(())
    })
}

#[tauri::command]
pub async fn create_home(
    state: State<'_, AppState>,
    name: String,
    path: String,
    host_id: Option<String>,
) -> Result<DshHome, String> {
    create_home_record_in(&state, &name, &path, host_id.as_deref()).await
}

pub(crate) async fn create_home_record_in(
    state: &AppState,
    name: &str,
    path: &str,
    host_id: Option<&str>,
) -> Result<DshHome, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("名称不能为空".to_string());
    }

    let _lifecycle = process::lock_lifecycle(state).await?;
    let (host, target) = crate::runtime::env_host(state, host_id)?;
    let path = match target {
        crate::runtime::EnvHost::Local => {
            let path = crate::config::normalize_dir_path(path)?;
            std::fs::create_dir_all(&path).map_err(|e| format!("创建目录失败: {e}"))?;
            path
        }
        crate::runtime::EnvHost::Remote(target) => {
            let resolved = crate::remote::ensure_home_path(&*state.host_transport, &target, path)
                .await
                .map_err(|e| e.to_string())?;
            std::path::PathBuf::from(resolved)
        }
    };

    let mut cfg = state.config.lock().unwrap();
    if let Some(existing) = cfg
        .homes
        .iter()
        .find(|h| h.host_id == host.id && host.paths_equal(&h.path, &path))
    {
        return Ok(existing.clone());
    }

    let home = DshHome {
        id: new_id("h"),
        name: name.to_string(),
        path,
        host_id: host.id,
    };
    crate::config::commit(&state.config_path, &mut cfg, |next| {
        next.homes.push(home.clone());
        Ok(home)
    })
}

#[tauri::command]
pub fn default_dedicated_home_path(
    state: State<'_, AppState>,
    name: String,
    host_id: Option<String>,
) -> Result<String, String> {
    let cfg = state.config.lock().unwrap();
    let host = crate::config::resolve_host(&cfg, host_id.as_deref())?;
    Ok(host
        .dedicated_home_path(&state.data_dir, &name)?
        .to_string_lossy()
        .to_string())
}

fn remove_local_version_dir(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("删除目录 {} 失败: {e}", path.display())),
    }
}

fn same_home_for_removal(host: &Host, a: &Path, b: &Path) -> bool {
    if host.paths_equal(a, b) {
        return true;
    }
    #[cfg(unix)]
    if host.builtin {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    false
}

fn dedicated_home_users<'a>(
    cfg: &'a Config,
    host: &'a Host,
    version_id: &'a str,
    dedicated: &'a Path,
) -> impl Iterator<Item = &'a DshInstance> + 'a {
    cfg.instances.iter().filter(move |instance| {
        instance.host_id == host.id
            && instance.version_id != version_id
            && cfg.homes.iter().any(|home| {
                home.host_id == host.id
                    && home.id == instance.home_id
                    && same_home_for_removal(host, &home.path, dedicated)
            })
    })
}

#[tauri::command]
pub async fn remove_home(
    state: State<'_, AppState>,
    id: String,
    host_id: Option<String>,
) -> Result<(), String> {
    let _lifecycle = process::lock_lifecycle(&state).await?;
    remove_home_record(&state, &id, host_id.as_deref())
}

pub(crate) fn remove_home_record(
    state: &AppState,
    id: &str,
    host_id: Option<&str>,
) -> Result<(), String> {
    commit_config(state, |cfg| {
        let host = crate::config::resolve_host(cfg, host_id)?.id.clone();
        if cfg.instances.iter().any(|i| i.home_id == id) {
            return Err("该 DSH_HOME 仍被实例引用，无法删除".to_string());
        }
        let before = cfg.homes.len();
        cfg.homes.retain(|h| !(h.id == id && h.host_id == host));
        if cfg.homes.len() == before {
            return Err("该主机下没有这个 DSH_HOME".to_string());
        }
        Ok(())
    })
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct DshVersionView {
    pub id: String,
    pub version: String,
    pub dir: std::path::PathBuf,
    pub dedicated_home: String,
    pub dedicated_home_users: Vec<String>,
    pub host_id: String,
    pub bin_ready: bool,
    pub path_linked: bool,
}

#[tauri::command]
pub async fn list_versions(
    state: State<'_, AppState>,
    host_id: Option<String>,
) -> Result<Vec<DshVersionView>, String> {
    list_versions_for(&state, host_id.as_deref()).await
}

#[tauri::command]
pub async fn set_version_path_link(
    state: State<'_, AppState>,
    id: Option<String>,
    host_id: Option<String>,
) -> Result<(), String> {
    let home = crate::pathlink::home_dir().ok();
    set_version_path_link_at(&state, home.as_deref(), id, host_id.as_deref()).await
}

pub(crate) async fn set_version_path_link_at(
    state: &AppState,
    home: Option<&std::path::Path>,
    id: Option<String>,
    host_id: Option<&str>,
) -> Result<(), String> {
    let _lifecycle = process::lock_lifecycle(state).await?;
    let (host, versions) = {
        let cfg = state.config.lock().unwrap();
        let host = crate::config::resolve_host(&cfg, host_id)?.clone();
        let versions = cfg
            .versions
            .iter()
            .filter(|v| v.host_id == host.id)
            .cloned()
            .collect::<Vec<_>>();
        (host, versions)
    };
    let dirs: Vec<String> = versions
        .iter()
        .map(|v| v.dir.to_string_lossy().to_string())
        .collect();
    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();

    let version = match &id {
        Some(id) => Some(
            versions
                .iter()
                .find(|v| &v.id == id)
                .ok_or_else(|| "版本不存在".to_string())?,
        ),
        None => None,
    };
    if let (Some(version), true) = (version, host.builtin) {
        if !crate::launch::version_bin_ready(&version.dir) {
            return Err(format!(
                "DSH {} 的启动文件不在，先把它装好再登记",
                version.version
            ));
        }
    }

    if host.builtin {
        let home = home.ok_or_else(|| "读不到本机的 HOME，无法定位 ~/.local/bin".to_string())?;
        let paths: Vec<&std::path::Path> = versions.iter().map(|v| v.dir.as_path()).collect();
        return match version {
            Some(version) => crate::pathlink::register(home, &version.dir, &paths),
            None => crate::pathlink::unregister(home, &paths),
        };
    }

    let target = crate::ssh::RemoteHost::of(&host, &state.data_dir).map_err(|e| e.message)?;
    let dir = version.map(|v| v.dir.to_string_lossy().to_string());
    crate::remote::path_link(
        &*state.host_transport,
        &target,
        if version.is_some() {
            "register"
        } else {
            "unregister"
        },
        dir.as_deref(),
        &dirs,
    )
    .await
    .map_err(|e| e.to_string())
}

async fn unlink_version_registration(
    state: &AppState,
    host: &Host,
    local_home: Option<&Path>,
    version_dir: &std::path::Path,
    versions: &[std::path::PathBuf],
) -> Result<(), String> {
    let dir = version_dir.to_string_lossy().to_string();
    if host.builtin {
        if let Some(home) = local_home {
            crate::pathlink::unlink_version(home, version_dir)?;
        }
        return Ok(());
    }
    let target = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
    let dirs: Vec<String> = versions
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    crate::remote::path_link(&*state.host_transport, &target, "unlink", Some(&dir), &dirs)
        .await
        .map_err(|e| format!("删除远端版本 {dir} 的 dsh 登记失败：{e}"))
}

pub(crate) async fn list_versions_for(
    state: &AppState,
    host_id: Option<&str>,
) -> Result<Vec<DshVersionView>, String> {
    let home = crate::pathlink::home_dir().ok();
    list_versions_for_at(state, host_id, home.as_deref()).await
}

pub(crate) async fn list_versions_for_at(
    state: &AppState,
    host_id: Option<&str>,
    home: Option<&std::path::Path>,
) -> Result<Vec<DshVersionView>, String> {
    let (host, data_dir, mut listed) = {
        let cfg = state.config.lock().unwrap();
        let host = crate::config::resolve_host(&cfg, host_id)?.clone();
        let data_dir = host.data_dir(&state.data_dir)?;
        let listed: Vec<DshVersionView> = cfg
            .versions
            .iter()
            .filter(|v| v.host_id == host.id)
            .map(|v| {
                let dedicated = dedicated_home_path(&data_dir, &v.version);
                DshVersionView {
                    id: v.id.clone(),
                    version: v.version.clone(),
                    dir: v.dir.clone(),
                    dedicated_home: as_text(&dedicated),
                    dedicated_home_users: dedicated_home_users(&cfg, &host, &v.id, &dedicated)
                        .map(|instance| instance.name.clone())
                        .collect(),
                    host_id: v.host_id.clone(),
                    bin_ready: false,
                    path_linked: false,
                }
            })
            .collect();
        (host, data_dir, listed)
    };

    if host.builtin {
        for view in &mut listed {
            view.bin_ready = crate::launch::version_bin_ready(&view.dir);
        }
        let linked = home.and_then(|home| {
            let state = crate::pathlink::inspect(home);
            let dirs: Vec<&std::path::Path> = listed.iter().map(|v| v.dir.as_path()).collect();
            crate::pathlink::linked_to(&state, &dirs)
        });
        if let Some(linked) = linked {
            for view in &mut listed {
                view.path_linked = crate::config::paths_equal(&view.dir, &linked);
            }
        }
        return Ok(listed);
    }

    let target = crate::ssh::RemoteHost::of(&host, &state.data_dir).map_err(|e| e.message)?;
    let versions_dir = data_dir.join("versions");
    let known: Vec<String> = listed
        .iter()
        .map(|v| v.dir.to_string_lossy().to_string())
        .collect();
    let known: Vec<&str> = known.iter().map(String::as_str).collect();
    let on_machine = crate::remote::installed_versions(
        &*state.host_transport,
        &target,
        &versions_dir.to_string_lossy(),
        &known,
    )
    .await
    .map_err(|e| e.to_string())?;

    for view in &mut listed {
        if let Some(found) = on_machine.versions.iter().find(|f| f.name == view.version) {
            view.dir = std::path::PathBuf::from(&found.dir);
            view.bin_ready = found.bin_ready;
        }
    }

    let linked = match on_machine.link.state.as_str() {
        "symlink" | "script" => Some(std::path::PathBuf::from(&on_machine.link.target)),
        _ => None,
    };
    for view in &mut listed {
        view.path_linked = linked.as_ref().is_some_and(|linked| {
            host.paths_equal(&view.dir, linked)
                || linked
                    .strip_prefix(&view.dir)
                    .map(|rest| !rest.as_os_str().is_empty())
                    .unwrap_or(false)
        });
    }
    Ok(listed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionsSource {
    Local { registry: Option<String> },
    Remote { registry: String },
}

pub fn versions_source(host: &Host) -> VersionsSource {
    let registry = host
        .registry
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_string);
    if host.builtin {
        return VersionsSource::Local { registry };
    }
    match registry {
        Some(registry) => VersionsSource::Remote { registry },
        None => VersionsSource::Local { registry: None },
    }
}

#[derive(serde::Deserialize)]
struct NpmListings {
    versions: Vec<String>,
    #[serde(default)]
    time: BTreeMap<String, serde_json::Value>,
}

fn versions_from_npm(listings: serde_json::Value) -> Result<Vec<RemoteVersion>, String> {
    let listings = match listings {
        serde_json::Value::Array(mut items) if items.len() == 1 => items.remove(0),
        value => value,
    };
    let NpmListings { versions, mut time } =
        serde_json::from_value(listings).map_err(|e| format!("解析 npm 版本列表失败: {e}"))?;
    Ok(versions
        .into_iter()
        .map(|version| RemoteVersion {
            released_at: time
                .remove(&version)
                .and_then(|value| value.as_str().map(str::to_owned)),
            version,
            source: None,
        })
        .collect())
}

#[tauri::command]
pub async fn fetch_available_versions(
    state: State<'_, AppState>,
    host_id: Option<String>,
) -> Result<Vec<RemoteVersion>, String> {
    let host = {
        let cfg = state.config.lock().unwrap();
        crate::config::resolve_host(&cfg, host_id.as_deref())?.clone()
    };
    let listings = match versions_source(&host) {
        VersionsSource::Local { registry } => {
            let registry = registry.or_else(crate::toolchain::registry_mirror);
            let json = run_npm_view(&state, &["versions", "time"], registry.as_deref()).await?;
            serde_json::from_str(&json).map_err(|e| format!("解析 npm 版本列表失败: {e}"))?
        }
        VersionsSource::Remote { registry } => {
            let target =
                crate::ssh::RemoteHost::of(&host, &state.data_dir).map_err(|e| e.message)?;
            crate::remote::available_versions(&*state.host_transport, &target, &registry)
                .await
                .map_err(|e| e.to_string())?
        }
    };
    versions_from_npm(listings)
}

#[tauri::command]
pub async fn fetch_github_versions() -> Result<Vec<RemoteVersion>, String> {
    let result = fetch_github_tag_versions().await;
    if let Err(e) = &result {
        crate::log_warn!("获取 GitHub dsh-v* 标签失败，忽略: {e}");
    }
    result
}

pub(crate) const DSH_REPO: &str = "deepseek-ai/deepseek-harness";

fn parse_github_releases(doc: &serde_json::Value) -> Vec<RemoteVersion> {
    let mut out = Vec::new();
    let Some(arr) = doc.as_array() else {
        return out;
    };
    for rel in arr {
        if rel.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let Some(tag) = rel.get("tag_name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(version) = tag.strip_prefix("dsh-v") else {
            continue;
        };
        if !crate::tasks::valid_version_string(version) {
            crate::log_warn!("忽略格式异常的 GitHub 标签: {tag}");
            continue;
        }
        out.push(RemoteVersion {
            version: version.to_string(),
            released_at: rel
                .get("published_at")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            source: Some("github".to_string()),
        });
    }
    out
}

async fn fetch_github_tag_versions() -> Result<Vec<RemoteVersion>, String> {
    let url = crate::plugins::github_api_url(&format!("/repos/{DSH_REPO}/releases?per_page=100"));
    let doc = crate::plugins::fetch_json(&url, 8 * 1024 * 1024).await?;
    Ok(parse_github_releases(&doc))
}

pub(crate) async fn run_npm_view(
    state: &AppState,
    fields: &[&str],
    registry: Option<&str>,
) -> Result<String, String> {
    let mut cmd = crate::runtime::local_npm_command(state).await?;
    crate::proxy::apply_to_command(&mut cmd)?;
    cmd.args(["view", "@deepseek-ai/dsh"])
        .args(fields)
        .arg("--json");
    if let Some(registry) = registry {
        cmd.args(["--registry", registry]);
    }
    let output = crate::process::hide_console(&mut cmd)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("npm 执行失败: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "npm view 失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub(crate) fn npm_version_list(raw: &str) -> Result<Vec<String>, String> {
    serde_json::from_str(raw).map_err(|e| format!("解析版本列表失败: {e}"))
}

#[tauri::command]
pub async fn remove_version(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    host_id: Option<String>,
    expected_dedicated_home: Option<String>,
    keep_dedicated_home: Option<bool>,
) -> Result<(), String> {
    remove_version_in(
        &app,
        &state,
        &id,
        host_id.as_deref(),
        expected_dedicated_home.as_deref(),
        keep_dedicated_home.unwrap_or(false),
    )
    .await
}

async fn remove_version_in<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    id: &str,
    host_id: Option<&str>,
    expected_home: Option<&str>,
    keep_home: bool,
) -> Result<(), String> {
    let _lifecycle = process::lock_lifecycle(state).await?;
    let removal = {
        let cfg = state.config.lock().unwrap();
        VersionRemoval::prepare(&cfg, &state.data_dir, id, host_id, expected_home, keep_home)?
    };
    let conflicting_install = state.tasks.lock().await.values().any(|task| {
        task.holds_install_slot()
            && task.host_id == removal.host.id
            && (task.version == removal.version.version
                || removal
                    .home
                    .as_ref()
                    .zip(task.reserved_home_path.as_ref())
                    .is_some_and(|(home, reserved)| {
                        same_home_for_removal(&removal.host, home, reserved)
                    }))
    });
    if conflicting_install {
        return Err(
            "有安装任务正在使用这个版本或 DSH_HOME，请等安装任务结束后再删除版本。".to_string(),
        );
    }
    for id in &removal.instance_ids {
        process::stop_instance_for_removal(app, state, &removal.host.id, id)
            .await
            .map_err(|e| format!("无法确认实例 {id} 已停止，保留版本记录：{e}"))?;
    }
    let local_home = removal
        .host
        .builtin
        .then(|| crate::pathlink::home_dir().ok())
        .flatten();
    let pending_icons = removal.finish(state, local_home.as_deref()).await?;
    drop(_lifecycle);
    if !pending_icons.is_empty() {
        let _icon_files = state.lifecycle.icon_files.lock().await;
        for icon in &pending_icons {
            if let Some(warning) = crate::icons::cleanup_warning_locked(state, Some(icon)).await {
                crate::log_warn!("{warning}");
            }
        }
    }
    crate::tray::rebuild_tray_menu(app).await;
    Ok(())
}

struct VersionRemoval {
    host: Host,
    data_dir: PathBuf,
    version: DshVersion,
    version_dirs: Vec<PathBuf>,
    instance_ids: Vec<String>,
    home: Option<PathBuf>,
    home_ids: Vec<String>,
}

impl VersionRemoval {
    fn prepare(
        cfg: &Config,
        launcher_dir: &Path,
        id: &str,
        host_id: Option<&str>,
        expected_home: Option<&str>,
        keep_home: bool,
    ) -> Result<Self, String> {
        let host = crate::config::resolve_host(cfg, host_id)?.clone();
        let data_dir = host.data_dir(launcher_dir)?;
        let version = cfg
            .versions
            .iter()
            .find(|v| v.id == id && v.host_id == host.id)
            .cloned()
            .ok_or_else(|| "版本不存在".to_string())?;
        let dedicated = dedicated_home_path(&data_dir, &version.version);
        if expected_home.is_some_and(|expected| Path::new(expected) != dedicated) {
            return Err("版本的专属数据目录路径已改变，请刷新列表后重新确认删除。".to_string());
        }
        let home = (!keep_home
            && dedicated_home_users(cfg, &host, id, &dedicated)
                .next()
                .is_none())
        .then_some(dedicated);
        let home_ids = cfg
            .homes
            .iter()
            .filter(|h| {
                h.host_id == host.id && home.as_ref().is_some_and(|p| host.paths_equal(&h.path, p))
            })
            .map(|h| h.id.clone())
            .collect();
        let version_dirs = cfg
            .versions
            .iter()
            .filter(|v| v.host_id == host.id)
            .map(|v| v.dir.clone())
            .collect();
        let instance_ids = cfg
            .instances
            .iter()
            .filter(|i| i.host_id == host.id && i.version_id == id)
            .map(|i| i.id.clone())
            .collect();
        Ok(Self {
            host,
            data_dir,
            version,
            version_dirs,
            instance_ids,
            home,
            home_ids,
        })
    }

    async fn finish(
        &self,
        state: &AppState,
        local_home: Option<&Path>,
    ) -> Result<Vec<crate::config::PendingIconCleanup>, String> {
        let home = self.home.as_deref().filter(|path| {
            let cfg = state.config.lock().unwrap();
            let unused = dedicated_home_users(&cfg, &self.host, &self.version.id, path)
                .next()
                .is_none();
            unused
        });
        let paths: Vec<&Path> = std::iter::once(self.version.dir.as_path())
            .chain(home)
            .collect();
        if !self.host.builtin {
            check_remote_version_dirs(&self.data_dir, &paths)?;
        }
        unlink_version_registration(
            state,
            &self.host,
            local_home,
            &self.version.dir,
            &self.version_dirs,
        )
        .await
        .map_err(|e| format!("撤销 dsh 登记失败，保留版本记录，可重试：{e}"))?;
        let result = if self.host.builtin {
            paths
                .iter()
                .try_for_each(|path| remove_local_version_dir(path))
        } else {
            remove_remote_version_dirs(state, &self.host, &paths).await
        };
        result.map_err(|e| format!("删除版本未完成，保留版本记录，可重试：{e}"))?;
        let pending_icons = commit_config(state, |cfg| {
            let pending_icons: Vec<_> = cfg
                .instances
                .iter()
                .filter(|instance| self.instance_ids.contains(&instance.id))
                .filter_map(|instance| crate::icons::instance_icon_path(cfg, instance))
                .map(|path| crate::config::PendingIconCleanup::new(&self.host, path))
                .collect();
            for icon in &pending_icons {
                icon.enqueue(cfg);
            }
            cfg.instances.retain(|i| !self.instance_ids.contains(&i.id));
            if cfg
                .settings
                .last_instance_id
                .as_ref()
                .is_some_and(|id| self.instance_ids.contains(id))
            {
                cfg.settings.last_instance_id = None;
            }
            cfg.versions
                .retain(|v| v.id != self.version.id || v.host_id != self.host.id);
            if home.is_some() {
                cfg.homes
                    .retain(|h| h.host_id != self.host.id || !self.home_ids.contains(&h.id));
            }
            Ok(pending_icons)
        })
        .map_err(|e| format!("目录已清理，但保存版本删除结果失败，可重试：{e}"))?;
        for id in &self.instance_ids {
            crate::icons::forget_icon(id);
        }
        Ok(pending_icons)
    }
}

async fn remove_remote_version_dirs(
    state: &AppState,
    host: &Host,
    paths: &[&Path],
) -> Result<(), String> {
    let target = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
    for path in paths {
        crate::remote::remove_dir(&*state.host_transport, &target, &as_text(path))
            .await
            .map_err(|e| format!("删除远端目录 {} 失败：{e}", path.display()))?;
    }
    Ok(())
}

fn check_remote_version_dirs(data_dir: &Path, paths: &[&Path]) -> Result<(), String> {
    if let Some(path) = paths
        .iter()
        .find(|path| !crate::tasks::inside(data_dir, path))
    {
        return Err(format!(
            "拒绝删除远端启动器数据目录 {} 之外的路径 {}",
            data_dir.display(),
            path.display()
        ));
    }
    Ok(())
}

#[derive(Debug, serde::Serialize)]
pub struct DshInstanceView {
    #[serde(flatten)]
    instance: DshInstance,
    version_name: Option<String>,
}

#[tauri::command]
pub fn list_instances(
    state: State<'_, AppState>,
    host_id: Option<String>,
    all_hosts: Option<bool>,
) -> Result<Vec<DshInstanceView>, String> {
    list_instances_for(&state, host_id.as_deref(), all_hosts.unwrap_or(false))
}

pub(crate) fn list_instances_for(
    state: &AppState,
    host_id: Option<&str>,
    all_hosts: bool,
) -> Result<Vec<DshInstanceView>, String> {
    let cfg = state.config.lock().unwrap();
    let host = if all_hosts {
        None
    } else {
        Some(crate::config::resolve_host(&cfg, host_id)?)
    };
    Ok(cfg
        .instances
        .iter()
        .filter(|instance| host.is_none_or(|host| instance.host_id == host.id))
        .map(|instance| DshInstanceView {
            instance: instance.clone(),
            version_name: cfg
                .versions
                .iter()
                .find(|v| v.id == instance.version_id && v.host_id == instance.host_id)
                .map(|v| v.version.clone()),
        })
        .collect())
}

#[tauri::command]
pub async fn create_instance(
    state: State<'_, AppState>,
    name: String,
    version_id: String,
    home_id: String,
    host_id: Option<String>,
) -> Result<DshInstance, String> {
    create_instance_in(&state, &name, &version_id, &home_id, host_id.as_deref()).await
}

pub(crate) async fn create_instance_in(
    state: &AppState,
    name: &str,
    version_id: &str,
    home_id: &str,
    host_id: Option<&str>,
) -> Result<DshInstance, String> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("实例名称不能为空".to_string());
    }
    let _lifecycle = process::lock_lifecycle(state).await?;
    let (host, version, home) = {
        let cfg = state.config.lock().unwrap();
        let host = crate::config::resolve_host(&cfg, host_id)?.clone();
        if cfg
            .instances
            .iter()
            .any(|i| i.name == name && i.host_id == host.id)
        {
            return Err("同名实例已存在".to_string());
        }
        let Some(version) = cfg.versions.iter().find(|v| v.id == version_id).cloned() else {
            return Err("DSH 版本不存在".to_string());
        };
        if version.host_id != host.id {
            return Err("DSH 版本不属于该主机".to_string());
        }
        let Some(home) = cfg.homes.iter().find(|h| h.id == home_id).cloned() else {
            return Err("DSH_HOME 不存在".to_string());
        };
        if home.host_id != host.id {
            return Err("DSH_HOME 不属于该主机".to_string());
        }
        (host, version, home)
    };

    if !host.builtin && home.id != crate::config::user_dsh_home_id(&host) {
        crate::process::ensure_remote_web_profile_template(state, &host, &version, &home.path)
            .await?;
    }

    let inst = DshInstance {
        id: new_id("i"),
        name,
        version_id: version_id.to_string(),
        home_id: home_id.to_string(),
        host_id: host.id,
        env_overrides: Default::default(),
        default_profile: None,
        last_profile: None,
        icon: None,
        port: None,
    };
    commit_config(state, |cfg| {
        if cfg
            .instances
            .iter()
            .any(|i| i.name == inst.name && i.host_id == inst.host_id)
        {
            return Err("同名实例已存在".to_string());
        }
        if !cfg
            .homes
            .iter()
            .any(|home| home.id == home_id && home.host_id == inst.host_id)
        {
            return Err("DSH_HOME 不存在".to_string());
        }
        cfg.instances.push(inst.clone());
        Ok(inst)
    })
}

#[tauri::command]
pub async fn delete_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    host_id: Option<String>,
) -> Result<Option<String>, String> {
    delete_instance_in(&app, &state, &id, host_id.as_deref()).await
}

async fn delete_instance_in<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    id: &str,
    host_id: Option<&str>,
) -> Result<Option<String>, String> {
    let _icon_files = state.lifecycle.icon_files.lock().await;
    let _lifecycle = process::lock_lifecycle(state).await?;
    let host = {
        let cfg = state.config.lock().unwrap();
        let host = crate::config::resolve_host(&cfg, host_id)?.clone();
        if !cfg
            .instances
            .iter()
            .any(|i| i.id == id && i.host_id == host.id)
        {
            return Err("实例不存在".to_string());
        }
        host
    };
    process::stop_instance_for_removal(app, state, &host.id, id)
        .await
        .map_err(|e| format!("无法确认实例已停止，保留实例记录：{e}"))?;
    let pending_icon = commit_config(state, |cfg| {
        let Some(pos) = cfg
            .instances
            .iter()
            .position(|i| i.id == id && i.host_id == host.id)
        else {
            return Err("实例不存在".to_string());
        };
        let inst = cfg.instances.remove(pos);
        if cfg.settings.last_instance_id.as_deref() == Some(id) {
            cfg.settings.last_instance_id = None;
        }
        let pending = crate::icons::instance_icon_path(cfg, &inst)
            .map(|path| crate::config::PendingIconCleanup::new(&host, path));
        if let Some(item) = &pending {
            item.enqueue(cfg);
        }
        Ok(pending)
    })?;
    crate::icons::forget_icon(id);
    drop(_lifecycle);
    let warning = crate::icons::cleanup_warning_locked(state, pending_icon.as_ref()).await;
    drop(_icon_files);
    crate::tray::rebuild_tray_menu(app).await;
    Ok(warning)
}

#[derive(Debug, serde::Serialize)]
pub struct InstanceUpdateOutcome {
    instance: DshInstance,
    icon_cleanup_warning: Option<String>,
}

#[tauri::command]
pub async fn update_instance(
    state: State<'_, AppState>,
    input: DshInstance,
    host_id: Option<String>,
) -> Result<InstanceUpdateOutcome, String> {
    update_instance_in(&state, input, host_id.as_deref()).await
}

async fn update_instance_in(
    state: &AppState,
    mut updated: DshInstance,
    host_id: Option<&str>,
) -> Result<InstanceUpdateOutcome, String> {
    updated.name = updated.name.trim().to_string();
    if updated.name.is_empty() {
        return Err("实例名称不能为空".to_string());
    }
    let _icon_files = state.lifecycle.icon_files.lock().await;
    let _lifecycle = process::lock_lifecycle(state).await?;
    let (host, home_changed, old_icon) = {
        let cfg = state.config.lock().unwrap();
        let (host, pos, new_home) = validate_instance_update(&cfg, &updated, host_id)?;
        let before = &cfg.instances[pos];
        let home_changed = before.home_id != updated.home_id;
        updated.icon = before.icon.clone();
        let old_icon = match updated.icon.as_deref() {
            Some(marker) if home_changed && crate::icons::is_file_icon(marker) => {
                let old_home = cfg
                    .homes
                    .iter()
                    .find(|h| h.id == before.home_id && h.host_id == host.id)
                    .ok_or_else(|| {
                        "找不到原 DSH_HOME 中的头像，请重新选择或移除当前头像后再改绑。".to_string()
                    })?;
                crate::icons::local_icon_path(&old_home.path, &updated.id, marker)
                    .map(|source| (source, new_home.path.clone()))
            }
            _ => None,
        };
        (host.clone(), home_changed, old_icon)
    };
    updated.host_id = host.id.clone();
    updated.port = updated.port.filter(|p| *p > 0);
    if home_changed {
        process::ensure_instance_rebindable(state, &updated.id).await?;
    }
    let copied = if let Some((source, new_home)) = &old_icon {
        let (marker, prepared) =
            crate::icons::copy_icon_to_home(state, &host, source, new_home, &updated.id)
                .await
                .map_err(|e| format!("无法迁移头像，实例仍使用原 DSH_HOME：{e}"))?;
        updated.icon = Some(marker);
        Some(prepared)
    } else {
        None
    };
    let pending_icon =
        old_icon.map(|(path, _)| crate::config::PendingIconCleanup::new(&host, path));
    let result = commit_config(state, |cfg| {
        let (_, pos, _) = validate_instance_update(cfg, &updated, host_id)?;
        cfg.instances[pos] = updated.clone();
        if let Some(prepared) = &copied {
            prepared.dequeue(cfg);
        }
        if let Some(old) = &pending_icon {
            old.enqueue(cfg);
        }
        Ok(())
    });
    if let Err(err) = result {
        if let Some(prepared) = copied {
            return Err(crate::icons::with_failed_rollback(state, &prepared, err).await);
        }
        return Err(err);
    }
    if home_changed {
        crate::icons::forget_icon(&updated.id);
    }
    drop(_lifecycle);
    Ok(InstanceUpdateOutcome {
        instance: updated,
        icon_cleanup_warning: crate::icons::cleanup_warning_locked(state, pending_icon.as_ref())
            .await,
    })
}

fn validate_instance_update<'a>(
    cfg: &'a Config,
    updated: &DshInstance,
    host_id: Option<&str>,
) -> Result<(&'a Host, usize, &'a DshHome), String> {
    let host = crate::config::resolve_host(cfg, host_id)?;
    let pos = cfg
        .instances
        .iter()
        .position(|i| i.id == updated.id && i.host_id == host.id)
        .ok_or_else(|| "实例不存在".to_string())?;
    if cfg
        .instances
        .iter()
        .any(|i| i.name == updated.name && i.id != updated.id && i.host_id == host.id)
    {
        return Err("同名实例已存在".to_string());
    }
    if !cfg
        .versions
        .iter()
        .any(|v| v.id == updated.version_id && v.host_id == host.id)
    {
        return Err("该主机没有这个 DSH 版本".to_string());
    }
    let home = cfg
        .homes
        .iter()
        .find(|h| h.id == updated.home_id && h.host_id == host.id)
        .ok_or_else(|| "该主机没有这个 DSH_HOME".to_string())?;
    Ok((host, pos, home))
}

struct HomeOn {
    home: DshHome,
    remote: Option<crate::ssh::RemoteHost>,
    transport: std::sync::Arc<dyn crate::ssh::HostTransport>,
}

impl HomeOn {
    fn of(state: &AppState, home_id: &str) -> Result<Self, String> {
        let home = {
            let cfg = state.config.lock().unwrap();
            cfg.homes
                .iter()
                .find(|h| h.id == home_id)
                .cloned()
                .ok_or_else(|| "DSH_HOME 不存在".to_string())?
        };
        let (_, location) = crate::runtime::env_host(state, Some(&home.host_id))?;
        let remote = match location {
            crate::runtime::EnvHost::Local => None,
            crate::runtime::EnvHost::Remote(target) => Some(target),
        };
        Ok(Self {
            home,
            remote,
            transport: state.host_transport.clone(),
        })
    }

    fn profiles_dir(&self) -> std::path::PathBuf {
        crate::profile::profiles_dir(&self.home.path)
    }

    fn profile_dir(&self, name: &str) -> Result<std::path::PathBuf, String> {
        crate::profile::profile_dir(&self.home.path, name)
    }

    async fn ensure_profile_mutable(&self, state: &AppState, name: &str) -> Result<(), String> {
        if self.remote.is_some() {
            let cfg = state.config.lock().unwrap();
            if cfg
                .instances
                .iter()
                .any(|inst| inst.home_id == self.home.id)
                && state
                    .remote_scan
                    .lock()
                    .unwrap()
                    .contains(&self.home.host_id)
            {
                return Err("正在确认远端实例的运行状态，请稍后再修改 Profile。".to_string());
            }
        }
        process::ensure_profile_not_running(state, &self.home.id, name).await
    }

    async fn list_profiles(&self) -> Result<Vec<String>, String> {
        let Some(target) = self.remote.as_ref() else {
            return list_profile_dirs(&self.profiles_dir());
        };
        crate::remote::list_profiles(&*self.transport, target, &as_text(&self.profiles_dir()))
            .await
            .map_err(|e| e.to_string())
    }

    async fn copy_profile(&self, source: &str, name: &str) -> Result<(), String> {
        let from = self.profile_dir(source)?;
        let to = self.profile_dir(name)?;
        let Some(target) = self.remote.as_ref() else {
            if !from.is_dir() {
                return Err(format!("Profile「{source}」不存在"));
            }
            if to.exists() {
                return Err(format!("Profile「{name}」已存在"));
            }
            return copy_dir_recursive(&from, &to).map_err(|e| format!("复制 Profile 失败: {e}"));
        };
        crate::remote::copy_profile(&*self.transport, target, &as_text(&from), &as_text(&to))
            .await
            .map_err(|e| e.to_string())
    }

    async fn rename_profile(&self, old_name: &str, new_name: &str) -> Result<(), String> {
        let from = self.profile_dir(old_name)?;
        let to = self.profile_dir(new_name)?;
        let Some(target) = self.remote.as_ref() else {
            if !from.is_dir() {
                return Err(format!("Profile「{old_name}」不存在"));
            }
            if to.exists() {
                return Err(format!("Profile「{new_name}」已存在"));
            }
            return std::fs::rename(&from, &to).map_err(|e| format!("重命名 Profile 失败: {e}"));
        };
        crate::remote::rename_profile(&*self.transport, target, &as_text(&from), &as_text(&to))
            .await
            .map_err(|e| e.to_string())
    }

    async fn delete_profile(&self, name: &str) -> Result<(), String> {
        let target_dir = self.profile_dir(name)?;
        if name == "__temp__" || name == "node_modules" {
            return Err(format!("「{name}」为保留名称，不能删除"));
        }
        let Some(target) = self.remote.as_ref() else {
            return match std::fs::remove_dir_all(&target_dir) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(format!("删除 Profile 失败: {err}")),
            };
        };
        crate::remote::delete_profile(&*self.transport, target, &as_text(&target_dir))
            .await
            .map_err(|e| e.to_string())
    }
}

fn as_text(path: &std::path::Path) -> String {
    path.to_string_lossy().to_string()
}

fn list_profile_dirs(profiles_dir: &Path) -> Result<Vec<String>, String> {
    let read_error = |e| format!("读取 Profile 目录 {} 失败: {e}", profiles_dir.display());
    let entries = match std::fs::read_dir(profiles_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(read_error(err)),
    };
    std::fs::metadata(profiles_dir.join(".")).map_err(read_error)?;
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(read_error)?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "node_modules" || name == "__temp__" {
            continue;
        }
        match std::fs::metadata(entry.path()) {
            Ok(metadata) if metadata.is_dir() => out.push(name),
            Ok(_) => (),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
            Err(err) => return Err(read_error(err)),
        }
    }
    out.sort();
    Ok(out)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn list_profiles(
    state: State<'_, AppState>,
    home_id: String,
) -> Result<Vec<String>, String> {
    list_profiles_for(&state, &home_id).await
}

pub(crate) async fn list_profiles_for(
    state: &AppState,
    home_id: &str,
) -> Result<Vec<String>, String> {
    HomeOn::of(state, home_id)?.list_profiles().await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn create_profile(
    state: State<'_, AppState>,
    home_id: String,
    name: String,
) -> Result<String, String> {
    let name = name.trim().to_string();
    crate::profile::validate_profile_name(&name)?;
    create_profile_for(&state, &home_id, &name).await
}

pub(crate) async fn create_profile_for(
    state: &AppState,
    home_id: &str,
    name: &str,
) -> Result<String, String> {
    let _lifecycle = process::lock_lifecycle(state).await?;
    let (home_path, is_user_default, host, data_dir) = {
        let cfg = state.config.lock().unwrap();
        let home = cfg
            .homes
            .iter()
            .find(|h| h.id == home_id)
            .cloned()
            .ok_or_else(|| "DSH_HOME 不存在".to_string())?;
        let host = crate::config::resolve_host(&cfg, Some(&home.host_id))?.clone();
        let data_dir = host.data_dir(&state.data_dir)?;
        let is_user_default = home.id == crate::config::user_dsh_home_id(&host)
            || (host.builtin
                && std::env::var("HOME")
                    .map(|h| home.path == std::path::PathBuf::from(h).join(".dsh"))
                    .unwrap_or(false));
        (home.path, is_user_default, host, data_dir)
    };
    let profiles_dir = crate::profile::profiles_dir(&home_path);

    if !host.builtin {
        let target = crate::ssh::RemoteHost::of(&host, &state.data_dir).map_err(|e| e.message)?;
        return crate::remote::create_profile(
            &*state.host_transport,
            &target,
            &as_text(&profiles_dir),
            name,
            &as_text(&data_dir.join("homes")),
            is_user_default,
        )
        .await
        .map_err(|e| e.to_string());
    }

    let target = profiles_dir.join(name);
    if target.exists() {
        return Err(format!("Profile「{name}」已存在"));
    }

    let template_path = if !is_user_default && profiles_dir.join("__temp__").is_dir() {
        profiles_dir.join("__temp__")
    } else if !is_user_default && profiles_dir.join("web").is_dir() {
        let temp_dir = profiles_dir.join("__temp__");
        copy_dir_recursive(&profiles_dir.join("web"), &temp_dir)
            .map_err(|e| format!("初始化模板失败: {e}"))?;
        crate::profile::scrub_profile_port_pin(&temp_dir);
        temp_dir
    } else {
        let homes_root = data_dir.join("homes");
        let mut found = None;
        if let Ok(entries) = std::fs::read_dir(&homes_root) {
            for entry in entries.flatten() {
                let candidate = entry.path().join("profiles").join("__temp__");
                if candidate.is_dir() {
                    found = Some(candidate);
                    break;
                }
            }
        }
        found.ok_or_else(|| {
            "未找到可用的 Profile __temp__ 模板，请先安装至少一个 DSH 版本".to_string()
        })?
    };

    if !profiles_dir.is_dir() {
        std::fs::create_dir_all(&profiles_dir)
            .map_err(|e| format!("创建 profiles 目录失败: {e}"))?;
    }

    copy_dir_recursive(&template_path, &target).map_err(|e| format!("创建 Profile 失败: {e}"))?;
    Ok(name.to_string())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn copy_profile(
    state: State<'_, AppState>,
    home_id: String,
    source: String,
    name: String,
) -> Result<String, String> {
    let name = name.trim().to_string();
    crate::profile::validate_profile_name(&name)?;
    copy_profile_for(&state, &home_id, &source, &name).await
}

pub(crate) async fn copy_profile_for(
    state: &AppState,
    home_id: &str,
    source: &str,
    name: &str,
) -> Result<String, String> {
    let _lifecycle = process::lock_lifecycle(state).await?;
    HomeOn::of(state, home_id)?
        .copy_profile(source, name)
        .await?;
    Ok(name.to_string())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn rename_profile(
    state: State<'_, AppState>,
    home_id: String,
    old_name: String,
    new_name: String,
) -> Result<String, String> {
    let new_name = new_name.trim().to_string();
    crate::profile::validate_profile_name(&new_name)?;
    rename_profile_for(&state, &home_id, &old_name, &new_name).await
}

pub(crate) async fn rename_profile_for(
    state: &AppState,
    home_id: &str,
    old_name: &str,
    new_name: &str,
) -> Result<String, String> {
    let _lifecycle = process::lock_lifecycle(state).await?;
    let home = HomeOn::of(state, home_id)?;
    home.ensure_profile_mutable(state, old_name).await?;
    home.rename_profile(old_name, new_name).await?;
    if let Err(error) = update_profile_references(state, home_id, old_name, Some(new_name)) {
        if let Err(rollback) = home.rename_profile(new_name, old_name).await {
            return Err(format!(
                "保存 Profile 改名失败：{error}。恢复原目录名失败：{rollback}"
            ));
        }
        return Err(error);
    }
    Ok(new_name.to_string())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn delete_profile(
    state: State<'_, AppState>,
    home_id: String,
    name: String,
) -> Result<(), String> {
    delete_profile_for(&state, &home_id, &name).await
}

pub(crate) async fn delete_profile_for(
    state: &AppState,
    home_id: &str,
    name: &str,
) -> Result<(), String> {
    let _lifecycle = process::lock_lifecycle(state).await?;
    let home = HomeOn::of(state, home_id)?;
    home.ensure_profile_mutable(state, name).await?;
    home.delete_profile(name).await?;
    update_profile_references(state, home_id, name, None)
        .map_err(|e| format!("Profile 目录已删除，但保存实例设置失败，可重试删除：{e}"))
}

fn update_profile_references(
    state: &AppState,
    home_id: &str,
    old: &str,
    new: Option<&str>,
) -> Result<(), String> {
    commit_config(state, |cfg| {
        for inst in cfg
            .instances
            .iter_mut()
            .filter(|inst| inst.home_id == home_id)
        {
            if inst.default_profile.as_deref() == Some(old) {
                inst.default_profile = new.map(str::to_owned);
            }
            if inst.last_profile.as_deref() == Some(old) {
                inst.last_profile = new.map(str::to_owned);
            }
        }
        Ok(())
    })
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dst)?;
    if let Err(error) = copy_dir_contents(src, dst) {
        if let Err(cleanup) = std::fs::remove_dir_all(dst) {
            return Err(std::io::Error::other(format!(
                "{error}；清理未完成的副本失败: {cleanup}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn copy_dir_contents(src: &Path, dst: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            std::fs::create_dir(&to)?;
            copy_dir_contents(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)?;
        } else if ty.is_symlink() {
            let target = std::fs::read_link(&from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, to)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::{symlink_dir, symlink_file, FileTypeExt};
                if ty.is_symlink_dir() {
                    symlink_dir(target, to)?;
                } else {
                    symlink_file(target, to)?;
                }
            }
        } else {
            return Err(std::io::Error::other(format!(
                "不支持复制文件: {}",
                from.display()
            )));
        }
    }
    Ok(())
}

fn inspect_instance_health(
    state: &AppState,
    instance_id: &str,
    profile: &str,
) -> Result<crate::doctor::DoctorReport, String> {
    let (home_path, version_dir, version) = {
        let cfg = state.config.lock().unwrap();
        let inst = cfg
            .instances
            .iter()
            .find(|i| i.id == instance_id)
            .ok_or("实例不存在")?;
        if !crate::config::resolve_host(&cfg, Some(&inst.host_id))?.builtin {
            return Ok(crate::doctor::DoctorReport {
                instance_id: instance_id.into(),
                profile: profile.into(),
                findings: Vec::new(),
            });
        }
        let home = cfg
            .homes
            .iter()
            .find(|h| h.id == inst.home_id)
            .ok_or("DSH_HOME 不存在")?;
        let version = cfg
            .versions
            .iter()
            .find(|v| v.id == inst.version_id)
            .ok_or("版本不存在")?;
        (
            home.path.clone(),
            version.dir.clone(),
            version.version.clone(),
        )
    };
    let profile_dir = crate::profile::profile_dir(&home_path, profile)?;
    let report = crate::doctor::inspect(instance_id, profile, &version_dir, &version, &profile_dir);
    crate::doctor::log_report(&report);
    Ok(report)
}

pub(crate) fn startup_health_report(
    state: &AppState,
    id: &str,
    profile: &str,
) -> Option<crate::doctor::DoctorReport> {
    match inspect_instance_health(state, id, profile) {
        Ok(report) => (!report.findings.is_empty()).then_some(report),
        Err(error) => {
            crate::log_warn!("实例 {id} 的启动预检未完成：{error}");
            None
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub fn check_instance_health(
    state: State<'_, AppState>,
    instance_id: String,
    profile: String,
) -> Result<crate::doctor::DoctorReport, String> {
    inspect_instance_health(&state, &instance_id, &profile)
}

#[tauri::command]
pub async fn start_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    profile: String,
) -> Result<(), String> {
    if let Some(report) = startup_health_report(&state, &id, &profile) {
        crate::window_actions::enqueue(&app, crate::window_actions::WindowAction::Health(report));
    }
    process::start_instance_process(&app, &state, &id, &profile).await
}

#[tauri::command]
pub async fn stop_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    process::stop_instance_process(&app, &state, &id).await
}

#[tauri::command]
pub async fn restart_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    process::restart_instance_process(&app, &state, &id).await
}

#[tauri::command]
pub async fn list_instance_status(
    state: State<'_, AppState>,
) -> Result<Vec<crate::config::InstanceStatus>, String> {
    Ok(process::list_statuses(&state).await)
}

#[tauri::command]
pub async fn refresh_instance_status(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let found = {
        let cfg = state.config.lock().unwrap();
        cfg.instances
            .iter()
            .find(|inst| inst.id == id)
            .cloned()
            .map(|inst| {
                crate::config::resolve_host(&cfg, Some(&inst.host_id))
                    .map(|host| (inst, host.clone()))
            })
    };
    match found {
        None => Err("实例不存在".to_string()),
        Some(Err(e)) => Err(e),
        Some(Ok((_inst, host))) if host.builtin => Ok(()),
        Some(Ok((inst, host))) => {
            if state.host_unreachable_reason(&host.id).is_some()
                && !test_host_connection_for(&state, &host.id).await?.ok
            {
                return Ok(());
            }
            let Some(_checking) = state.monitor_host(&host.id) else {
                return Ok(());
            };
            process::settle_remote_instance(&app, &state, &inst, &host).await;
            Ok(())
        }
    }
}

#[tauri::command]
pub async fn get_instance_address(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<String, String> {
    process::reachable_url_and_emit(&app, &state, &id).await
}

#[tauri::command]
pub async fn open_instance_window(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let url = process::reachable_url_and_emit(&app, &state, &id).await?;
    open_external(url)
}

#[derive(serde::Serialize)]
pub struct SettingsView {
    #[serde(flatten)]
    settings: LauncherSettings,
    proxy_status: crate::proxy::ProxyStatus,
}

impl SettingsView {
    fn new(settings: &LauncherSettings) -> Self {
        Self {
            settings: settings.clone(),
            proxy_status: crate::proxy::status(),
        }
    }
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Result<SettingsView, String> {
    Ok(SettingsView::new(&state.config.lock().unwrap().settings))
}

#[tauri::command]
pub fn get_launcher_directory(state: State<'_, AppState>) -> Result<String, String> {
    Ok(state.data_dir.to_string_lossy().to_string())
}

#[tauri::command]
pub fn update_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: SettingsPatch,
) -> Result<SettingsView, String> {
    let mut cfg = state.config.lock().unwrap();

    let mut next = cfg.settings.clone();
    let log_level_patch = settings.log_level.is_some();
    if let Some(v) = settings.minimize_to_tray {
        next.minimize_to_tray = v;
    }
    if let Some(v) = settings.last_instance_id {
        next.last_instance_id = Some(v);
    }
    if let Some(v) = settings.proxy_enabled {
        next.proxy_enabled = v;
    }
    if let Some(v) = settings.proxy_port {
        next.proxy_port = v;
    }
    if let Some(v) = settings.no_proxy {
        next.no_proxy = v.trim().to_string();
    }
    if let Some(v) = settings.proxy_apply_dsh {
        next.proxy_apply_dsh = v;
    }
    if let Some(v) = settings.theme {
        match v.as_str() {
            "light" | "dark" | "system" => next.theme = v,
            _ => return Err(format!("无效的主题: {v}")),
        }
    }
    if let Some(v) = settings.log_level {
        if crate::applog::parse_level(&v).is_none() {
            return Err(format!("无效的日志等级: {v}"));
        }
        next.log_level = v.trim().to_ascii_lowercase();
    }
    if let Some(v) = settings.proxy_url {
        if v != next.proxy_url {
            next.proxy_url = v.trim().to_string();
        }
    }
    if let Some(v) = settings.terminal {
        match v.as_str() {
            "system" | "ghostty" => next.terminal = v,
            _ => return Err(format!("无效的终端: {v}")),
        }
    }
    if next.proxy_enabled != cfg.settings.proxy_enabled
        || next.proxy_url != cfg.settings.proxy_url
        || next.proxy_port != cfg.settings.proxy_port
    {
        crate::proxy::validate_settings(&next)?;
    }

    let autostart_change = settings.autostart.filter(|v| *v != cfg.settings.autostart);
    if let Some(v) = settings.autostart {
        next.autostart = v;
    }

    let previous = std::mem::replace(&mut cfg.settings, next);
    if let Err(e) = save_state(&state, &cfg) {
        cfg.settings = previous;
        return Err(e);
    }
    crate::proxy::sync_from_settings(&cfg.settings);
    if let Some(v) = autostart_change {
        use tauri_plugin_autostart::ManagerExt;
        let mgr = app.autolaunch();
        let result = if v { mgr.enable() } else { mgr.disable() };
        if let Err(e) = result {
            cfg.settings.autostart = previous.autostart;
            let _ = save_state(&state, &cfg);
            return Err(format!("设置开机自启失败: {e}"));
        }
    }
    if log_level_patch {
        if let Some(level) = crate::applog::parse_level(&cfg.settings.log_level) {
            crate::applog::set_level(level);
            crate::log_info!("日志等级已切换为 {}", level.as_str());
        }
    }
    crate::log_debug!("设置已更新并保存");
    Ok(SettingsView::new(&cfg.settings))
}

#[tauri::command]
pub fn open_external(url: String) -> Result<(), String> {
    let url = url.trim().to_string();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("仅允许打开 http(s) 链接".to_string());
    }
    crate::log_info!("在系统浏览器打开链接");
    open::that(&url)
        .map_err(|e| crate::applog::redact_urls(&format!("打开链接失败: {e}")).into_owned())
}

#[tauri::command]
pub async fn open_instance_terminal(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<String, String> {
    let (cfg_home, cfg_inst, cfg_ver, cfg_host) = {
        let cfg = state.config.lock().unwrap();
        let inst = cfg
            .instances
            .iter()
            .find(|i| i.id == instance_id)
            .cloned()
            .ok_or_else(|| "实例不存在".to_string())?;
        let home = cfg
            .homes
            .iter()
            .find(|h| h.id == inst.home_id)
            .cloned()
            .ok_or_else(|| "DSH_HOME 不存在".to_string())?;
        let ver = cfg
            .versions
            .iter()
            .find(|v| v.id == inst.version_id)
            .cloned();
        let host = crate::config::resolve_host(&cfg, Some(&home.host_id))?.clone();
        (home, inst, ver, host)
    };
    let terminal = state.config.lock().unwrap().settings.terminal.clone();

    if !cfg_host.builtin {
        let session =
            remote_terminal_session(&state, &cfg_host, &cfg_inst, &cfg_home, cfg_ver.as_ref())
                .await?;
        return open_terminal_with(&terminal, &session.label, &session.line);
    }

    std::fs::create_dir_all(&cfg_home.path).map_err(|e| format!("创建 HOME 目录失败: {e}"))?;
    let home_str = cfg_home.path.to_string_lossy().to_string();

    let version_dir: Option<std::path::PathBuf> =
        cfg_ver.as_ref().map(|v| std::path::PathBuf::from(&v.dir));
    let path_dirs = crate::launch::terminal_path_dirs(version_dir.as_deref());

    let path_prefix = if !path_dirs.is_empty() {
        let joined = path_dirs
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(":");
        format!("export PATH={}:$PATH\n", crate::remote::quote(&joined))
    } else {
        String::new()
    };

    let env_pairs =
        crate::launch::terminal_env_pairs(&cfg_home.path, &cfg_inst.name, &cfg_inst.env_overrides);
    let exports = env_pairs
        .iter()
        .map(|(k, v)| format!("export {}={}\n", k, crate::remote::quote(v)))
        .collect::<Vec<_>>()
        .join("");

    let shell = shell_program();
    let script_content = format!(
        "#!/bin/sh\n\
        {path_prefix}\
        {exports}\
        cd {} || exit 1\n\
        clear\n\
        exec {} -l\n",
        crate::remote::quote(&home_str),
        crate::remote::quote(&shell)
    );

    let label = format!("DSH {} ({})", cfg_inst.name, home_str);
    launch_local_terminal(&state.data_dir, script_content, |line| {
        open_terminal_with(&terminal, &label, line)
    })
}

#[cfg(unix)]
struct TerminalPipe(Option<std::path::PathBuf>);

#[cfg(unix)]
impl Drop for TerminalPipe {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
impl TerminalPipe {
    async fn send(mut self, script: String) -> std::io::Result<()> {
        use std::io::{ErrorKind, Write};
        use std::os::unix::fs::OpenOptionsExt;

        let path = self.0.as_ref().unwrap();
        let file = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(path)
            {
                Ok(file) => break file,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(e) => return Err(e),
            }
        };
        std::fs::remove_file(path)?;
        self.0 = None;
        let file = tokio::io::unix::AsyncFd::new(file)?;
        let mut remaining = script.as_bytes();
        while !remaining.is_empty() {
            let mut writable = file.writable().await?;
            match writable.try_io(|file| file.get_ref().write(remaining)) {
                Ok(Ok(0)) => return Err(ErrorKind::WriteZero.into()),
                Ok(Ok(n)) => remaining = &remaining[n..],
                Ok(Err(e)) => return Err(e),
                Err(_) => {}
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn launch_local_terminal<T>(
    data_dir: &std::path::Path,
    mut script: String,
    open: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, String> {
    let dir = data_dir.join("scripts");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建终端脚本目录失败: {e}"))?;
    if !std::fs::symlink_metadata(&dir)
        .map_err(|e| format!("检查终端脚本目录失败: {e}"))?
        .is_dir()
    {
        return Err("终端脚本路径必须是启动器自己的目录".to_string());
    }
    let path = dir.join(format!("term_{}.pipe", uuid::Uuid::new_v4()));
    let created = std::process::Command::new("/usr/bin/mkfifo")
        .args(["-m", "600"])
        .arg(&path)
        .output()
        .map_err(|e| format!("创建终端管道失败: {e}"))?;
    if !created.status.success() {
        return Err(format!(
            "创建终端管道失败: {}",
            String::from_utf8_lossy(&created.stderr).trim()
        ));
    }
    script.push_str("\n: DSH_TERMINAL_COMPLETE\n");
    let reader = "unset dsh_terminal_payload; dsh_terminal_payload=$(/bin/cat \"$1\") || exit 1; \
                  case \"$dsh_terminal_payload\" in *': DSH_TERMINAL_COMPLETE') ;; *) exit 1 ;; esac; \
                  eval \"unset dsh_terminal_payload; $dsh_terminal_payload\"";
    let line = format!(
        "exec /bin/sh -c {} sh {}",
        crate::remote::quote(reader),
        crate::remote::quote(&path.to_string_lossy())
    );
    let pipe = TerminalPipe(Some(path));
    let result = open(&line)?;
    tauri::async_runtime::spawn(async move {
        match tokio::time::timeout(std::time::Duration::from_secs(60), pipe.send(script)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => crate::log_warn!("发送终端会话失败: {e}"),
            Err(_) => crate::log_warn!("终端没有及时读取会话设置"),
        }
    });
    Ok(result)
}

#[cfg(not(unix))]
fn launch_local_terminal<T>(
    _data_dir: &std::path::Path,
    _script: String,
    _open: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, String> {
    Err("当前系统不支持打开实例终端".to_string())
}

#[derive(Clone, Debug)]
pub(crate) struct TerminalSession {
    pub label: String,
    pub line: String,
}

pub(crate) async fn remote_terminal_session(
    state: &AppState,
    host: &Host,
    inst: &DshInstance,
    home: &DshHome,
    version: Option<&crate::config::DshVersion>,
) -> Result<TerminalSession, String> {
    let remote = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
    let home_str = home.path.to_string_lossy().to_string();
    state
        .host_transport
        .list_dir(&remote, &home_str)
        .await
        .map_err(|e| format!("无法在「{}」上打开终端：{e}", host.display_name))?;

    let path_dirs = version
        .map(|v| crate::launch::version_bin_dir(std::path::Path::new(&v.dir)))
        .map(|dir| vec![dir.to_string_lossy().to_string()])
        .unwrap_or_default();
    let env = crate::launch::terminal_env_pairs(&home.path, &inst.name, &inst.env_overrides);
    let script = crate::remote::terminal_script(&home_str, &env, &path_dirs);

    Ok(TerminalSession {
        label: format!("DSH {} ({} → {})", inst.name, host.display_name, home_str),
        line: crate::remote::terminal_command(host.ssh_target.trim(), &script),
    })
}

fn open_terminal_with(terminal: &str, label: &str, line: &str) -> Result<String, String> {
    if terminal == "ghostty" {
        let status = std::process::Command::new("open")
            .arg("-na")
            .arg("Ghostty")
            .arg("--args")
            .arg(format!("--title={label}"))
            .arg(format!("--command={}", crate::remote::quote(line)))
            .spawn()
            .and_then(|mut c| c.wait());

        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg("tell application \"Ghostty\" to activate")
            .output();

        match status {
            Ok(_) => Ok(label.to_string()),
            Err(e) => Err(format!("打开 Ghostty 失败: {e}")),
        }
    } else {
        let escaped = line.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "tell application \"Terminal\"\n\
            set wasRunning to running\n\
            if not wasRunning then\n\
            activate\n\
            repeat 20 times\n\
            if (count of windows) > 0 then exit repeat\n\
            delay 0.1\n\
            end repeat\n\
            if (count of windows) > 0 then\n\
            do script \"{escaped}\" in tab 1 of front window\n\
            return\n\
            end if\n\
            end if\n\
            do script \"{escaped}\"\n\
            activate\n\
            end tell"
        );
        let out = std::process::Command::new("osascript")
            .arg("-e")
            .arg(&script)
            .output()
            .map_err(|e| format!("打开终端失败: {e}"))?;
        if out.status.success() {
            Ok(label.to_string())
        } else {
            Err(format!(
                "打开终端失败: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

fn shell_program() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string())
}

fn open_folder_in_file_manager(dir: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let posix = format!("{}/", canon.to_string_lossy().trim_end_matches('/'));
        let script = r#"on run argv
    set posixPath to item 1 of argv
    tell application "Finder"
        repeat with i from 1 to count of Finder windows
            set w to Finder window i
            try
                if ((POSIX path of ((target of w) as alias)) as string) = posixPath then
                    set index of w to 1
                    set collapsed of w to false
                    activate
                    return "reused"
                end if
            end try
        end repeat
        activate
        delay 0.2
        if (count of Finder windows) is 0 then
            make new Finder window to (POSIX file (text 1 thru -2 of posixPath))
            return "new-window"
        end if
        try
            tell application "System Events" to keystroke "t" using command down
            delay 0.3
            set target of front Finder window to (POSIX file (text 1 thru -2 of posixPath))
            return "new-tab"
        on error
            make new Finder window to (POSIX file (text 1 thru -2 of posixPath))
            return "new-window"
        end try
    end tell
end run"#;
        let out = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .arg("--")
            .arg(&posix)
            .output()
            .map_err(|e| format!("打开目录失败: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        Err(format!(
            "打开目录失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        open::that(dir).map_err(|e| format!("打开目录失败: {e}"))
    }
}

fn reveal_log_file(
    _app: &tauri::AppHandle,
    log_path: std::path::PathBuf,
) -> Result<String, String> {
    reveal_log_file_with(
        log_path,
        |path| {
            std::process::Command::new("open")
                .arg("-R")
                .arg(path)
                .status()
        },
        |path| open::that(path),
    )
}

fn reveal_log_file_with(
    log_path: std::path::PathBuf,
    reveal: impl FnOnce(&std::path::Path) -> std::io::Result<std::process::ExitStatus>,
    open: impl FnOnce(&std::path::Path) -> std::io::Result<()>,
) -> Result<String, String> {
    let path_str = log_path.to_string_lossy().to_string();
    if log_path.exists() {
        crate::log_info!("在访达中定位日志文件 {path_str}");
        if reveal(&log_path).is_ok_and(|status| status.success()) {
            return Ok(path_str);
        }
        crate::log_warn!("open -R 失败，改用默认打开方式");
        open(&log_path).map_err(|e| format!("打开日志文件失败: {e}"))?;
        Ok(path_str)
    } else {
        let dir = log_path
            .parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_default();
        crate::log_info!("日志文件不存在，打开日志目录 {}", dir.display());
        open(&dir).map_err(|e| format!("打开日志目录失败: {e}"))?;
        Ok(dir.to_string_lossy().to_string())
    }
}

#[tauri::command]
pub fn open_launcher_directory(state: State<'_, AppState>) -> Result<String, String> {
    let dir = state.data_dir.clone();
    if !dir.is_dir() {
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
    }
    crate::log_info!("在文件管理器中打开启动器数据目录 {}", dir.display());
    open_folder_in_file_manager(&dir)?;
    Ok(dir.to_string_lossy().to_string())
}

#[tauri::command]
pub fn open_launcher_log(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let log_dir = state.data_dir.join("logs");
    std::fs::create_dir_all(&log_dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
    reveal_log_file(&app, log_dir.join("latest.log"))
}

#[tauri::command]
pub async fn open_instance_log(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<String, String> {
    match instance_log_source(&state, &instance_id).await? {
        InstanceLog::Local(log_path) => {
            let log_dir = state.data_dir.join("logs");
            std::fs::create_dir_all(&log_dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
            reveal_log_file(&app, log_path)
        }
        InstanceLog::Remote { host, log_path } => {
            let local = fetch_remote_log(&state, &host, &log_path, &instance_id).await?;
            reveal_log_file(&app, local)
        }
    }
}

pub(crate) enum InstanceLog {
    Local(std::path::PathBuf),
    Remote { host: Box<Host>, log_path: String },
}

pub(crate) async fn instance_log_source(
    state: &AppState,
    instance_id: &str,
) -> Result<InstanceLog, String> {
    let host = {
        let cfg = state.config.lock().unwrap();
        let inst = cfg
            .instances
            .iter()
            .find(|i| i.id == instance_id)
            .ok_or_else(|| "实例不存在".to_string())?;
        let home_id = cfg
            .homes
            .iter()
            .find(|h| h.id == inst.home_id)
            .map(|h| h.host_id.clone())
            .ok_or_else(|| "DSH_HOME 不存在".to_string())?;
        crate::config::resolve_host(&cfg, Some(&home_id))?.clone()
    };
    if host.builtin {
        return Ok(InstanceLog::Local(
            state
                .data_dir
                .join("logs")
                .join(format!("{instance_id}.log")),
        ));
    }
    let data_dir = host.data_dir(&state.data_dir)?;
    let from_run = state
        .running
        .lock()
        .await
        .get(instance_id)
        .and_then(|entry| entry.remote.as_ref())
        .map(|run| run.log_path.clone());
    Ok(InstanceLog::Remote {
        host: Box::new(host),
        log_path: from_run
            .unwrap_or_else(|| crate::process::remote_instance_log_path(&data_dir, instance_id)),
    })
}

pub(crate) async fn fetch_remote_log(
    state: &AppState,
    host: &Host,
    log_path: &str,
    instance_id: &str,
) -> Result<std::path::PathBuf, String> {
    let remote = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
    let tail = crate::remote::log_tail(
        &*state.host_transport,
        &remote,
        log_path,
        crate::remote::LOG_TAIL_BYTES,
    )
    .await
    .map_err(|e| {
        format!(
            "读取「{}」上的日志失败（{log_path}）：{}",
            host.display_name,
            crate::applog::redact_urls(&e.to_string())
        )
    })?;
    if !tail.exists {
        return Err(format!(
            "「{}」上没有这个实例的日志（{log_path}）",
            host.display_name
        ));
    }
    let local = state
        .data_dir
        .join("logs")
        .join(format!("{instance_id}.remote.log"));
    if let Some(dir) = local.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
    }
    let text = if tail.omitted_prefix {
        tail.text
            .split_once('\n')
            .map_or("", |(_, complete)| complete)
    } else {
        &tail.text
    };
    std::fs::write(&local, crate::applog::redact_urls(text).as_bytes())
        .map_err(|e| format!("写入日志副本失败: {e}"))?;
    Ok(local)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct InstanceLocation {
    pub host_id: String,
    pub host_name: String,
    pub ssh_target: String,
    pub path: String,
    pub command: String,
}

#[tauri::command]
pub fn instance_remote_location(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<InstanceLocation, String> {
    instance_location_for(&state, &instance_id)
}

pub(crate) fn instance_location_for(
    state: &AppState,
    instance_id: &str,
) -> Result<InstanceLocation, String> {
    let cfg = state.config.lock().unwrap();
    let inst = cfg
        .instances
        .iter()
        .find(|i| i.id == instance_id)
        .ok_or_else(|| "实例不存在".to_string())?;
    let home = cfg
        .homes
        .iter()
        .find(|h| h.id == inst.home_id)
        .ok_or_else(|| "DSH_HOME 不存在".to_string())?;
    let host = crate::config::resolve_host(&cfg, Some(&home.host_id))?;
    if host.builtin {
        return Err("本机实例的目录就在这台 Mac 上，用「打开目录」".to_string());
    }
    let target = host.ssh_target.trim();
    if target.is_empty() {
        return Err(format!("「{}」还没有 ssh 目标", host.display_name));
    }
    let path = home.path.to_string_lossy().to_string();
    Ok(InstanceLocation {
        host_id: host.id.clone(),
        host_name: host.display_name.clone(),
        ssh_target: target.to_string(),
        command: crate::remote::directory_command(target, &path).map_err(|error| error.message)?,
        path,
    })
}

#[tauri::command]
pub fn host_directory_command(
    state: State<'_, AppState>,
    host_id: Option<String>,
    path: String,
) -> Result<String, String> {
    let cfg = state.config.lock().unwrap();
    let host = crate::config::resolve_host(&cfg, host_id.as_deref())?.clone();
    if host.builtin {
        return Err("本机的目录就在这台 Mac 上".to_string());
    }
    let target = host.ssh_target.trim();
    if target.is_empty() {
        return Err(format!("「{}」还没有 ssh 目标", host.display_name));
    }
    crate::remote::directory_command(target, &path).map_err(|error| error.message)
}

#[tauri::command]
pub fn open_instance_directory(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<String, String> {
    let home = {
        let cfg = state.config.lock().unwrap();
        let inst = cfg
            .instances
            .iter()
            .find(|i| i.id == instance_id)
            .ok_or_else(|| "实例不存在".to_string())?;
        let home = cfg
            .homes
            .iter()
            .find(|h| h.id == inst.home_id)
            .ok_or_else(|| "DSH_HOME 不存在".to_string())?;
        crate::config::resolve_host(&cfg, Some(&home.host_id))?
            .local_paths_only("DSH_HOME 目录")?;
        home.path.clone()
    };
    if !home.is_dir() {
        std::fs::create_dir_all(&home).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    crate::log_info!(
        "在文件管理器中打开实例 {} 的 DSH_HOME {}",
        instance_id,
        home.display()
    );
    open_folder_in_file_manager(&home)?;
    Ok(home.to_string_lossy().to_string())
}

#[tauri::command]
pub fn open_home_directory(state: State<'_, AppState>, home_id: String) -> Result<String, String> {
    let home = {
        let cfg = state.config.lock().unwrap();
        let home = cfg
            .homes
            .iter()
            .find(|h| h.id == home_id)
            .ok_or_else(|| "DSH_HOME 不存在".to_string())?;
        crate::config::resolve_host(&cfg, Some(&home.host_id))?
            .local_paths_only("DSH_HOME 目录")?;
        home.path.clone()
    };
    if !home.is_dir() {
        std::fs::create_dir_all(&home).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    crate::log_info!("在文件管理器中打开 DSH_HOME {}", home.display());
    open_folder_in_file_manager(&home)?;
    Ok(home.to_string_lossy().to_string())
}

pub(crate) fn save_state(state: &AppState, cfg: &crate::config::Config) -> Result<(), String> {
    crate::config::save_config(&state.config_path, cfg)
}

pub(crate) fn commit_config<T>(
    state: &AppState,
    edit: impl FnOnce(&mut crate::config::Config) -> Result<T, String>,
) -> Result<T, String> {
    let mut cfg = state.config.lock().unwrap();
    crate::config::commit(&state.config_path, &mut cfg, edit)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScratchDir(std::path::PathBuf);
    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let dir = crate::test_scratch_path(tag);
            std::fs::create_dir_all(&dir).unwrap();
            ScratchDir(dir)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn list_hosts_reports_the_built_in_local_host_for_an_old_config() {
        let data = ScratchDir::new("list-hosts");
        let config_path = data.path().join("config.json");
        std::fs::write(&config_path, r#"{"homes":[]}"#).unwrap();

        let cfg = crate::config::load_config(&config_path).unwrap();
        let hosts = cfg.hosts;

        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].id, crate::config::LOCAL_HOST_ID);
        assert!(hosts[0].builtin, "本机是内置的那一条");
        assert_eq!(hosts[0].display_name, "本机");
        assert!(hosts[0].ssh_target.is_empty(), "本机不经过 ssh");
    }

    fn server_host(id: &str, registry: Option<&str>) -> Host {
        let mut host = remote_host(id, "zjq_aliyun");
        host.data_dir = Some(std::path::PathBuf::from(
            "/home/demo/.local/share/dsh-launcher",
        ));
        host.registry = registry.map(str::to_string);
        host
    }

    #[test]
    fn a_hosts_installable_list_is_queried_from_its_own_registry() {
        assert_eq!(
            versions_source(&Host::local()),
            VersionsSource::Local { registry: None },
            "本机用启动器自己这台机器的 npm"
        );

        let local_with_registry = Host {
            registry: Some("https://npm.example.com/".into()),
            ..Host::local()
        };
        assert_eq!(
            versions_source(&local_with_registry),
            VersionsSource::Local {
                registry: Some("https://npm.example.com/".into())
            },
            "本机记录里写了 registry 就按它查"
        );

        assert_eq!(
            versions_source(&server_host("host-lab", None)),
            VersionsSource::Local { registry: None },
            "远程主机没配 registry 时复用本机那份"
        );
        assert_eq!(
            versions_source(&server_host("host-lab", Some("https://npm.example.com"))),
            VersionsSource::Remote {
                registry: "https://npm.example.com".into()
            }
        );
        assert_eq!(
            versions_source(&server_host("host-lab", Some("   "))),
            VersionsSource::Local { registry: None }
        );
    }

    #[test]
    fn npm_listings_become_versions_with_their_dates() {
        let flat = versions_from_npm(serde_json::json!({
            "versions": ["0.1.0-rc.6", "0.1.0-rc.5"],
            "time": {"created": "2026-01-01T00:00:00Z", "0.1.0-rc.6": "2026-08-01T12:00:00Z"}
        }))
        .unwrap();
        assert_eq!(
            flat.iter().map(|v| v.version.as_str()).collect::<Vec<_>>(),
            vec!["0.1.0-rc.6", "0.1.0-rc.5"]
        );
        assert_eq!(flat[0].released_at.as_deref(), Some("2026-08-01T12:00:00Z"));
        assert_eq!(flat[1].released_at, None, "没有发布时间的版本也要列出来");

        let wrapped = versions_from_npm(serde_json::json!([{
            "versions": ["0.1.0-rc.6"],
            "time": {"0.1.0-rc.6": "2026-08-01T12:00:00Z"}
        }]))
        .unwrap();
        assert_eq!(
            wrapped[0].released_at.as_deref(),
            Some("2026-08-01T12:00:00Z")
        );

        assert!(
            versions_from_npm(serde_json::json!({"time": {}})).is_err(),
            "读不懂的答案要报错，不能当成空列表"
        );
    }

    #[test]
    fn a_remote_hosts_installed_versions_carry_their_path_and_bin_readiness() {
        let data = ScratchDir::new("remote-versions");
        let host = server_host("host-lab", None);
        let remote_data = "/home/demo/.local/share/dsh-launcher";
        let mut cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            versions: vec![
                crate::config::DshVersion {
                    id: "v-rc6".into(),
                    version: "0.1.0-rc.6".into(),
                    dir: format!("{remote_data}/versions/0.1.0-rc.6").into(),
                    host_id: host.id.clone(),
                },
                crate::config::DshVersion {
                    id: "v-rc5".into(),
                    version: "0.1.0-rc.5".into(),
                    dir: format!("{remote_data}/versions/0.1.0-rc.5").into(),
                    host_id: host.id.clone(),
                },
            ],
            ..Default::default()
        };
        cfg.versions.push(crate::config::DshVersion {
            id: "v-local".into(),
            version: "0.1.0-rc.4".into(),
            dir: data.path().join("versions/0.1.0-rc.4"),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        });

        let fake = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::stdout(crate::remote::testing::marked(
                "{\"versions\":[\
                 {\"name\":\"0.1.0-rc.6\",\"dir\":\"/home/demo/.local/share/dsh-launcher/versions/0.1.0-rc.6\",\"bin_ready\":true},\
                 {\"name\":\"0.1.0-rc.5\",\"dir\":\"/home/demo/.local/share/dsh-launcher/versions/0.1.0-rc.5\",\"bin_ready\":false}],\
                 \"link\":{\"state\":\"symlink\",\"target\":\"/home/demo/.local/share/dsh-launcher/versions/0.1.0-rc.6/node_modules/.bin/dsh\"}}",
            )),
        );
        let state = host_state(&data, cfg, fake.clone());

        let listed = block_on(list_versions_for(&state, Some("host-lab"))).unwrap();

        assert_eq!(
            listed
                .iter()
                .map(|v| v.version.as_str())
                .collect::<Vec<_>>(),
            vec!["0.1.0-rc.6", "0.1.0-rc.5"],
            "只列这台主机的记录"
        );
        assert!(listed[0].bin_ready, "机器说 rc.6 的 bin 就绪");
        assert!(!listed[1].bin_ready, "安装没走完：如实报不就绪");
        assert_eq!(
            listed[1].dir.to_string_lossy(),
            format!("{remote_data}/versions/0.1.0-rc.5")
        );
        assert_eq!(
            listed[0].dedicated_home,
            format!("{remote_data}/homes/0.1.0-rc.6"),
            "专属数据目录按那台主机的数据目录算"
        );
        assert!(
            fake.last_script()
                .contains(&format!("'{remote_data}/versions'")),
            "一次 ssh 问那台机器的 versions 目录：{}",
            fake.last_script()
        );
        assert!(
            listed[0].path_linked,
            "那台机器的链接指向这个版本目录里的 CLI，就要标在这个版本上"
        );
        assert!(!listed[1].path_linked, "别的版本没有被登记");
    }

    #[test]
    fn an_unreachable_hosts_version_list_is_an_error_not_an_empty_list() {
        let data = ScratchDir::new("remote-versions-down");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            versions: vec![crate::config::DshVersion {
                id: "v-rc6".into(),
                version: "0.1.0-rc.6".into(),
                dir: "/home/demo/.local/share/dsh-launcher/versions/0.1.0-rc.6".into(),
                host_id: host.id.clone(),
            }],
            instances: vec![DshInstance {
                version_id: "v-rc6".into(),
                ..instance_record("i-remote", "服务器实例", &host.id)
            }],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "ssh: connect to host zjq_aliyun port 22: Connection refused",
            ),
        );
        let state = host_state(&data, cfg, fake);

        let err = block_on(list_versions_for(&state, Some("host-lab"))).unwrap_err();

        assert!(err.contains("连不上"), "{err}");
        assert!(err.contains("Connection refused"), "{err}");

        let instances = list_instances_for(&state, Some(&host.id), false).unwrap();
        assert_eq!(instances[0].version_name.as_deref(), Some("0.1.0-rc.6"));
    }

    #[test]
    fn the_local_version_list_reports_bin_readiness_from_this_machine() {
        let data = ScratchDir::new("local-versions");
        let ready = data.path().join("versions/0.1.0-rc.6");
        std::fs::create_dir_all(ready.join("node_modules/@deepseek-ai/dsh/lib")).unwrap();
        std::fs::write(
            ready.join("node_modules/@deepseek-ai/dsh/lib/bin.js"),
            "// dsh\n",
        )
        .unwrap();
        let half = data.path().join("versions/0.1.0-rc.5");
        std::fs::create_dir_all(&half).unwrap();

        let cfg = crate::config::Config {
            versions: vec![
                crate::config::DshVersion {
                    id: "v-rc6".into(),
                    version: "0.1.0-rc.6".into(),
                    dir: ready.clone(),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
                crate::config::DshVersion {
                    id: "v-rc5".into(),
                    version: "0.1.0-rc.5".into(),
                    dir: half.clone(),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
            ],
            ..Default::default()
        };
        let state = host_state(&data, cfg, crate::remote::testing::idle());

        let listed = block_on(list_versions_for(&state, None)).unwrap();

        assert!(listed[0].bin_ready);
        assert!(!listed[1].bin_ready, "只有目录、没有 bin：不算装好");
        assert_eq!(
            listed[0].dedicated_home,
            dedicated_home_path(data.path(), "0.1.0-rc.6").to_string_lossy()
        );
    }

    #[test]
    fn a_version_is_registered_on_path_on_its_own_machine() {
        let data = ScratchDir::new("path-link");
        let home = data.path().join("home");
        let ready = data.path().join("versions/0.2.1-rc.1");
        let bin = crate::launch::version_bin(&ready);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "#!/usr/bin/env node\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let remote = server_host("host-lab", None);

        let cfg = crate::config::Config {
            hosts: vec![Host::local(), remote.clone()],
            versions: vec![
                crate::config::DshVersion {
                    id: "v-local".into(),
                    version: "0.2.1-rc.1".into(),
                    dir: ready.clone(),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
                crate::config::DshVersion {
                    id: "v-remote".into(),
                    version: "0.2.1-rc.1".into(),
                    dir: "/home/demo/.local/share/dsh-launcher/versions/0.2.1-rc.1".into(),
                    host_id: remote.id.clone(),
                },
            ],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new();
        let state = host_state(&data, cfg, fake.clone());

        block_on(set_version_path_link_at(
            &state,
            Some(&home),
            Some("v-local".into()),
            None,
        ))
        .unwrap();
        let listed = block_on(list_versions_for_at(&state, None, Some(&home))).unwrap();
        assert!(listed[0].path_linked, "登记的版本要标出来");

        block_on(set_version_path_link_at(&state, Some(&home), None, None)).unwrap();
        let listed = block_on(list_versions_for_at(&state, None, Some(&home))).unwrap();
        assert!(!listed[0].path_linked);
    }

    #[test]
    fn a_remote_version_registers_on_that_machines_path() {
        let data = ScratchDir::new("remote-path-link");
        let remote = server_host("host-lab", None);
        let remote_dir = "/home/demo/.local/share/dsh-launcher/versions/0.2.1-rc.1";
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), remote.clone()],
            versions: vec![crate::config::DshVersion {
                id: "v-remote".into(),
                version: "0.2.1-rc.1".into(),
                dir: remote_dir.into(),
                host_id: remote.id.clone(),
            }],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::stdout(crate::remote::testing::marked(
                "{\"ok\":true}",
            )),
        );
        let state = host_state(&data, cfg, fake.clone());

        block_on(set_version_path_link_at(
            &state,
            None,
            Some("v-remote".into()),
            Some(&remote.id),
        ))
        .unwrap();

        let script = fake.last_script();
        assert!(script.contains("register"), "{script}");
        assert!(
            script.contains(remote_dir),
            "登记的是那个版本目录：{script}"
        );
        assert!(
            script.contains("${HOME:-}/.local/bin/dsh"),
            "链接落在那台机器的 ~/.local/bin：{script}"
        );
    }

    #[test]
    fn the_all_hosts_request_lists_every_host_and_silence_still_means_local() {
        let data = ScratchDir::new("all-instances");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            instances: vec![
                instance_record("i-local-web", "web", crate::config::LOCAL_HOST_ID),
                instance_record("i-remote-web", "web", &host.id),
                instance_record("i-remote-lab", "实验", &host.id),
            ],
            ..Default::default()
        };
        let state = host_state(&data, cfg, crate::remote::testing::idle());

        let local = list_instances_for(&state, None, false).unwrap();
        assert_eq!(
            local
                .iter()
                .map(|i| i.instance.id.as_str())
                .collect::<Vec<_>>(),
            vec!["i-local-web"],
            "没说主机就是本机"
        );

        let remote = list_instances_for(&state, Some("host-lab"), false).unwrap();
        assert_eq!(remote.len(), 2);

        let every = list_instances_for(&state, None, true).unwrap();
        assert_eq!(every.len(), 3, "显式要全部时才把所有主机的实例合在一起");
        let webs = every
            .iter()
            .filter(|i| i.instance.name == "web")
            .collect::<Vec<_>>();
        assert_eq!(webs.len(), 2);
        assert_ne!(webs[0].instance.host_id, webs[1].instance.host_id);
        assert!(webs.iter().all(|i| i.version_name.is_none()));
    }

    fn instance_record(id: &str, name: &str, host_id: &str) -> crate::config::DshInstance {
        crate::config::DshInstance {
            id: id.into(),
            name: name.into(),
            version_id: "v1".into(),
            home_id: "h1".into(),
            host_id: host_id.into(),
            env_overrides: Default::default(),
            default_profile: None,
            last_profile: None,
            icon: None,
            port: None,
        }
    }

    fn remote_home_cfg(host: &Host, path: &str) -> crate::config::Config {
        crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            homes: vec![DshHome {
                id: "h-lab".into(),
                name: "服务器默认".into(),
                path: std::path::PathBuf::from(path),
                host_id: host.id.clone(),
            }],
            instances: vec![crate::config::DshInstance {
                home_id: "h-lab".into(),
                default_profile: Some("web".into()),
                last_profile: Some("web".into()),
                ..instance_record("i-lab", "实验实例", &host.id)
            }],
            ..Default::default()
        }
    }

    fn remote_stdout(payload: &str) -> crate::remote::testing::FakeAnswer {
        crate::remote::testing::FakeAnswer::stdout(crate::remote::testing::marked(payload))
    }

    fn remote_ack() -> crate::remote::testing::FakeAnswer {
        remote_stdout(r#"{"ok":true}"#)
    }

    #[test]
    fn a_remote_homes_profiles_are_read_from_that_machine() {
        let data = ScratchDir::new("remote-profiles");
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(remote_stdout(r#"{"profiles":["web","demo"]}"#));
        let state = host_state(
            &data,
            remote_home_cfg(&server_host("host-lab", None), "/home/demo/.dsh"),
            fake.clone(),
        );

        let listed = block_on(list_profiles_for(&state, "h-lab")).unwrap();

        assert_eq!(listed, vec!["demo", "web"], "和本机一样按名字排序");
        assert_eq!(fake.calls().len(), 1, "一份列表一次 ssh");
        let script = fake.last_script();
        assert!(
            script.contains("'/home/demo/.dsh/profiles'"),
            "读的是那台机器上的那个目录：{script}"
        );
    }

    #[test]
    fn rereading_a_remote_homes_profiles_asks_that_machine_again() {
        let data = ScratchDir::new("remote-profiles-reread");
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(remote_stdout(r#"{"profiles":["web"]}"#))
            .answering(remote_stdout(r#"{"profiles":["web","lab"]}"#));
        let state = host_state(
            &data,
            remote_home_cfg(&server_host("host-lab", None), "/home/demo/.dsh"),
            fake.clone(),
        );

        let first = block_on(list_profiles_for(&state, "h-lab")).unwrap();
        let second = block_on(list_profiles_for(&state, "h-lab")).unwrap();

        assert_eq!(first, vec!["web"]);
        assert_eq!(second, vec!["lab", "web"], "第二次读的是那台机器现在的答案");
        assert_eq!(fake.calls().len(), 2);
    }

    #[test]
    fn creating_a_remote_profile_runs_the_template_walk_there() {
        let data = ScratchDir::new("remote-profile-create");
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(remote_stdout(r#"{"ok":true,"name":"lab-x"}"#));
        let state = host_state(
            &data,
            remote_home_cfg(&server_host("host-lab", None), "/home/demo/.dsh"),
            fake.clone(),
        );

        let name = block_on(create_profile_for(&state, "h-lab", "lab-x")).unwrap();

        assert_eq!(name, "lab-x");
        assert_eq!(fake.calls().len(), 1, "一次 ssh 做完这次新建");
        let script = fake.last_script();
        assert!(
            script.contains("'/home/demo/.dsh/profiles'")
                && script.contains("'/home/demo/.local/share/dsh-launcher/homes'"),
            "模板在那台机器的自己的 HOME 与数据目录里找：{script}"
        );
        assert!(
            script.contains("${HOME:-}/.dsh/profiles"),
            "那台机器自己的 ~/.dsh 不建模板：{script}"
        );
    }

    #[test]
    fn copying_a_remote_profile_is_one_command_on_that_machine() {
        let data = ScratchDir::new("remote-profile-copy");
        let fake = crate::remote::testing::FakeTransport::new().answering(remote_ack());
        let state = host_state(
            &data,
            remote_home_cfg(&server_host("host-lab", None), "/home/demo/.dsh"),
            fake.clone(),
        );

        let name = block_on(copy_profile_for(&state, "h-lab", "web", "my web")).unwrap();

        assert_eq!(name, "my web");
        assert_eq!(fake.calls().len(), 1, "一次 ssh 做完这次复制");
        let script = fake.last_script();
        assert!(
            script.contains("'/home/demo/.dsh/profiles/web'")
                && script.contains("'/home/demo/.dsh/profiles/my web'"),
            "两端都是那台机器上的路径：{script}"
        );
    }

    #[test]
    fn renaming_a_remote_profile_happens_there_and_follows_the_instances() {
        let data = ScratchDir::new("remote-profile-rename");
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(crate::remote::testing::FakeAnswer::failed(
                2,
                "running.json absent",
            ))
            .answering(remote_ack());
        let state = host_state(
            &data,
            remote_home_cfg(&server_host("host-lab", None), "/home/demo/.dsh"),
            fake.clone(),
        );

        let renamed = block_on(rename_profile_for(&state, "h-lab", "web", "web2")).unwrap();

        assert_eq!(renamed, "web2");
        let script = fake.last_script();
        assert!(
            script.contains("'/home/demo/.dsh/profiles/web'")
                && script.contains("'/home/demo/.dsh/profiles/web2'"),
            "{script}"
        );
        let cfg = state.config.lock().unwrap();
        assert_eq!(
            cfg.instances[0].default_profile.as_deref(),
            Some("web2"),
            "实例的默认 Profile 跟着改名"
        );
        assert_eq!(cfg.instances[0].last_profile.as_deref(), Some("web2"));
    }

    #[test]
    fn deleting_a_remote_profile_happens_there_and_clears_the_instances() {
        let data = ScratchDir::new("remote-profile-delete");
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(crate::remote::testing::FakeAnswer::failed(
                2,
                "running.json absent",
            ))
            .answering(remote_ack());
        let state = host_state(
            &data,
            remote_home_cfg(&server_host("host-lab", None), "/home/demo/.dsh"),
            fake.clone(),
        );

        block_on(delete_profile_for(&state, "h-lab", "web")).unwrap();

        let script = fake.last_script();
        assert!(
            script.contains("'/home/demo/.dsh/profiles/web'"),
            "{script}"
        );
        let cfg = state.config.lock().unwrap();
        assert_eq!(cfg.instances[0].default_profile, None);
        assert_eq!(cfg.instances[0].last_profile, None);
    }

    #[test]
    fn a_profile_on_a_remote_home_waits_for_the_initial_instance_scan() {
        let data = ScratchDir::new("remote-profile-initial-scan");
        let host = server_host("host-lab", None);
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(crate::remote::testing::FakeAnswer::failed(
                2,
                "running.json absent",
            ))
            .answering(remote_ack());
        let state = host_state(
            &data,
            remote_home_cfg(&host, "/home/demo/.dsh"),
            fake.clone(),
        );
        state.remote_scan.lock().unwrap().insert(host.id.clone());
        assert!(block_on(rename_profile_for(&state, "h-lab", "web", "new")).is_err());
        assert!(block_on(delete_profile_for(&state, "h-lab", "web")).is_err());
        assert!(fake.calls().is_empty());
        state.remote_scan.lock().unwrap().remove(&host.id);
        block_on(delete_profile_for(&state, "h-lab", "web")).unwrap();
        assert_eq!(fake.calls().len(), 2);
    }

    #[tokio::test]
    async fn remote_profile_changes_recheck_live_instances_after_a_failed_initial_scan() {
        use crate::remote::testing::{FakeAnswer, FakeCall, FakeTransport};
        use base64::Engine as _;
        use tauri::Manager;

        let data = ScratchDir::new("remote-profile-network-recovery");
        let host = server_host("host-profile-recovery", None);
        let cfg = remote_home_cfg(&host, "/fixture/.dsh");
        let instance = cfg.instances[0].clone();
        let record_json = br#"{"i-lab":{"pid":4192,"started_at":73,"profile":"live"}}"#;
        let encoded = base64::engine::general_purpose::STANDARD.encode(record_json);
        let record = remote_stdout(&format!(r#"{{"data":"{encoded}"}}"#));
        let fingerprint = remote_stdout(r#"{"started_at":73}"#);
        let network_error = || {
            FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "fixture network unavailable",
            )
        };
        let fake = FakeTransport::new()
            .answering(network_error())
            .answering(record.clone())
            .answering(fingerprint.clone())
            .answering(record.clone())
            .answering(fingerprint.clone())
            .answering(record.clone())
            .answering(network_error())
            .answering(record.clone())
            .answering(fingerprint)
            .answering(remote_ack())
            .answering(record)
            .answering(remote_stdout(r#"{"started_at":null,"gone":true}"#))
            .answering(remote_ack());
        let app = tauri::test::mock_app();
        app.manage(host_state(&data, cfg, fake.clone()));
        let state = app.state::<AppState>();
        process::begin_remote_scan(&state);
        assert_eq!(
            process::settle_remote_instance(app.handle(), &state, &instance, &host).await,
            crate::config::InstanceState::Unreachable
        );
        assert!(!state.remote_scan.lock().unwrap().contains(&host.id));
        assert!(state.running.lock().await.is_empty());

        let rename = rename_profile_for(&state, "h-lab", "live", "new")
            .await
            .unwrap_err();
        let delete = delete_profile_for(&state, "h-lab", "live")
            .await
            .unwrap_err();
        assert!(rename.contains("正在使用"), "{rename}");
        assert!(delete.contains("正在使用"), "{delete}");
        let unavailable = delete_profile_for(&state, "h-lab", "web")
            .await
            .unwrap_err();
        assert!(
            unavailable.contains("无法确认") && unavailable.contains("fixture network unavailable"),
            "{unavailable}"
        );
        assert!(!state.config_path.exists());
        let check_start_time = crate::remote::start_time_script(4192);
        assert!(fake
            .calls()
            .iter()
            .all(|call| matches!(call, FakeCall::Run(script)
            if script.contains("running.json") || script == &check_start_time)));

        assert_eq!(
            rename_profile_for(&state, "h-lab", "web", "new")
                .await
                .unwrap(),
            "new"
        );
        assert_eq!(
            state.config.lock().unwrap().instances[0]
                .default_profile
                .as_deref(),
            Some("new")
        );
        assert!(state.running.lock().await.is_empty());
        assert!(
            matches!(fake.calls().last(), Some(FakeCall::Run(script)) if script.contains("mv "))
        );
        delete_profile_for(&state, "h-lab", "live").await.unwrap();
        assert!(
            matches!(fake.calls().last(), Some(FakeCall::Run(script)) if script.contains("rm -rf"))
        );
    }

    #[test]
    fn a_remote_profile_with_an_unidentified_fixed_port_owner_is_left_alone() {
        let data = ScratchDir::new("remote-profile-unknown-owner");
        let host = server_host("host-profile-port", None);
        let mut cfg = remote_home_cfg(&host, "/fixture/.dsh");
        cfg.instances[0].port = Some(4101);
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(crate::remote::testing::FakeAnswer::failed(
                2,
                "running.json absent",
            ))
            .answering(remote_stdout(
                r#"{"occupied":true,"pid":null,"command":""}"#,
            ));
        let state = host_state(&data, cfg, fake.clone());
        let error = block_on(delete_profile_for(&state, "h-lab", "web")).unwrap_err();
        assert!(
            error.contains("无法确认") && error.contains("4101"),
            "{error}"
        );
        assert_eq!(fake.calls().len(), 2);
    }

    #[test]
    fn a_remote_profile_name_that_would_escape_is_refused_before_any_ssh() {
        let data = ScratchDir::new("remote-profile-escape");
        let fake = crate::remote::testing::FakeTransport::new();
        let state = host_state(
            &data,
            remote_home_cfg(&server_host("host-lab", None), "/home/demo/.dsh"),
            fake.clone(),
        );

        let err = block_on(copy_profile_for(&state, "h-lab", "../../etc", "x")).unwrap_err();

        assert!(err.contains("名称不合法"), "{err}");
        assert!(
            fake.calls().is_empty(),
            "拒绝发生在拼路径的时候：{:?}",
            fake.calls()
        );
    }

    #[test]
    fn the_local_host_still_reads_and_changes_its_own_profiles() {
        let data = ScratchDir::new("local-profiles");
        let home_path = data.path().join("local-dsh");
        std::fs::create_dir_all(home_path.join("profiles/web")).unwrap();
        std::fs::write(home_path.join("profiles/web/package.json"), "{}").unwrap();
        let cfg = crate::config::Config {
            hosts: vec![Host::local()],
            homes: vec![DshHome {
                id: "h1".into(),
                name: "本机 HOME".into(),
                path: home_path.clone(),
                host_id: crate::config::LOCAL_HOST_ID.into(),
            }],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new();
        let state = host_state(&data, cfg, fake.clone());

        let listed = block_on(list_profiles_for(&state, "h1")).unwrap();
        assert_eq!(listed, vec!["web"]);
        block_on(copy_profile_for(&state, "h1", "web", "web copy")).unwrap();
        assert!(home_path.join("profiles/web copy/package.json").is_file());
        block_on(rename_profile_for(&state, "h1", "web copy", "renamed")).unwrap();
        assert!(home_path.join("profiles/renamed").is_dir());
        block_on(delete_profile_for(&state, "h1", "renamed")).unwrap();
        assert!(!home_path.join("profiles/renamed").exists());
        assert!(home_path.join("profiles/web").is_dir());

        assert!(
            fake.calls().is_empty(),
            "本机的 Profile 操作不经过 ssh：{:?}",
            fake.calls()
        );
    }

    fn local_profile_config(data: &ScratchDir) -> Config {
        let local = Host::local();
        let path = data.path().join("home");
        let mut cfg = remote_home_cfg(&local, path.to_str().unwrap());
        cfg.hosts.truncate(1);
        cfg.versions.push(DshVersion {
            id: "v1".into(),
            version: "1.0".into(),
            dir: data.path().join("versions/1.0"),
            host_id: local.id.clone(),
        });
        cfg
    }

    #[test]
    fn profile_listing_distinguishes_a_missing_directory_from_an_io_error() {
        let data = ScratchDir::new("profile-list-error");
        let cfg = local_profile_config(&data);
        let path = cfg.homes[0].path.join("profiles");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        assert!(block_on(list_profiles_for(&state, "h-lab"))
            .unwrap()
            .is_empty());
        std::fs::write(&path, "not a directory").unwrap();
        assert!(block_on(list_profiles_for(&state, "h-lab"))
            .unwrap_err()
            .contains("读取 Profile 目录"));
    }

    #[cfg(unix)]
    #[test]
    fn profile_copy_keeps_symlinks_and_removes_partial_output_after_failure() {
        let data = ScratchDir::new("profile-copy");
        let cfg = local_profile_config(&data);
        let profiles = cfg.homes[0].path.join("profiles");
        let source = profiles.join("web");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("nested/file"), "fixture").unwrap();
        std::os::unix::fs::symlink("nested/file", source.join("relative")).unwrap();
        std::os::unix::fs::symlink("unavailable", source.join("dangling")).unwrap();
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        let pipe = source.join("pipe");
        assert!(std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success());

        assert!(block_on(copy_profile_for(&state, "h-lab", "web", "copy")).is_err());
        assert!(!profiles.join("copy").exists());
        std::fs::remove_file(pipe).unwrap();
        block_on(copy_profile_for(&state, "h-lab", "web", "copy")).unwrap();
        let duplicate = profiles.join("copy");
        assert_eq!(
            std::fs::read_link(duplicate.join("relative")).unwrap(),
            Path::new("nested/file")
        );
        assert_eq!(
            std::fs::read_link(duplicate.join("dangling")).unwrap(),
            Path::new("unavailable")
        );
    }

    #[test]
    fn a_running_binding_blocks_profile_changes_and_home_rebinding() {
        let data = ScratchDir::new("running-binding");
        let mut cfg = local_profile_config(&data);
        let instance = cfg.instances[0].clone();
        let profiles = cfg.homes[0].path.join("profiles");
        std::fs::create_dir_all(profiles.join("live")).unwrap();
        cfg.homes.push(DshHome {
            id: "h-new".into(),
            name: "new".into(),
            path: data.path().join("alternate-home"),
            host_id: instance.host_id.clone(),
        });
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        block_on(async {
            state.running.lock().await.insert(
                instance.id.clone(),
                process::RunningInstance {
                    home_id: instance.home_id.clone(),
                    profile: "live".into(),
                    local_pid: None,
                    fixed_port: None,
                    kill: std::sync::Arc::new(tokio::sync::Notify::new()),
                    url: None,
                    adopted: None,
                    remote: None,
                },
            );
            assert!(rename_profile_for(&state, "h-lab", "live", "new")
                .await
                .unwrap_err()
                .contains("正在使用"));
            assert!(delete_profile_for(&state, "h-lab", "live")
                .await
                .unwrap_err()
                .contains("正在使用"));
            let updated = DshInstance {
                home_id: "h-new".into(),
                ..instance.clone()
            };
            assert!(update_instance_in(&state, updated, None)
                .await
                .unwrap_err()
                .contains("先停止"));
        });
        assert!(profiles.join("live").is_dir());
        assert!(!profiles.join("new").exists());
        assert_eq!(
            state.config.lock().unwrap().instances[0].home_id,
            instance.home_id
        );
    }

    #[test]
    fn profile_rename_rolls_back_and_delete_remains_retryable_when_config_cannot_save() {
        let data = ScratchDir::new("profile-write-failure");
        let cfg = local_profile_config(&data);
        let profiles = cfg.homes[0].path.join("profiles");
        std::fs::create_dir_all(profiles.join("web")).unwrap();
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        let blocked = state.config_path.with_extension("json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(block_on(rename_profile_for(&state, "h-lab", "web", "new")).is_err());
        assert!(profiles.join("web").is_dir());
        assert!(!profiles.join("new").exists());
        assert!(block_on(delete_profile_for(&state, "h-lab", "web"))
            .unwrap_err()
            .contains("可重试"));
        assert!(!profiles.join("web").exists());
        assert_eq!(
            state.config.lock().unwrap().instances[0]
                .default_profile
                .as_deref(),
            Some("web")
        );
        std::fs::remove_dir(blocked).unwrap();
        block_on(delete_profile_for(&state, "h-lab", "web")).unwrap();
        assert!(state.config.lock().unwrap().instances[0]
            .default_profile
            .is_none());
    }

    #[test]
    fn home_rebinding_keeps_identical_icon_bytes_and_preserves_the_old_binding_on_save_failure() {
        let data = ScratchDir::new("icon-home-rebind");
        let mut cfg = local_profile_config(&data);
        cfg.instances[0].icon = Some("local".into());
        let icon = crate::icons::local_icon_path(&cfg.homes[0].path, &cfg.instances[0].id, "local")
            .unwrap();
        std::fs::create_dir_all(icon.parent().unwrap()).unwrap();
        image::RgbImage::from_pixel(2, 2, image::Rgb([0x20, 0x60, 0xa0]))
            .save(&icon)
            .unwrap();
        let bytes = std::fs::read(&icon).unwrap();
        cfg.homes.push(DshHome {
            id: "h-new".into(),
            name: "new".into(),
            path: data.path().join("alternate-home"),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        });
        let updated = DshInstance {
            home_id: "h-new".into(),
            ..cfg.instances[0].clone()
        };
        let new_home = cfg.homes[1].path.clone();
        let unrelated = crate::icons::local_icon_path(&new_home, &updated.id, "local").unwrap();
        std::fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
        std::fs::write(&unrelated, b"existing destination file").unwrap();
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        let avatar = block_on(crate::icons::read_instance_icon_for(&state, &updated.id)).unwrap();
        let blocked = state.config_path.with_extension("json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(block_on(update_instance_in(&state, updated.clone(), None)).is_err());
        assert!(icon.is_file());
        assert_eq!(std::fs::read(&icon).unwrap(), bytes);
        assert_eq!(
            std::fs::read_dir(unrelated.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
        assert_eq!(
            std::fs::read(&unrelated).unwrap(),
            b"existing destination file"
        );
        assert_eq!(state.config.lock().unwrap().instances[0].home_id, "h-lab");
        std::fs::remove_dir(blocked).unwrap();
        let result = block_on(update_instance_in(&state, updated, None)).unwrap();
        assert!(result.icon_cleanup_warning.is_none());
        let saved = result.instance;
        let marker = saved.icon.as_deref().unwrap();
        let new_path = crate::icons::local_icon_path(&new_home, &saved.id, marker).unwrap();
        assert_eq!(std::fs::read(&new_path).unwrap(), bytes);
        assert_eq!(
            std::fs::read(&unrelated).unwrap(),
            b"existing destination file"
        );
        assert!(!icon.exists());
        let persisted = crate::config::load_config(&state.config_path).unwrap();
        assert_eq!(persisted.instances[0].home_id, "h-new");
        assert_eq!(persisted.instances[0].icon.as_deref(), Some(marker));
        let reopened = host_state(&data, persisted, crate::remote::testing::idle());
        assert_eq!(
            block_on(crate::icons::read_instance_icon_for(&reopened, &saved.id)).unwrap(),
            avatar
        );
    }

    #[test]
    fn a_remote_icon_copy_failure_preserves_the_previous_binding_and_can_be_retried() {
        use crate::remote::testing::{FakeAnswer, FakeCall, FakeTransport};

        let data = ScratchDir::new("remote-icon-home-retry");
        let host = server_host("host-rebind-icon", None);
        let mut cfg = remote_home_cfg(&host, "/fixture/old");
        cfg.instances[0].id = crate::config::new_id("remote-icon");
        cfg.instances[0].icon = Some(format!("local:{}", uuid::Uuid::new_v4().simple()));
        cfg.versions.push(DshVersion {
            id: "v1".into(),
            version: "1.0".into(),
            dir: "/fixture/versions/1.0".into(),
            host_id: host.id.clone(),
        });
        let new_home = PathBuf::from("/fixture/new");
        cfg.homes.push(DshHome {
            id: "h-new".into(),
            name: "New".into(),
            path: new_home.clone(),
            host_id: host.id.clone(),
        });
        let before = cfg.instances[0].clone();
        let old_path = crate::icons::local_icon_path(
            &cfg.homes[0].path,
            &before.id,
            before.icon.as_deref().unwrap(),
        )
        .unwrap();
        let update = DshInstance {
            home_id: "h-new".into(),
            ..before.clone()
        };
        let bytes = b"fixture image bytes".to_vec();
        let fake = FakeTransport::new()
            .answering(FakeAnswer::Bytes(bytes.clone()))
            .answering(FakeAnswer::failed(2, "running.json absent"))
            .answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "fixture disconnected during copy",
            ))
            .answering(remote_ack())
            .answering(FakeAnswer::failed(2, "running.json absent"))
            .answering(remote_ack())
            .answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "fixture cleanup disconnected",
            ))
            .answering(FakeAnswer::Bytes(bytes));
        let state = host_state(&data, cfg, fake.clone());
        crate::config::save_config(&state.config_path, &state.config.lock().unwrap()).unwrap();
        let avatar = block_on(crate::icons::read_instance_icon_for(&state, &before.id)).unwrap();

        let error =
            block_on(update_instance_in(&state, update.clone(), Some(&host.id))).unwrap_err();
        assert!(
            error.contains("fixture disconnected during copy"),
            "{error}"
        );
        let persisted = crate::config::load_config(&state.config_path).unwrap();
        assert_eq!(persisted.instances[0].home_id, before.home_id);
        assert_eq!(persisted.instances[0].icon, before.icon);
        assert_eq!(
            block_on(crate::icons::read_instance_icon_for(&state, &before.id)).unwrap(),
            avatar
        );
        assert_eq!(fake.calls().len(), 4);

        let result = block_on(update_instance_in(&state, update, Some(&host.id))).unwrap();
        assert!(result
            .icon_cleanup_warning
            .as_deref()
            .unwrap()
            .contains("fixture cleanup disconnected"));
        let saved = result.instance;
        let new_path =
            crate::icons::local_icon_path(&new_home, &saved.id, saved.icon.as_deref().unwrap())
                .unwrap();
        assert_ne!(saved.icon, before.icon);
        assert_eq!(
            block_on(crate::icons::read_instance_icon_for(&state, &saved.id)).unwrap(),
            avatar
        );
        let calls = fake.calls();
        assert!(
            matches!(&calls[5], FakeCall::Run(script) if script.contains(&as_text(&old_path)) && script.contains(&as_text(&new_path)))
        );
        assert!(
            matches!(&calls[6], FakeCall::Run(script) if script.contains("rm -f") && script.contains(&as_text(&old_path)))
        );
        assert!(matches!(&calls[7], FakeCall::ReadFile(path) if Path::new(path) == new_path));
    }

    #[tokio::test]
    async fn deletion_keeps_a_failed_icon_cleanup_without_restoring_the_instance() {
        use tauri::Manager;

        let data = ScratchDir::new("delete-instance-icon-retry");
        let mut cfg = local_profile_config(&data);
        cfg.instances[0].icon = Some("local".into());
        cfg.settings.last_instance_id = Some("i-lab".into());
        let icon_path = crate::icons::instance_icon_path(&cfg, &cfg.instances[0]).unwrap();
        std::fs::create_dir_all(&icon_path).unwrap();
        let app = tauri::test::mock_app();
        app.manage(host_state(&data, cfg, crate::remote::testing::idle()));
        let state = app.state::<AppState>();

        let warning = delete_instance_in(app.handle(), &state, "i-lab", None)
            .await
            .unwrap()
            .unwrap();
        assert!(warning.contains("待重试"), "{warning}");
        let saved = crate::config::load_config(&state.config_path).unwrap();
        assert!(saved.instances.is_empty());
        assert!(saved.settings.last_instance_id.is_none());
        assert_eq!(saved.pending_icon_cleanup.len(), 1);
        assert_eq!(saved.pending_icon_cleanup[0].path, icon_path);
        assert!(saved.pending_icon_cleanup[0].last_error.is_some());
        assert!(saved.homes[0].path.is_dir());
        assert!(icon_path.is_dir());
    }

    #[tokio::test]
    async fn a_host_with_icon_cleanup_pending_can_be_retired_after_discard() {
        use tauri::Manager;

        let data = ScratchDir::new("pending-icon-host-retire");
        let host = remote_host("host-cleanup", "original-machine -S none");
        let mut cfg = Config {
            hosts: vec![Host::local(), host.clone()],
            ..Default::default()
        };
        let item = crate::config::PendingIconCleanup::new(&host, "/fixture/icons/demo.png".into());
        item.enqueue(&mut cfg);
        let app = tauri::test::mock_app();
        app.manage(host_state(&data, cfg, crate::remote::testing::idle()));
        let state = app.state::<AppState>();

        assert!(
            update_host_record(&state, &host.id, host_input("Host", "replacement-machine"))
                .await
                .unwrap_err()
                .contains("移除清理记录")
        );
        assert!(delete_host_record(&state, &host.id)
            .await
            .unwrap_err()
            .contains("移除清理记录"));
        update_host_record(&state, &host.id, host_input("Host", "original-machine"))
            .await
            .unwrap();
        let repaired = crate::config::load_config(&state.config_path).unwrap();
        let pending = &repaired.pending_icon_cleanup[0];
        assert_eq!(pending.ssh_target.as_deref(), Some("original-machine"));
        assert_eq!(pending.id, item.id);

        crate::icons::discard_pending_icon_cleanup(app.state::<AppState>(), item.id)
            .await
            .unwrap();
        assert_eq!(
            update_host_record(&state, &host.id, host_input("Host", "replacement-machine"))
                .await
                .unwrap()
                .ssh_target,
            "replacement-machine"
        );
        delete_host_record(&state, &host.id).await.unwrap();
        let saved = crate::config::load_config(&state.config_path).unwrap();
        assert_eq!(saved.hosts.len(), 1);
        assert!(saved.pending_icon_cleanup.is_empty());
    }

    #[test]
    fn a_remote_home_is_validated_on_that_machine_and_saved_with_its_answer() {
        let data = ScratchDir::new("remote-home");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            ..Default::default()
        };
        let typed = "/home/de mo/it's here/.dsh";
        let settled = "/home/de mo/it's here/.dsh";
        let answer = crate::remote::testing::FakeAnswer::stdout(crate::remote::testing::marked(
            &format!(r#"{{"path":"{settled}"}}"#),
        ));
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(answer.clone())
            .answering(answer);
        let state = host_state(&data, cfg, fake.clone());

        let home = block_on(create_home_record_in(
            &state,
            "远端 HOME",
            typed,
            Some("host-lab"),
        ))
        .unwrap();

        assert_eq!(home.host_id, "host-lab");
        assert_eq!(
            home.path.to_string_lossy(),
            settled,
            "记录的是那台机器给的路径"
        );
        assert!(
            !std::path::Path::new(typed).exists(),
            "这台 Mac 上不因为这条记录多出任何目录"
        );
        let script = fake.last_script();
        assert!(
            script.contains(&crate::remote::quote(typed)),
            "整条路径要作为一个词过两层 shell：{script}"
        );
        assert!(
            script.contains(r"'/home/de mo/it'\''s here/.dsh'"),
            "空格与单引号都要转义：{script}"
        );

        let again = block_on(create_home_record_in(
            &state,
            "另一个名字",
            "/home/de mo/other/../it's here/.dsh",
            Some("host-lab"),
        ))
        .unwrap();
        assert_eq!(again.id, home.id, "同一台机器上同一个目录只有一条记录");
    }

    #[test]
    fn a_remote_path_the_machine_refuses_saves_no_record() {
        let data = ScratchDir::new("remote-home-bad");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::failed(
                3,
                "请填写绝对路径（以 / 开头）：relative/homes",
            ),
        );
        let state = host_state(&data, cfg, fake.clone());

        let err = block_on(create_home_record_in(
            &state,
            "远端 HOME",
            "relative/homes",
            Some("host-lab"),
        ))
        .unwrap_err();

        assert!(
            state.config.lock().unwrap().homes.is_empty(),
            "远端校验没过就不写记录：{err}"
        );
        assert!(err.contains("绝对路径"), "理由来自远端：{err}");
        assert_eq!(fake.calls().len(), 1, "只问了那台机器一次");
    }

    #[test]
    fn a_remote_path_with_different_case_is_a_different_path() {
        let data = ScratchDir::new("remote-case");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(crate::remote::testing::FakeAnswer::stdout(
                crate::remote::testing::marked(r#"{"path":"/home/demo/.dsh"}"#),
            ))
            .answering(crate::remote::testing::FakeAnswer::stdout(
                crate::remote::testing::marked(r#"{"path":"/home/demo/.DSH"}"#),
            ));
        let state = host_state(&data, cfg, fake.clone());

        block_on(create_home_record_in(
            &state,
            "小写",
            "/home/demo/.dsh",
            Some("host-lab"),
        ))
        .unwrap();
        block_on(create_home_record_in(
            &state,
            "大写",
            "/home/demo/.DSH",
            Some("host-lab"),
        ))
        .unwrap();

        assert_eq!(
            state.config.lock().unwrap().homes.len(),
            2,
            "Linux 上这是两个目录，就是两条记录"
        );

        let scratch = data.path().join("Case");
        let alternate = data.path().join("cASE");
        let first = block_on(create_home_record_in(
            &state,
            "本机小写",
            &scratch.to_string_lossy(),
            None,
        ))
        .unwrap();
        let case_insensitive = alternate.exists();
        let second = block_on(create_home_record_in(
            &state,
            "本机大写",
            &alternate.to_string_lossy(),
            None,
        ))
        .unwrap();
        if cfg!(target_os = "macos") && case_insensitive {
            assert_eq!(second.id, first.id);
        } else {
            assert_ne!(second.id, first.id);
        }
    }

    #[test]
    fn a_remote_user_dsh_home_becomes_one_record() {
        let data = ScratchDir::new("remote-user-home");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            ..Default::default()
        };
        let answer = crate::remote::testing::marked(
            r#"{"home":"/home/demo","dsh_home":"/home/demo/.dsh","exists":true}"#,
        );
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(crate::remote::testing::FakeAnswer::stdout(answer.clone()))
            .answering(crate::remote::testing::FakeAnswer::stdout(answer));
        let state = host_state(&data, cfg, fake.clone());

        assert!(list_registered_homes(&state, Some("host-lab"))
            .unwrap()
            .is_empty());
        assert!(fake.calls().is_empty());
        let first = block_on(list_homes_for(&state, Some("host-lab"))).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].path.to_string_lossy(), "/home/demo/.dsh");
        assert_eq!(first[0].host_id, "host-lab");
        assert_eq!(first[0].id, crate::config::user_dsh_home_id(&host));

        let second = block_on(list_homes_for(&state, Some("host-lab"))).unwrap();
        assert_eq!(second.len(), 1, "第二次问不添第二条记录");
        assert_eq!(second[0].id, first[0].id);
        let registered = list_registered_homes(&state, Some("host-lab")).unwrap();
        assert_eq!(registered[0].id, first[0].id);
        assert_eq!(fake.calls().len(), 2);
    }

    #[test]
    fn a_remote_machine_without_a_user_dsh_home_records_nothing() {
        let data = ScratchDir::new("remote-no-user-home");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            homes: vec![DshHome {
                id: "h-lab".into(),
                name: "实验环境".into(),
                path: std::path::PathBuf::from("/opt/dsh/lab"),
                host_id: "host-lab".into(),
            }],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::stdout(crate::remote::testing::marked(
                r#"{"home":"/home/demo","dsh_home":"","exists":false}"#,
            )),
        );
        let state = host_state(&data, cfg, fake.clone());

        let listed = block_on(list_homes_for(&state, Some("host-lab"))).unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "h-lab");
        assert_eq!(state.config.lock().unwrap().homes.len(), 1);
    }

    #[test]
    fn removing_a_remote_home_record_touches_nothing_on_that_machine() {
        let data = ScratchDir::new("remote-home-remove");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            homes: vec![DshHome {
                id: "h-lab".into(),
                name: "实验环境".into(),
                path: std::path::PathBuf::from("/opt/dsh/lab"),
                host_id: "host-lab".into(),
            }],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new();
        let state = host_state(&data, cfg, fake.clone());

        remove_home_record(&state, "h-lab", Some("host-lab")).unwrap();

        assert!(state.config.lock().unwrap().homes.is_empty());
        assert!(
            fake.calls().is_empty(),
            "删记录不该给那台机器发任何命令：{:?}",
            fake.calls()
        );
    }

    #[test]
    fn removing_a_home_record_from_the_wrong_host_is_refused() {
        let data = ScratchDir::new("remote-home-wrong-host");
        let host = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            homes: vec![DshHome {
                id: "h-lab".into(),
                name: "实验环境".into(),
                path: std::path::PathBuf::from("/opt/dsh/lab"),
                host_id: "host-lab".into(),
            }],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new();
        let state = host_state(&data, cfg, fake);

        let refused = remove_home_record(&state, "h-lab", Some(crate::config::LOCAL_HOST_ID));

        assert!(
            refused.is_err(),
            "张冠李戴的宿主 id 不能算删掉了：{refused:?}"
        );
        assert_eq!(
            state.config.lock().unwrap().homes.len(),
            1,
            "记录要原样留下"
        );
    }

    #[test]
    fn the_local_host_still_creates_and_lists_its_own_homes() {
        let data = ScratchDir::new("local-home");
        let cfg = crate::config::Config {
            hosts: vec![Host::local()],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new();
        let state = host_state(&data, cfg, fake.clone());
        let dir = data.path().join("local-dsh");

        let home = block_on(create_home_record_in(
            &state,
            "本机 HOME",
            &dir.to_string_lossy(),
            None,
        ))
        .unwrap();

        assert_eq!(home.host_id, crate::config::LOCAL_HOST_ID);
        assert!(dir.is_dir(), "本机照旧把目录建出来");
        let listed = block_on(list_homes_for(&state, None)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, home.id);
        assert!(
            fake.calls().is_empty(),
            "本机的问题不经过 ssh：{:?}",
            fake.calls()
        );
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    const PRIME_URL: &str = "http://127.0.0.1:41234/?token=LauncherPrimeTokenForTests";

    #[test]
    fn creating_an_instance_on_a_fresh_remote_home_prepares_that_home_there() {
        let data = ScratchDir::new("remote-instance-fresh-home");
        let host = server_host("host-lab", None);
        let fake = crate::remote::testing::FakeTransport::new();
        for answer in crate::remote::testing::prime_home_answers(PRIME_URL) {
            fake.answering(answer);
        }
        let mut cfg = remote_home_cfg(&host, "/home/demo/dsh-lab");
        cfg.versions.push(crate::config::DshVersion {
            id: "v-lab".into(),
            version: "0.2.0-rc.2".into(),
            dir: std::path::PathBuf::from(
                "/home/demo/.local/share/dsh-launcher/versions/0.2.0-rc.2",
            ),
            host_id: host.id.clone(),
        });
        let state = host_state(&data, cfg, fake.clone());

        let inst = block_on(create_instance_in(
            &state,
            "验收实例",
            "v-lab",
            "h-lab",
            Some("host-lab"),
        ))
        .unwrap();

        assert_eq!(inst.home_id, "h-lab");
        let spawn = fake
            .calls()
            .into_iter()
            .find_map(|call| match call {
                crate::remote::testing::FakeCall::Spawn(script) => Some(script),
                _ => None,
            })
            .expect("那台机器上要先跑一次 DSH，`profiles/web` 才会出现");
        assert!(spawn.contains("'--profile' 'web'"), "{spawn}");
        assert!(
            spawn.contains("'DSH_HOME=/home/demo/dsh-lab'"),
            "跑在用户选的那个 HOME 上才有 Profile：{spawn}"
        );
    }

    #[test]
    fn creating_an_instance_on_the_remote_default_home_never_primes_it() {
        use crate::remote::testing::{FakeAnswer, FakeCall, FakeTransport};

        let host = server_host("host-lab", None);
        for (home_id, path, probe) in [
            (
                crate::config::user_dsh_home_id(&host),
                "/home/demo/.dsh",
                false,
            ),
            ("h-lab".to_string(), "/home/demo/.dsh", true),
            ("h-lab".to_string(), "~/.dsh", true),
        ] {
            let data = ScratchDir::new("remote-default-home");
            let mut cfg = remote_home_cfg(&host, path);
            cfg.homes[0].id = home_id.clone();
            cfg.versions.push(crate::config::DshVersion {
                id: "v-lab".into(),
                version: "0.2.0-rc.2".into(),
                dir: "/home/demo/.local/share/dsh-launcher/versions/0.2.0-rc.2".into(),
                host_id: host.id.clone(),
            });
            let remote_home = data.path().canonicalize().unwrap();
            let remote_path = if path.starts_with('~') {
                path.to_string()
            } else {
                remote_home.join(".dsh").to_string_lossy().into_owned()
            };
            cfg.homes[0].path = remote_path.into();
            let fake = FakeTransport::new();
            if probe {
                let profile_dir = cfg.homes[0].path.join("profiles");
                let reply = std::process::Command::new("/bin/bash")
                    .args([
                        "-c",
                        &crate::remote::profiles_script(&profile_dir.to_string_lossy()),
                    ])
                    .env("HOME", &remote_home)
                    .current_dir(&remote_home)
                    .output()
                    .unwrap();
                assert!(
                    reply.status.success(),
                    "{}",
                    String::from_utf8_lossy(&reply.stderr)
                );
                fake.answering(FakeAnswer::stdout(String::from_utf8(reply.stdout).unwrap()));
            }
            let state = host_state(&data, cfg, fake.clone());

            let instance = block_on(create_instance_in(
                &state,
                "默认目录实例",
                "v-lab",
                &home_id,
                Some(&host.id),
            ))
            .unwrap();
            assert_eq!(instance.home_id, home_id);
            if probe {
                assert!(matches!(fake.calls().as_slice(), [FakeCall::Run(_)]));
            } else {
                assert!(fake.calls().is_empty());
            }
            assert!(!remote_home.join(".dsh/profiles/__temp__").exists());
        }
    }

    fn host_state(
        data: &ScratchDir,
        cfg: crate::config::Config,
        transport: std::sync::Arc<dyn crate::ssh::HostTransport>,
    ) -> AppState {
        AppState {
            config_path: data.path().join("config.json"),
            data_dir: data.path().to_path_buf(),
            config: std::sync::Mutex::new(cfg),
            running: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            lifecycle: Default::default(),
            tasks: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            host_transport: transport,
            connections: Default::default(),
            remote_scan: std::sync::Mutex::new(std::collections::HashSet::new()),
            forwards: Default::default(),
        }
    }

    fn host_input(name: &str, target: &str) -> HostInput {
        HostInput {
            display_name: name.into(),
            ssh_target: target.into(),
            registry: None,
            extra_env: Default::default(),
            data_dir: None,
        }
    }

    fn remote_host(id: &str, target: &str) -> Host {
        Host {
            id: id.into(),
            display_name: "服务器".into(),
            ssh_target: target.into(),
            registry: None,
            extra_env: Default::default(),
            data_dir: None,
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        }
    }

    #[test]
    fn a_host_that_cannot_be_reached_is_still_saved_and_shows_as_unreachable() {
        let data = ScratchDir::new("host-unreachable");
        let transport = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "ssh: connect to host lab port 22: Connection refused",
            ),
        );
        let state = host_state(&data, crate::config::Config::default(), transport);

        let host = create_host_record(&state, host_input("实验室", "lab")).unwrap();

        let test = block_on(test_host_connection_for(&state, &host.id)).unwrap();
        assert!(!test.ok);
        assert_eq!(test.kind, Some(crate::ssh::HostErrorKind::Unreachable));
        assert!(test.message.unwrap().contains("Connection refused"));

        let views = list_hosts_with_status(&state).unwrap();
        let saved = views.iter().find(|v| v.host.id == host.id).unwrap();
        assert_eq!(saved.host.display_name, "实验室", "连不上的主机照样存下来");
        let status = saved.status.as_ref().unwrap();
        assert_eq!(status.state, crate::config::HostState::Unreachable);
        assert!(status
            .message
            .as_ref()
            .unwrap()
            .contains("Connection refused"));
        let local = views.iter().find(|v| v.host.builtin).unwrap();
        assert!(local.status.is_none());
    }

    #[test]
    fn a_reachable_host_remembers_where_its_data_directory_is() {
        let data = ScratchDir::new("host-reachable");
        let transport = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::stdout(crate::remote::testing::connection_stdout(
                Some(("/home/linuxbrew/.linuxbrew/bin/node", "v26.0.0")),
                None,
            )),
        );
        let state = host_state(&data, crate::config::Config::default(), transport);
        let host = create_host_record(&state, host_input("实验室", "lab")).unwrap();

        let test = block_on(test_host_connection_for(&state, &host.id)).unwrap();

        assert!(test.ok);
        assert_eq!(
            test.node.as_ref().map(|t| t.version.as_str()),
            Some("v26.0.0")
        );
        assert!(test.pnpm.is_none(), "那台机器没有 pnpm，如实说没有");
        assert!(!test.data_dir_exists);

        let saved = list_hosts_with_status(&state)
            .unwrap()
            .into_iter()
            .find(|v| v.host.id == host.id)
            .unwrap();
        assert_eq!(
            saved.host.data_dir.as_deref(),
            Some(std::path::Path::new("/home/demo/.local/share/dsh-launcher")),
            "远端报出来的数据目录要记下来"
        );
        assert_eq!(
            saved.status.unwrap().state,
            crate::config::HostState::Reachable
        );
    }

    #[test]
    fn a_typed_tilde_data_directory_is_stored_as_that_machine_settled_it() {
        let data = ScratchDir::new("host-tilde-data-dir");
        let transport = crate::remote::testing::FakeTransport::new()
            .answering(crate::remote::testing::FakeAnswer::stdout(
                crate::remote::testing::connection_stdout_with_dir(
                    "/home/demo/dsh",
                    Some(("/usr/bin/node", "v22.11.0")),
                    None,
                ),
            ))
            .answering(crate::remote::testing::FakeAnswer::stdout(
                crate::remote::testing::marked(r#"{"versions":[]}"#),
            ));
        let state = host_state(&data, crate::config::Config::default(), transport.clone());
        let host = create_host_record(
            &state,
            HostInput {
                data_dir: Some("~/dsh".into()),
                ..host_input("实验室", "lab")
            },
        )
        .unwrap();
        assert_eq!(
            host.data_dir.as_deref(),
            Some(std::path::Path::new("~/dsh")),
            "存的时候记的是用户打的那一份"
        );

        let test = block_on(test_host_connection_for(&state, &host.id)).unwrap();

        assert!(test.ok);
        assert_eq!(test.data_dir.as_deref(), Some("/home/demo/dsh"));
        let saved = list_hosts_with_status(&state)
            .unwrap()
            .into_iter()
            .find(|v| v.host.id == host.id)
            .unwrap();
        assert_eq!(
            saved.host.data_dir.as_deref(),
            Some(std::path::Path::new("/home/demo/dsh")),
            "那台机器 settle 出来的绝对路径要写回记录"
        );

        block_on(list_versions_for(&state, Some(&host.id))).unwrap();

        let script = transport.last_script();
        assert!(
            script.contains("dsh_versions_dir='/home/demo/dsh/versions'"),
            "后面的脚本拿到的是 settle 过的绝对路径：{script}"
        );
        assert!(!script.contains('~'), "literal 波浪号不能进脚本：{script}");
    }

    #[test]
    fn a_data_directory_that_cannot_be_settled_leaves_the_record_alone() {
        let data = ScratchDir::new("host-relative-data-dir");
        let transport = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::stdout(crate::remote::testing::marked(
                r#"{"os":"Linux","release":"6.8.0","arch":"x86_64","home":"/home/demo","data_dir":null,"data_dir_problem":"请填写绝对路径（以 / 开头），或用 ~ 表示那台机器的家目录：dsh","data_dir_exists":false,"node":null,"pnpm":null}"#,
            )),
        );
        let state = host_state(&data, crate::config::Config::default(), transport.clone());
        let host = create_host_record(
            &state,
            HostInput {
                data_dir: Some("dsh".into()),
                ..host_input("实验室", "lab")
            },
        )
        .unwrap();

        let test = block_on(test_host_connection_for(&state, &host.id)).unwrap();

        assert!(test.ok, "机器答了就是答了，这跟「连不上」不是一回事");
        assert_eq!(test.kind, None);
        assert!(test.data_dir.is_none());
        assert!(
            test.data_dir_problem
                .unwrap_or_default()
                .contains("绝对路径"),
            "页面要拿到理由"
        );
        let saved = list_hosts_with_status(&state)
            .unwrap()
            .into_iter()
            .find(|v| v.host.id == host.id)
            .unwrap();
        assert_eq!(
            saved.host.data_dir.as_deref(),
            Some(std::path::Path::new("dsh")),
            "记不住的路径就原样留着，等人改"
        );
        assert_eq!(
            saved.status.unwrap().state,
            crate::config::HostState::Reachable,
            "一个数据目录写错，不能让这台机器变成「不可达」"
        );
    }

    #[test]
    fn a_data_directory_that_is_not_absolute_is_refused_instead_of_guessed_at() {
        let data = ScratchDir::new("host-unsettled-data-dir");
        let mut host = remote_host("host-lab", "lab");
        host.data_dir = Some(std::path::PathBuf::from("~/dsh"));
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new();
        let state = host_state(&data, cfg, fake.clone());

        let refused = block_on(list_versions_for(&state, Some("host-lab"))).unwrap_err();

        assert!(refused.contains("~/dsh"), "理由要说出记的是什么：{refused}");
        assert!(refused.contains("测试连接"), "还要说怎么办：{refused}");
        assert!(
            fake.calls().is_empty(),
            "不能拿一个 literal 波浪号去问那台机器：{:?}",
            fake.calls()
        );
    }

    #[test]
    fn a_configured_data_directory_is_what_the_remote_is_asked_to_check() {
        let data = ScratchDir::new("host-data-dir");
        let fake = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::stdout(
                crate::remote::testing::connection_stdout_with_dir(
                    "/srv/dsh launcher",
                    Some(("/usr/bin/node", "v22.11.0")),
                    Some(("/usr/bin/pnpm", "11.0.0")),
                ),
            ),
        );
        let state = host_state(&data, crate::config::Config::default(), fake.clone());
        let mut host = remote_host("host-lab", "lab");
        host.data_dir = Some(std::path::PathBuf::from("/srv/dsh/../dsh launcher"));
        state.config.lock().unwrap().hosts.push(host.clone());

        let test = block_on(test_host_connection_for(&state, &host.id)).unwrap();

        assert!(test.ok);
        let script = fake.last_script();
        assert!(
            script.contains("dsh_configured='/srv/dsh/../dsh launcher'"),
            "用户填的数据目录要原样问那台机器：{script}"
        );
        let saved = list_hosts_with_status(&state)
            .unwrap()
            .into_iter()
            .find(|v| v.host.id == host.id)
            .unwrap();
        assert_eq!(
            saved.host.data_dir.as_deref(),
            Some(std::path::Path::new("/srv/dsh launcher")),
            "那台机器 settle 出来的绝对路径要写回记录，不是用户打的那一份"
        );
    }

    #[test]
    fn editing_a_host_keeps_its_id_and_its_builtin_flag() {
        let data = ScratchDir::new("host-edit");
        let state = host_state(
            &data,
            crate::config::Config::default(),
            crate::remote::testing::idle(),
        );

        let updated = block_on(update_host_record(
            &state,
            crate::config::LOCAL_HOST_ID,
            HostInput {
                display_name: "这台 Mac".into(),
                ssh_target: "someone@elsewhere".into(),
                ..host_input("", "")
            },
        ))
        .unwrap();

        assert_eq!(updated.id, crate::config::LOCAL_HOST_ID);
        assert!(updated.builtin, "编辑不该丢掉内置标记");
        assert!(updated.ssh_target.is_empty(), "本机不经过 ssh");
        assert_eq!(updated.display_name, "这台 Mac");
    }

    #[test]
    fn host_form_commands_validate_the_ssh_target_and_keep_an_accepted_port() {
        let data = ScratchDir::new("host-target-options");
        let state = host_state(&data, Config::default(), crate::remote::testing::idle());
        let error = create_host_record(&state, host_input("A", "lab -S none")).unwrap_err();
        assert!(error.contains("SSH 目标"), "{error}");

        let host = create_host_record(&state, host_input("A", "lab")).unwrap();
        let error = block_on(update_host_record(
            &state,
            &host.id,
            host_input("B", "lab -o ControlPersist=no"),
        ))
        .unwrap_err();
        assert!(error.contains("-p 2222"), "{error}");
        assert_eq!(state.config.lock().unwrap().hosts[1].display_name, "A");

        let updated = block_on(update_host_record(
            &state,
            &host.id,
            host_input("B", "  dev@lab -p 2222  "),
        ))
        .unwrap();
        assert_eq!(updated.ssh_target, "dev@lab -p 2222");
    }

    #[test]
    fn a_saved_host_with_resources_can_remove_multiplex_options_without_retargeting() {
        let data = ScratchDir::new("host-target-repair");
        let host = remote_host("host-old", "dev@fixture.invalid -p 2222 -M -S none");
        let mut cfg = Config::default();
        cfg.hosts.push(host.clone());
        cfg.homes.push(DshHome {
            id: "home-old".into(),
            name: "A".into(),
            path: "/home/dev/.dsh".into(),
            host_id: host.id.clone(),
        });
        let transport = crate::remote::testing::FakeTransport::new();
        let state = host_state(&data, cfg, transport.clone());

        let error = block_on(test_host_connection_for(&state, &host.id)).unwrap_err();
        assert!(error.contains("SSH 目标"), "{error}");
        assert!(transport.calls().is_empty());

        for target in [
            "other@fixture.invalid -p 2222",
            "dev@fixture.invalid -p 2223",
            "dev@fixture.invalid",
        ] {
            let error = block_on(update_host_record(
                &state,
                &host.id,
                host_input("A", target),
            ))
            .unwrap_err();
            assert!(error.contains("已有资源"), "{error}");
        }

        let updated = block_on(update_host_record(
            &state,
            &host.id,
            host_input("A", "-p 2222 dev@fixture.invalid"),
        ))
        .unwrap();
        assert_eq!(updated.id, host.id);
        assert_eq!(updated.ssh_target, "-p 2222 dev@fixture.invalid");
        assert_eq!(state.config.lock().unwrap().homes[0].host_id, host.id);
    }

    #[test]
    fn host_edits_reject_duplicate_targets_and_retargeting_registered_resources() {
        let data = ScratchDir::new("host-target-guard");
        let state = host_state(&data, Config::default(), crate::remote::testing::idle());
        let first = create_host_record(&state, host_input("A", "alpha")).unwrap();
        let second = create_host_record(&state, host_input("B", "beta")).unwrap();
        assert!(block_on(update_host_record(
            &state,
            &second.id,
            host_input("B", " alpha ")
        ))
        .unwrap_err()
        .contains("已经有一台主机"));
        commit_config(&state, |cfg| {
            cfg.homes.push(DshHome {
                id: "h-alpha".into(),
                name: "A".into(),
                path: "/synthetic/alpha".into(),
                host_id: first.id.clone(),
            });
            Ok(())
        })
        .unwrap();
        assert!(block_on(update_host_record(
            &state,
            &first.id,
            host_input("A", "different")
        ))
        .unwrap_err()
        .contains("已有资源"));
        assert_eq!(state.config.lock().unwrap().hosts[1].ssh_target, "alpha");
    }

    #[tokio::test]
    async fn remote_data_dir_edits_preserve_the_run_record_used_after_restart() {
        use crate::remote::testing::{
            connection_stdout_with_dir, file_stdout, FakeAnswer, FakeTransport,
        };
        use tauri::Manager;

        let data = ScratchDir::new("host-run-record-root");
        let host = server_host("host-lab", None);
        let old_dir = host.data_dir(data.path()).unwrap();
        let old_path = old_dir.to_str().unwrap();
        let mut cfg = remote_home_cfg(&host, "/home/fixture/.dsh");
        cfg.versions.push(DshVersion {
            id: "v1".into(),
            version: "1.0".into(),
            dir: old_dir.join("versions/1.0"),
            host_id: host.id.clone(),
        });
        let transport = FakeTransport::new().answering(FakeAnswer::stdout(
            connection_stdout_with_dir("/different", None, None),
        ));
        let state = host_state(&data, cfg, transport.clone());
        let edit = |dir: Option<&str>| HostInput {
            data_dir: dir.map(str::to_string),
            ..host_input("Edited host", &host.ssh_target)
        };
        update_host_record(&state, &host.id, edit(Some(old_path)))
            .await
            .unwrap();
        for dir in [Some("/different"), None] {
            let err = update_host_record(&state, &host.id, edit(dir))
                .await
                .unwrap_err();
            assert!(err.contains("停机查证"), "{err}");
        }
        let err = test_host_connection_for(&state, &host.id)
            .await
            .unwrap_err();
        assert!(err.contains("停机查证"), "{err}");
        assert_eq!(transport.calls().len(), 1);

        let persisted = crate::config::load_config(&state.config_path).unwrap();
        let saved = crate::config::resolve_host(&persisted, Some(&host.id)).unwrap();
        assert_eq!(saved.data_dir.as_deref(), Some(old_dir.as_path()));
        assert_eq!(saved.display_name, "Edited host");

        let transport = FakeTransport::new()
            .answering(FakeAnswer::stdout(file_stdout(
                br#"{"i-lab":{"pid":4242,"started_at":117384720,"profile":"web"}}"#,
            )))
            .answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "fixture disconnected",
            ));
        let app = tauri::test::mock_app();
        app.manage(host_state(&data, persisted, transport.clone()));
        let state = app.state::<AppState>();
        let err = delete_instance_in(app.handle(), &state, "i-lab", Some(&host.id))
            .await
            .unwrap_err();
        assert!(err.contains("fixture disconnected"), "{err}");
        assert_eq!(state.config.lock().unwrap().instances[0].id, "i-lab");
        assert_eq!(transport.calls().len(), 2);
        let calls = format!("{:?}", transport.calls());
        assert!(
            calls.contains(&as_text(&old_dir.join("running.json"))),
            "{calls}"
        );
        assert!(transport.last_script().contains("4242"));
    }

    #[tokio::test]
    async fn an_old_connection_test_cannot_publish_after_editing_the_host() {
        use std::future::{poll_fn, Future};

        let data = ScratchDir::new("host-stale-probe");
        let transport = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::stdout(
                crate::remote::testing::connection_stdout_with_dir("/synthetic/old", None, None),
            ),
        );
        let state = host_state(&data, Config::default(), transport.clone());
        let host = create_host_record(&state, host_input("A", "alpha")).unwrap();
        let guard = process::lock_lifecycle(&state).await.unwrap();
        let edit = update_host_record(
            &state,
            &host.id,
            HostInput {
                data_dir: Some("/synthetic/new".into()),
                ..host_input("A", "beta")
            },
        );
        let probe = test_host_connection_for(&state, &host.id);
        tokio::pin!(edit, probe);
        assert!(poll_fn(|cx| std::task::Poll::Ready(edit.as_mut().poll(cx).is_pending())).await);
        assert!(poll_fn(|cx| std::task::Poll::Ready(probe.as_mut().poll(cx).is_pending())).await);
        assert_eq!(transport.calls().len(), 1);
        drop(guard);
        edit.await.unwrap();
        assert!(probe.await.unwrap_err().contains("已更新"));
        assert!(state.host_status(&host.id).is_none());
        let persisted = crate::config::load_config(&state.config_path).unwrap();
        let host = crate::config::resolve_host(&persisted, Some(&host.id)).unwrap();
        assert_eq!(host.ssh_target, "beta");
        assert_eq!(host.data_dir.as_deref(), Some(Path::new("/synthetic/new")));
    }

    #[test]
    fn a_failed_host_creation_does_not_leave_a_record_in_memory() {
        let data = ScratchDir::new("host-config-failure");
        let state = host_state(&data, Config::default(), crate::remote::testing::idle());
        let blocked = state.config_path.with_extension("json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(create_host_record(&state, host_input("A", "alpha")).is_err());
        assert_eq!(state.config.lock().unwrap().hosts.len(), 1);
        std::fs::remove_dir(blocked).unwrap();
        create_host_record(&state, host_input("B", "beta")).unwrap();
        let persisted = crate::config::load_config(&state.config_path).unwrap();
        assert_eq!(persisted.hosts.len(), 2);
        assert!(!persisted
            .hosts
            .iter()
            .any(|host| host.ssh_target == "alpha"));
    }

    #[test]
    fn editing_a_host_keeps_its_toolchain_and_its_picks() {
        let data = ScratchDir::new("host-edit-toolchain");
        let mut lab = remote_host("host-lab", "lab");
        lab.toolchain = crate::config::ToolchainBinding {
            node: Some(crate::config::BoundTool {
                path: std::path::PathBuf::from("/opt/node/bin/node"),
                version: "v22.14.0".into(),
            }),
            pnpm: None,
        };
        lab.toolchain_overrides = crate::config::ToolchainOverrides {
            node: Some(std::path::PathBuf::from("/opt/pick/node")),
            pnpm: None,
        };
        let state = host_state(
            &data,
            crate::config::Config {
                hosts: vec![Host::local(), lab],
                ..Default::default()
            },
            crate::remote::testing::idle(),
        );

        let updated = block_on(update_host_record(
            &state,
            "host-lab",
            host_input("实验室", "lab"),
        ))
        .unwrap();

        assert_eq!(updated.display_name, "实验室");
        assert_eq!(
            updated
                .toolchain
                .node
                .as_ref()
                .map(|bound| bound.path.clone()),
            Some(std::path::PathBuf::from("/opt/node/bin/node")),
            "探测结论不该被表单抹掉"
        );
        assert_eq!(
            updated.toolchain_overrides.node,
            Some(std::path::PathBuf::from("/opt/pick/node")),
            "用户指定的路径不该被表单抹掉"
        );
    }

    #[test]
    fn deleting_a_host_drops_only_its_own_records() {
        let data = ScratchDir::new("host-delete");
        let local = Host::local();
        let lab = remote_host("host-lab", "lab");
        let mut cfg = crate::config::Config {
            hosts: vec![local.clone(), lab.clone()],
            homes: vec![
                crate::config::DshHome {
                    id: "h-local".into(),
                    name: "本机 HOME".into(),
                    path: data.path().join("local-home"),
                    host_id: local.id.clone(),
                },
                crate::config::DshHome {
                    id: "h-lab".into(),
                    name: "服务器 HOME".into(),
                    path: std::path::PathBuf::from("/home/u/.dsh"),
                    host_id: lab.id.clone(),
                },
            ],
            versions: vec![crate::config::DshVersion {
                id: "v-lab".into(),
                version: "0.1.0-rc.6".into(),
                dir: std::path::PathBuf::from(
                    "/home/u/.local/share/dsh-launcher/versions/0.1.0-rc.6",
                ),
                host_id: lab.id.clone(),
            }],
            instances: vec![
                crate::config::DshInstance {
                    id: "i-lab".into(),
                    name: "服务器实例".into(),
                    version_id: "v-lab".into(),
                    home_id: "h-lab".into(),
                    host_id: lab.id.clone(),
                    env_overrides: Default::default(),
                    default_profile: None,
                    last_profile: None,
                    icon: None,
                    port: None,
                },
                crate::config::DshInstance {
                    id: "i-local".into(),
                    name: "本机实例".into(),
                    version_id: "v-local".into(),
                    home_id: "h-local".into(),
                    host_id: local.id.clone(),
                    env_overrides: Default::default(),
                    default_profile: None,
                    last_profile: None,
                    icon: None,
                    port: None,
                },
            ],
            ..Default::default()
        };
        cfg.settings.last_instance_id = Some("i-lab".into());
        let state = host_state(&data, cfg, crate::remote::testing::idle());

        block_on(delete_host_record(&state, "host-lab")).unwrap();

        let cfg = state.config.lock().unwrap();
        assert_eq!(cfg.hosts.len(), 1, "只剩本机");
        assert!(cfg.hosts[0].builtin);
        assert_eq!(
            cfg.homes.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["h-local"],
            "另一台主机的 HOME 记录不该被带走"
        );
        assert!(cfg.versions.is_empty(), "那台主机的版本记录跟着主机走");
        assert_eq!(
            cfg.instances
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec!["i-local"]
        );
        assert_eq!(
            cfg.settings.last_instance_id, None,
            "被删掉的实例不该还被记成最近用的"
        );
        drop(cfg);

        let err = block_on(delete_host_record(&state, crate::config::LOCAL_HOST_ID)).unwrap_err();
        assert!(err.contains("本机"), "{err}");
    }

    #[test]
    fn deleting_a_host_releases_the_running_entries_it_left_behind() {
        let data = ScratchDir::new("host-delete-running");
        let lab = remote_host("host-lab", "lab");
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), lab.clone()],
            instances: vec![crate::config::DshInstance {
                id: "i-lab".into(),
                name: "服务器实例".into(),
                version_id: "v-lab".into(),
                home_id: "h-lab".into(),
                host_id: lab.id.clone(),
                env_overrides: Default::default(),
                default_profile: None,
                last_profile: None,
                icon: None,
                port: None,
            }],
            ..Default::default()
        };
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        let run = crate::process::RemoteRun {
            host_id: lab.id.clone(),
            host: crate::ssh::RemoteHost::of(&lab, data.path()).unwrap(),
            remote_url: Some("http://127.0.0.1:41234/?token=LauncherTokenForTests".into()),
            pid: 4242,
            started_at: Some(1),
            data_dir: std::path::PathBuf::from("/home/demo/.local/share/dsh-launcher"),
            log_path: "/home/demo/.local/share/dsh-launcher/logs/i-lab.log".into(),
        };
        block_on(async {
            state.running.lock().await.insert(
                "i-lab".into(),
                crate::process::RunningInstance {
                    home_id: String::new(),
                    local_pid: None,
                    fixed_port: None,
                    kill: std::sync::Arc::new(tokio::sync::Notify::new()),
                    profile: "web".into(),
                    url: Some("http://127.0.0.1:41234/?token=LauncherTokenForTests".into()),
                    adopted: None,
                    remote: Some(run),
                },
            );
        });

        block_on(delete_host_record(&state, "host-lab")).unwrap();

        assert!(
            block_on(async { state.running.lock().await.is_empty() }),
            "删除主机后不该还留着它的运行条目"
        );
        assert!(
            state.config.lock().unwrap().instances.is_empty(),
            "那条实例记录跟着主机走"
        );
    }

    #[test]
    fn a_legacy_duplicate_host_delete_withdraws_only_its_own_forward() {
        use crate::remote::testing::{FakeAnswer, FakeCall, FakeTransport};

        let data = ScratchDir::new("duplicate-host-withdrawal");
        let removed = remote_host("host-remove", "fixture-target");
        let kept = remote_host("host-keep", "fixture-target");
        let cfg = Config {
            hosts: vec![Host::local(), removed.clone(), kept.clone()],
            ..Default::default()
        };
        let fake = FakeTransport::new()
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::Done);
        let state = host_state(&data, cfg, fake.clone());
        let remote = crate::ssh::RemoteHost::of(&removed, data.path()).unwrap();
        block_on(async {
            crate::tunnel::reachable_url(&state, &remote, "http://127.0.0.1:80/")
                .await
                .unwrap();
            delete_host_record(&state, &removed.id).await.unwrap();
        });
        assert!(matches!(
            fake.calls().as_slice(),
            [FakeCall::OpenForward { .. }, FakeCall::CloseForward { .. }]
        ));
        assert!(state
            .config
            .lock()
            .unwrap()
            .hosts
            .iter()
            .any(|host| host.id == kept.id));
    }

    #[test]
    fn a_host_needs_a_name_and_a_target_and_only_one_per_machine() {
        let data = ScratchDir::new("host-validate");
        let state = host_state(
            &data,
            crate::config::Config::default(),
            crate::remote::testing::idle(),
        );

        assert!(create_host_record(&state, host_input("  ", "lab")).is_err());
        assert!(create_host_record(&state, host_input("实验室", "  ")).is_err());

        create_host_record(&state, host_input("实验室", "lab")).unwrap();
        let again = create_host_record(&state, host_input("另一个名字", " lab ")).unwrap_err();
        assert!(
            again.contains("实验室"),
            "重复的 ssh 目标要指名道姓：{again}"
        );
    }

    #[test]
    fn the_local_host_has_no_connection_to_test() {
        let data = ScratchDir::new("host-local-test");
        let state = host_state(
            &data,
            crate::config::Config::default(),
            crate::remote::testing::idle(),
        );

        let err = block_on(test_host_connection_for(
            &state,
            crate::config::LOCAL_HOST_ID,
        ))
        .unwrap_err();
        assert!(err.contains("本机"), "{err}");

        let missing = block_on(test_host_connection_for(&state, "host-nope")).unwrap_err();
        assert!(missing.contains("主机不存在"), "{missing}");
    }

    #[test]
    fn remove_dedicated_home_deletes_the_dedicated_path() {
        let data = ScratchDir::new("t7-dedicated");
        let home = dedicated_home_path(data.path(), "0.1.0-rc.6");
        std::fs::create_dir_all(home.join("storages")).unwrap();
        std::fs::write(home.join("storages/session.json"), "{}").unwrap();

        remove_local_version_dir(&home).unwrap();

        assert!(!home.exists(), "专属数据目录应被删除");
    }

    #[test]
    fn remove_dedicated_home_missing_path_is_not_an_error() {
        let data = ScratchDir::new("t7-missing");
        let path = dedicated_home_path(data.path(), "0.1.0-rc.6");
        assert!(!path.exists());
        remove_local_version_dir(&path).unwrap();
    }

    #[test]
    fn remove_dedicated_home_leaves_other_paths_alone() {
        let data = ScratchDir::new("t7-only-by-path");
        let user_dsh = data.path().join(".dsh");
        let user_home = data.path().join("user-specified-home");
        std::fs::create_dir_all(user_dsh.join("sessions")).unwrap();
        std::fs::create_dir_all(user_home.join("sessions")).unwrap();
        let target = dedicated_home_path(data.path(), "0.1.0-rc.6");
        std::fs::create_dir_all(&target).unwrap();
        let sibling = dedicated_home_path(data.path(), "0.1.0-rc.5");
        std::fs::create_dir_all(&sibling).unwrap();

        remove_local_version_dir(&target).unwrap();

        assert!(!target.exists());
        assert!(sibling.exists(), "别的版本专属数据目录不受影响");
        assert!(user_dsh.join("sessions").is_dir(), "~/.dsh 不受影响");
        assert!(
            user_home.join("sessions").is_dir(),
            "用户指定的 HOME 不受影响"
        );
    }

    #[test]
    fn remove_dedicated_home_record_drops_only_that_path() {
        let data_dir = std::path::Path::new("/data/launcher");
        let local = crate::config::Host::local();
        let remote = crate::config::Host {
            id: "host-server".into(),
            display_name: "服务器".into(),
            ssh_target: "zjq_aliyun".into(),
            registry: None,
            extra_env: Default::default(),
            data_dir: Some(std::path::PathBuf::from(
                "/home/u/.local/share/dsh-launcher",
            )),
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        };
        let cfg = crate::config::Config {
            hosts: vec![local.clone(), remote.clone()],
            versions: vec![DshVersion {
                id: "v1".into(),
                version: "0.1.0-rc.6".into(),
                dir: data_dir.join("versions/0.1.0-rc.6"),
                host_id: local.id.clone(),
            }],
            homes: vec![
                crate::config::DshHome {
                    id: "h-version".into(),
                    name: "0.1.0-rc.6".into(),
                    path: dedicated_home_path(data_dir, "0.1.0-rc.6"),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
                crate::config::DshHome {
                    id: "h-user-dsh".into(),
                    name: "用户默认".into(),
                    path: std::path::PathBuf::from("/Users/me/.dsh"),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
                crate::config::DshHome {
                    id: "h-sibling".into(),
                    name: "0.1.0-rc.5".into(),
                    path: dedicated_home_path(data_dir, "0.1.0-rc.5"),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
                crate::config::DshHome {
                    id: "h-remote-same-path".into(),
                    name: "0.1.0-rc.6".into(),
                    path: dedicated_home_path(data_dir, "0.1.0-rc.6"),
                    host_id: "host-server".into(),
                },
            ],
            ..Default::default()
        };

        let removal = VersionRemoval::prepare(&cfg, data_dir, "v1", None, None, false).unwrap();
        assert_eq!(removal.home_ids, ["h-version"]);
    }

    #[test]
    fn remove_version_deletes_the_dedicated_home_record_and_directory() {
        let data = ScratchDir::new("remove-version");
        let local = crate::config::Host::local();
        let remote = crate::config::Host {
            id: "host-server".into(),
            display_name: "服务器".into(),
            ssh_target: "zjq_aliyun".into(),
            registry: None,
            extra_env: Default::default(),
            data_dir: Some(std::path::PathBuf::from(
                "/home/u/.local/share/dsh-launcher",
            )),
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        };
        let version = "0.1.0-rc.6";
        let dedicated = dedicated_home_path(data.path(), version);
        std::fs::create_dir_all(dedicated.join("storages")).unwrap();
        let sibling = dedicated_home_path(data.path(), "0.1.0-rc.5");
        std::fs::create_dir_all(&sibling).unwrap();

        let cfg = crate::config::Config {
            hosts: vec![local.clone(), remote],
            versions: vec![crate::config::DshVersion {
                id: "v-rc6".into(),
                version: version.into(),
                dir: data.path().join("versions").join(version),
                host_id: crate::config::LOCAL_HOST_ID.into(),
            }],
            homes: vec![
                crate::config::DshHome {
                    id: "h-dedicated".into(),
                    name: version.into(),
                    path: dedicated.clone(),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
                crate::config::DshHome {
                    id: "h-remote-same-path".into(),
                    name: version.into(),
                    path: dedicated.clone(),
                    host_id: "host-server".into(),
                },
                crate::config::DshHome {
                    id: "h-sibling".into(),
                    name: "0.1.0-rc.5".into(),
                    path: sibling.clone(),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
            ],
            ..Default::default()
        };

        let removal =
            VersionRemoval::prepare(&cfg, data.path(), "v-rc6", None, None, false).unwrap();
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        block_on(removal.finish(&state, None)).unwrap();
        let cfg = state.config.lock().unwrap();

        assert_eq!(
            cfg.homes.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["h-remote-same-path", "h-sibling"],
            "记录与目录一起走，别的路径与别的主机的记录都留下"
        );
        assert!(!dedicated.exists(), "专属数据目录被删除");
        assert!(sibling.exists(), "别的版本专属数据目录不受影响");
    }

    #[test]
    fn a_version_removal_preserves_a_dedicated_home_used_by_another_version() {
        let data = ScratchDir::new("shared-dedicated-home");
        let mut cfg = local_profile_config(&data);
        let dedicated = dedicated_home_path(data.path(), &cfg.versions[0].version);
        std::fs::create_dir_all(dedicated.join("sessions")).unwrap();
        std::fs::write(dedicated.join("sessions/fixture"), "kept").unwrap();
        cfg.homes[0].path = dedicated.clone();
        cfg.instances[0].icon = Some("local".into());
        let removed_icon = crate::icons::instance_icon_path(&cfg, &cfg.instances[0]).unwrap();
        std::fs::create_dir_all(removed_icon.parent().unwrap()).unwrap();
        std::fs::write(&removed_icon, "fixture icon").unwrap();
        cfg.versions.push(DshVersion {
            id: "v-other".into(),
            version: "2.0".into(),
            dir: data.path().join("versions/2.0"),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        });
        cfg.instances.push(DshInstance {
            version_id: "v-other".into(),
            home_id: "h-lab".into(),
            ..instance_record("i-other", "Other instance", crate::config::LOCAL_HOST_ID)
        });
        let removal = VersionRemoval::prepare(&cfg, data.path(), "v1", None, None, false).unwrap();
        assert!(removal.home.is_none());
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        let view = block_on(list_versions_for_at(&state, None, None)).unwrap();
        assert_eq!(view[0].dedicated_home_users, ["Other instance"]);
        block_on(removal.finish(&state, None)).unwrap();
        let cfg = state.config.lock().unwrap();
        assert_eq!(cfg.versions[0].id, "v-other");
        assert_eq!(cfg.instances[0].id, "i-other");
        assert_eq!(cfg.homes[0].id, "h-lab");
        let [pending] = cfg.pending_icon_cleanup.as_slice() else {
            panic!("实例随版本删除时应保存待清理图标");
        };
        assert_eq!(pending.path, removed_icon);
        assert_eq!(
            std::fs::read_to_string(dedicated.join("sessions/fixture")).unwrap(),
            "kept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_home_aliases_keep_their_own_records_and_protect_referenced_data() {
        use std::os::unix::fs::symlink;

        let data = ScratchDir::new("dedicated-home-alias");
        let mut cfg = local_profile_config(&data);
        let dedicated = dedicated_home_path(data.path(), &cfg.versions[0].version);
        std::fs::create_dir_all(dedicated.join("sessions")).unwrap();
        std::fs::write(dedicated.join("sessions/history"), "kept").unwrap();
        cfg.homes[0].path = dedicated.clone();
        cfg.versions.push(DshVersion {
            id: "v-other".into(),
            version: "2.0".into(),
            dir: data.path().join("versions/2.0"),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        });
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        let alias = data.path().canonicalize().unwrap().join("user-home");
        symlink(&dedicated, &alias).unwrap();
        let registered = block_on(create_home_record_in(
            &state,
            "Alias",
            alias.to_str().unwrap(),
            None,
        ))
        .unwrap();
        assert_ne!(registered.id, "h-lab");
        assert_eq!(registered.path, alias);

        let mut cfg = crate::config::load_config(&state.config_path).unwrap();
        assert!(cfg.homes.iter().any(|home| home.id == registered.id));
        assert!(cfg.homes.iter().any(|home| home.id == "h-lab"));

        cfg.instances.push(DshInstance {
            version_id: "v-other".into(),
            home_id: registered.id.clone(),
            ..instance_record("i-other", "Alias user", crate::config::LOCAL_HOST_ID)
        });
        *state.config.lock().unwrap() = cfg;

        let other_home = data.path().join("other-home");
        std::fs::create_dir(&other_home).unwrap();
        std::fs::remove_file(&alias).unwrap();
        symlink(&other_home, &alias).unwrap();
        let unreferenced = VersionRemoval::prepare(
            &state.config.lock().unwrap(),
            data.path(),
            "v1",
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(unreferenced.home_ids, ["h-lab"]);

        std::fs::remove_file(&alias).unwrap();
        symlink(&dedicated, &alias).unwrap();
        let view = block_on(list_versions_for_at(&state, None, None)).unwrap();
        assert_eq!(view[0].dedicated_home_users, ["Alias user"]);
        let removal = VersionRemoval::prepare(
            &state.config.lock().unwrap(),
            data.path(),
            "v1",
            None,
            None,
            false,
        )
        .unwrap();
        assert!(removal.home.is_none());

        block_on(unreferenced.finish(&state, None)).unwrap();
        let cfg = state.config.lock().unwrap();
        assert_eq!(cfg.versions[0].id, "v-other");
        assert_eq!(cfg.instances[0].home_id, registered.id);
        assert!(cfg.homes.iter().any(|home| home.id == "h-lab"));
        assert_eq!(
            std::fs::read_to_string(alias.join("sessions/history")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn version_removal_honors_the_home_retention_and_path_in_the_confirmation() {
        let data = ScratchDir::new("uninstall-confirmation");
        let cfg = local_profile_config(&data);
        assert!(
            VersionRemoval::prepare(&cfg, data.path(), "v1", None, None, true)
                .unwrap()
                .home
                .is_none()
        );
        assert!(VersionRemoval::prepare(
            &cfg,
            data.path(),
            "v1",
            None,
            Some("/synthetic/outdated"),
            false
        )
        .is_err());
    }

    #[tokio::test]
    async fn the_delete_entries_wait_for_lifecycle_and_keep_unconfirmed_remote_records() {
        use tauri::Manager;

        let data = ScratchDir::new("delete-remote-unconfirmed");
        let host = server_host("host-lab", None);
        let mut cfg = remote_home_cfg(&host, "/home/fixture/.dsh");
        cfg.versions.push(DshVersion {
            id: "v1".into(),
            version: "1.0".into(),
            dir: host.data_dir(data.path()).unwrap().join("versions/1.0"),
            host_id: host.id.clone(),
        });
        let unreachable = crate::remote::testing::FakeAnswer::fail(
            crate::ssh::HostErrorKind::Unreachable,
            "fixture disconnected",
        );
        let transport = crate::remote::testing::FakeTransport::new()
            .answering(unreachable.clone())
            .answering(unreachable);
        let app = tauri::test::mock_app();
        app.manage(host_state(&data, cfg, transport.clone()));
        let state = app.state::<AppState>();
        let guard = process::lock_lifecycle(&state).await.unwrap();
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            delete_instance_in(app.handle(), &state, "i-lab", Some(&host.id)),
        )
        .await
        .is_err());
        assert!(transport.calls().is_empty());
        drop(guard);

        assert!(delete_instance_in(app.handle(), &state, "i-lab", None)
            .await
            .is_err());
        assert!(transport.calls().is_empty());
        assert!(
            delete_instance_in(app.handle(), &state, "i-lab", Some(&host.id))
                .await
                .unwrap_err()
                .contains("fixture disconnected")
        );
        assert!(
            remove_version_in(app.handle(), &state, "v1", Some(&host.id), None, false)
                .await
                .unwrap_err()
                .contains("fixture disconnected")
        );
        assert_eq!(transport.calls().len(), 2);
        let cfg = state.config.lock().unwrap();
        assert_eq!(cfg.instances.len(), 1);
        assert_eq!(cfg.versions.len(), 1);
        assert_eq!(cfg.homes.len(), 1);
    }

    #[test]
    fn a_failed_remote_cleanup_keeps_registrations_and_can_be_retried() {
        let data = ScratchDir::new("uninstall-io-retry");
        let host = server_host("host-lab", None);
        let remote_dir = host.data_dir(data.path()).unwrap();
        let mut cfg = remote_home_cfg(&host, &as_text(&dedicated_home_path(&remote_dir, "1.0")));
        cfg.versions.push(DshVersion {
            id: "v1".into(),
            version: "1.0".into(),
            dir: remote_dir.join("versions/1.0"),
            host_id: host.id.clone(),
        });
        let removal =
            VersionRemoval::prepare(&cfg, data.path(), "v1", Some(&host.id), None, false).unwrap();
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(remote_ack())
            .answering(remote_ack())
            .answering(crate::remote::testing::FakeAnswer::failed(
                2,
                "fixture cleanup failed",
            ))
            .answering(remote_ack())
            .answering(remote_ack())
            .answering(remote_ack());
        let state = host_state(&data, cfg, fake);
        assert!(block_on(removal.finish(&state, None))
            .unwrap_err()
            .contains("fixture cleanup failed"));
        {
            let cfg = state.config.lock().unwrap();
            assert_eq!(cfg.instances.len(), 1);
            assert_eq!(cfg.versions.len(), 1);
            assert_eq!(cfg.homes.len(), 1);
        }
        block_on(removal.finish(&state, None)).unwrap();
        let cfg = state.config.lock().unwrap();
        assert!(cfg.instances.is_empty() && cfg.versions.is_empty() && cfg.homes.is_empty());
    }

    #[test]
    fn deleting_a_remote_version_removes_its_directory_and_home_there() {
        use crate::remote::testing::{marked, FakeAnswer, FakeCall, FakeTransport};

        let data = ScratchDir::new("remote-remove-version");
        let host = server_host("host-lab", None);
        let version = "0.1.0-rc.6";
        let remote_data = host.data_dir(data.path()).unwrap();
        let version_dir = remote_data.join("versions").join(version);
        let dedicated = host.dedicated_home_path(data.path(), version).unwrap();

        let cfg = crate::config::Config {
            hosts: vec![Host::local(), host.clone()],
            versions: vec![crate::config::DshVersion {
                id: "v-rc6".into(),
                version: version.into(),
                dir: version_dir.clone(),
                host_id: "host-lab".into(),
            }],
            homes: vec![
                crate::config::DshHome {
                    id: "h-dedicated".into(),
                    name: version.into(),
                    path: dedicated.clone(),
                    host_id: "host-lab".into(),
                },
                crate::config::DshHome {
                    id: "h-local-same-path".into(),
                    name: version.into(),
                    path: dedicated.clone(),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
            ],
            ..Default::default()
        };

        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked("{\"ok\":true}")))
            .answering(FakeAnswer::stdout(marked("{\"ok\":true}")))
            .answering(FakeAnswer::stdout(marked("{\"ok\":true}")));
        let removal =
            VersionRemoval::prepare(&cfg, data.path(), "v-rc6", Some(&host.id), None, false)
                .unwrap();
        let state = host_state(&data, cfg, fake.clone());
        block_on(removal.finish(&state, None)).unwrap();
        let cfg = state.config.lock().unwrap();

        assert!(cfg.versions.is_empty(), "版本记录随它一起走");
        assert_eq!(
            cfg.homes.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            vec!["h-local-same-path"],
            "只有那台主机上这个路径的记录被删；本机同名的路径是另一回事"
        );

        let removed: Vec<String> = fake
            .calls()
            .iter()
            .filter_map(|call| match call {
                FakeCall::Run(script) if script.contains("rm -rf -- \"$dsh_path\"") => {
                    Some(script.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(removed.len(), 2, "两个目录各删一次：{removed:?}");
        assert!(
            removed[0].contains(&format!("dsh_path='{}'", version_dir.display()))
                && removed[0].contains("rm -rf -- \"$dsh_path\""),
            "远端版本目录：{}",
            removed[0]
        );
        assert!(
            removed[1].contains(&dedicated.to_string_lossy().to_string()),
            "远端专属数据目录：{}",
            removed[1]
        );
        assert!(
            !data.path().join("versions").exists() && !data.path().join("homes").exists(),
            "远端路径不在本机，本机不该被碰"
        );
    }

    #[test]
    fn a_remote_directory_delete_outside_the_data_directory_is_refused() {
        use crate::remote::testing::{FakeAnswer, FakeTransport};

        let data = ScratchDir::new("remote-remove-guard");
        let host = server_host("host-lab", None);
        let fake = FakeTransport::new().answering(FakeAnswer::Done);
        let data_dir = host.data_dir(data.path()).unwrap();
        for outside in [
            PathBuf::from("/home/demo/.dsh"),
            data_dir.join("../synthetic"),
        ] {
            let cfg = Config {
                hosts: vec![Host::local(), host.clone()],
                versions: vec![DshVersion {
                    id: "v1".into(),
                    version: "1.0".into(),
                    dir: outside,
                    host_id: host.id.clone(),
                }],
                ..Default::default()
            };
            let removal =
                VersionRemoval::prepare(&cfg, data.path(), "v1", Some(&host.id), None, false)
                    .unwrap();
            let state = host_state(&data, cfg, fake.clone());
            assert!(block_on(removal.finish(&state, None))
                .unwrap_err()
                .contains("拒绝删除"));
        }
        assert!(
            fake.calls().is_empty(),
            "数据目录之外的路径一次都不该删：{:?}",
            fake.calls()
        );
    }

    #[test]
    fn remove_instance_keeps_version_and_home() {
        let data = ScratchDir::new("delete-instance");
        let home_dir = data.path().join("shared-home");
        std::fs::create_dir_all(&home_dir).unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.homes.push(crate::config::DshHome {
            id: "h1".into(),
            name: "shared".into(),
            path: home_dir.clone(),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        });
        cfg.versions.push(crate::config::DshVersion {
            id: "v1".into(),
            version: "0.1.0-rc.6".into(),
            dir: data.path().join("versions/0.1.0-rc.6"),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        });
        cfg.instances.push(crate::config::DshInstance {
            id: "i1".into(),
            name: "one".into(),
            version_id: "v1".into(),
            home_id: "h1".into(),
            host_id: crate::config::LOCAL_HOST_ID.into(),
            env_overrides: Default::default(),
            default_profile: None,
            last_profile: None,
            icon: None,
            port: None,
        });
        cfg.settings.last_instance_id = Some("i1".into());

        let pos = cfg.instances.iter().position(|i| i.id == "i1").unwrap();
        cfg.instances.remove(pos);
        if cfg.settings.last_instance_id.as_deref() == Some("i1") {
            cfg.settings.last_instance_id = None;
        }

        assert!(cfg.instances.is_empty(), "实例记录被删除");
        assert_eq!(cfg.versions.len(), 1, "版本不受影响");
        assert_eq!(cfg.homes.len(), 1, "DSH_HOME 不受影响");
        assert_eq!(cfg.settings.last_instance_id, None, "最近使用指针被清空");
        assert!(home_dir.is_dir(), "DSH_HOME 目录留在磁盘上");
    }

    #[test]
    fn a_remote_instances_terminal_opens_a_session_on_that_machine() {
        let data = ScratchDir::new("remote-terminal");
        let host = server_host("host-lab", None);
        let cfg = remote_home_cfg(&host, "/home/demo/.dsh");
        let fake = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::Names(vec!["profiles".to_string()]),
        );
        let state = host_state(&data, cfg, fake.clone());

        let (inst, home) = {
            let cfg = state.config.lock().unwrap();
            (cfg.instances[0].clone(), cfg.homes[0].clone())
        };
        let session = block_on(remote_terminal_session(&state, &host, &inst, &home, None)).unwrap();

        assert_eq!(
            fake.calls(),
            vec![crate::remote::testing::FakeCall::ListDir(
                "/home/demo/.dsh".to_string()
            )]
        );

        assert!(
            session.line.starts_with("ssh -t zjq_aliyun "),
            "本机终端要连上那台机器：{}",
            session.line
        );
        assert!(
            session.line.contains("cd ") && session.line.contains("/home/demo/.dsh"),
            "对面那一步要进到 DSH_HOME：{}",
            session.line
        );
        assert!(
            session.line.contains("DSH_HOME") && session.line.contains("DSH_LAUNCHER_INSTANCE"),
            "会话要带上实例的变量：{}",
            session.line
        );
        assert!(
            session.label.contains("zjq") || session.label.contains("服务器"),
            "窗口标题要说清是哪台机器上的哪个实例：{}",
            session.label
        );
        assert!(
            !data.path().join("scripts").exists(),
            "远端会话不在本机写脚本文件"
        );
    }

    #[test]
    fn the_machine_actions_report_an_unreachable_host() {
        use crate::remote::testing::{FakeAnswer, FakeTransport};
        let data = ScratchDir::new("remote-actions-down");
        let host = server_host("host-lab", None);
        let cfg = remote_home_cfg(&host, "/home/demo/.dsh");
        let fake = FakeTransport::new()
            .answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "ssh: connect to host zjq_aliyun port 22: Connection refused",
            ))
            .answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "ssh: connect to host zjq_aliyun port 22: Connection refused",
            ));
        let state = host_state(&data, cfg, fake.clone());

        let (inst, home) = {
            let cfg = state.config.lock().unwrap();
            (cfg.instances[0].clone(), cfg.homes[0].clone())
        };
        let err = block_on(remote_terminal_session(&state, &host, &inst, &home, None)).unwrap_err();
        assert!(err.contains("连不上"), "终端要说清是连不上：{err}");
        assert!(err.contains("服务器"), "还要说清是哪台机器：{err}");
        assert!(err.contains("Connection refused"), "原因来自 ssh：{err}");

        let err = block_on(fetch_remote_log(
            &state,
            &host,
            "/home/demo/.local/share/dsh-launcher/logs/i-lab.log",
            "i-lab",
        ))
        .unwrap_err();
        assert!(err.contains("连不上"), "日志要说清是连不上：{err}");
        assert!(err.contains("Connection refused"), "原因来自 ssh：{err}");
    }

    #[cfg(unix)]
    #[test]
    fn local_terminal_delivers_env_through_a_private_pipe_and_preserves_existing_scripts() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let data = ScratchDir::new("local-terminal-pipe");
        let scripts = data.path().join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        let existing = scripts.join("term_i1.sh");
        std::fs::write(&existing, "user script").unwrap();
        let child = launch_local_terminal(
            data.path(),
            "export TEST_ENV='fixture secret'\nprintf '%s' \"$TEST_ENV\"\n".into(),
            |line| {
                assert!(!line.contains("fixture secret"));
                let pipe = std::fs::read_dir(&scripts)
                    .unwrap()
                    .flatten()
                    .find(|entry| entry.file_type().unwrap().is_fifo())
                    .unwrap();
                assert_eq!(pipe.metadata().unwrap().permissions().mode() & 0o777, 0o600);
                std::process::Command::new("/bin/sh")
                    .args(["-c", line])
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .map_err(|e| e.to_string())
            },
        )
        .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, b"fixture secret");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "user script");
        assert_eq!(std::fs::read_dir(&scripts).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn local_terminal_setup_failure_skips_the_opener_and_launch_failure_cleans_up() {
        let data = ScratchDir::new("local-terminal-failed");
        let scripts = data.path().join("scripts");
        std::fs::write(&scripts, "keep this file").unwrap();
        let err = launch_local_terminal::<()>(data.path(), "test".into(), |_| {
            panic!("must not open a terminal when setup failed")
        })
        .unwrap_err();
        assert!(err.contains("终端脚本目录"), "{err}");
        assert_eq!(std::fs::read_to_string(&scripts).unwrap(), "keep this file");

        let other = ScratchDir::new("local-terminal-opener-failed");
        let err =
            launch_local_terminal::<()>(other.path(), "test".into(), |_| Err("open failed".into()))
                .unwrap_err();
        assert_eq!(err, "open failed");
        assert_eq!(
            std::fs::read_dir(other.path().join("scripts"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn a_remote_instances_location_is_a_path_and_a_runnable_command() {
        let data = ScratchDir::new("remote-location");
        let host = server_host("host-lab", None);
        let state = host_state(
            &data,
            remote_home_cfg(&host, "/home/demo/o'brien dir"),
            crate::remote::testing::idle(),
        );

        let location = instance_location_for(&state, "i-lab").unwrap();

        assert_eq!(location.path, "/home/demo/o'brien dir");
        assert_eq!(location.host_name, "服务器");
        assert_eq!(location.ssh_target, "zjq_aliyun");
        assert!(
            location.command.starts_with("ssh zjq_aliyun "),
            "命令要能在本机终端里跑：{}",
            location.command
        );
        assert!(
            location.command.contains("ls -la"),
            "命令要在那台机器上看那个目录：{}",
            location.command
        );

        let handed = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf '%s@@@' {}", location.command))
            .output()
            .unwrap();
        let handed_text = String::from_utf8_lossy(&handed.stdout).to_string();
        let words: Vec<&str> = handed_text.split("@@@").collect();
        assert_eq!(
            words.len(),
            4,
            "ssh 只该拿到一个参数：{words:?}（路径把它拆开了）"
        );
        assert_eq!(words[0], "ssh");
        assert_eq!(words[1], "zjq_aliyun");
    }

    #[test]
    fn a_local_instances_directory_is_still_the_one_button_it_was() {
        let data = ScratchDir::new("local-location");
        let cfg = crate::config::Config {
            homes: vec![DshHome {
                id: "h1".into(),
                name: "默认".into(),
                path: data.path().join("home"),
                host_id: crate::config::LOCAL_HOST_ID.into(),
            }],
            instances: vec![instance_record(
                "i1",
                "本机实例",
                crate::config::LOCAL_HOST_ID,
            )],
            ..Default::default()
        };
        let state = host_state(&data, cfg, crate::remote::testing::idle());

        let err = instance_location_for(&state, "i1").unwrap_err();

        assert!(err.contains("打开目录"), "{err}");
    }

    #[test]
    fn reveal_log_file_returns_the_existing_log_path_when_reveal_succeeds() {
        let data = ScratchDir::new("reveal-log-success");
        let log_path = data.path().join("latest.log");
        std::fs::write(&log_path, "log entry").unwrap();

        let path = reveal_log_file_with(
            log_path.clone(),
            |path| {
                assert_eq!(path, log_path);
                Ok(std::process::ExitStatus::default())
            },
            |_| panic!("must skip the fallback when reveal succeeds"),
        )
        .unwrap();

        assert_eq!(path, log_path.to_string_lossy());
    }

    #[cfg(unix)]
    #[test]
    fn reveal_log_file_uses_the_default_opener_after_a_nonzero_exit() {
        let data = ScratchDir::new("reveal-log-fallback");
        let log_path = data.path().join("latest.log");
        std::fs::write(&log_path, "log entry").unwrap();
        let reject_reveal = |path: &std::path::Path| {
            assert_eq!(path, log_path);
            std::process::Command::new("/bin/sh")
                .args(["-c", "exit 1"])
                .status()
        };

        let mut fallback_used = false;
        let path = reveal_log_file_with(log_path.clone(), reject_reveal, |path| {
            assert_eq!(path, log_path);
            fallback_used = true;
            Ok(())
        })
        .unwrap();
        assert!(fallback_used);
        assert_eq!(path, log_path.to_string_lossy());

        let err = reveal_log_file_with(log_path.clone(), reject_reveal, |path| {
            assert_eq!(path, log_path);
            Err(std::io::Error::other("opener failed"))
        })
        .unwrap_err();
        assert_eq!(err, "打开日志文件失败: opener failed");
    }

    #[test]
    fn reveal_log_file_opens_the_parent_directory_for_a_missing_log() {
        let data = ScratchDir::new("reveal-log-missing");
        let log_path = data.path().join("latest.log");
        let skip_reveal = |_: &std::path::Path| panic!("must skip reveal when the log is missing");

        let mut directory_opened = false;
        let path = reveal_log_file_with(log_path.clone(), skip_reveal, |path| {
            assert_eq!(path, data.path());
            directory_opened = true;
            Ok(())
        })
        .unwrap();
        assert!(directory_opened);
        assert_eq!(path, data.path().to_string_lossy());

        let err = reveal_log_file_with(log_path, skip_reveal, |path| {
            assert_eq!(path, data.path());
            Err(std::io::Error::other("opener failed"))
        })
        .unwrap_err();
        assert_eq!(err, "打开日志目录失败: opener failed");
    }

    #[test]
    fn a_remote_instances_log_is_copied_home_and_a_local_one_is_read_in_place() {
        let data = ScratchDir::new("remote-log");
        let host = server_host("host-lab", None);
        let mut cfg = remote_home_cfg(&host, "/home/demo/.dsh");
        cfg.homes.push(DshHome {
            id: "h1".into(),
            name: "默认".into(),
            path: data.path().join("home"),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        });
        cfg.instances.push(instance_record(
            "i1",
            "本机实例",
            crate::config::LOCAL_HOST_ID,
        ));
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(remote_stdout(r#"{"exists":true,"data":"dGFpbAo="}"#));
        let state = host_state(&data, cfg, fake.clone());

        let local = block_on(instance_log_source(&state, "i1")).unwrap();
        match local {
            InstanceLog::Local(path) => {
                assert_eq!(path, data.path().join("logs").join("i1.log"));
            }
            InstanceLog::Remote { .. } => panic!("本机实例的日志不在远端"),
        }

        let remote_log = match block_on(instance_log_source(&state, "i-lab")).unwrap() {
            InstanceLog::Remote { log_path, .. } => log_path,
            InstanceLog::Local(_) => panic!("远端实例的日志在那台机器上"),
        };
        assert_eq!(
            remote_log, "/home/demo/.local/share/dsh-launcher/logs/i-lab.log",
            "读的就是那台机器上那个实例的日志"
        );

        let copied = block_on(fetch_remote_log(&state, &host, &remote_log, "i-lab")).unwrap();
        assert_eq!(copied, data.path().join("logs").join("i-lab.remote.log"));
        assert_eq!(std::fs::read_to_string(&copied).unwrap(), "tail\n");
        let script = fake.last_script();
        assert!(
            script.contains(&crate::remote::quote(&remote_log)),
            "{script}"
        );
        assert!(
            script.contains(&format!("dsh_bytes={}", crate::remote::LOG_TAIL_BYTES)),
            "只拉最后一段，不是整个文件：{script}"
        );
    }

    #[test]
    fn a_missing_remote_log_does_not_create_a_copy_and_an_empty_log_can_be_opened() {
        let data = ScratchDir::new("remote-missing-log");
        let host = server_host("host-lab", None);
        let fake = crate::remote::testing::FakeTransport::new()
            .answering(remote_stdout(r#"{"exists":false,"data":""}"#))
            .answering(remote_stdout(r#"{"exists":true,"data":""}"#));
        let state = host_state(&data, remote_home_cfg(&host, "/home/demo/.dsh"), fake);
        let path = "/synthetic/instance.log";
        let error = block_on(fetch_remote_log(&state, &host, path, "i-lab")).unwrap_err();
        assert!(error.contains("没有这个实例的日志"), "{error}");
        assert!(!data.path().join("logs").exists());

        let copy = block_on(fetch_remote_log(&state, &host, path, "i-lab")).unwrap();
        assert_eq!(std::fs::metadata(copy).unwrap().len(), 0);
    }

    #[test]
    fn a_remote_log_copy_redacts_urls_and_omits_a_clipped_first_line() {
        use base64::Engine;
        let data = ScratchDir::new("remote-redacted-log");
        let host = server_host("host-lab", None);
        let log =
            "clipped-secret\ndsh web: http://127.0.0.1:3080/?token=fixture-token\nnext line\n";
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(log);
        let fake = crate::remote::testing::FakeTransport::new().answering(remote_stdout(
            &serde_json::json!({"exists": true, "omitted_prefix": true, "data": data_b64})
                .to_string(),
        ));
        let state = host_state(&data, remote_home_cfg(&host, "/home/demo/.dsh"), fake);
        let copy = block_on(fetch_remote_log(
            &state,
            &host,
            "/synthetic/instance.log",
            "i-lab",
        ))
        .unwrap();
        let text = std::fs::read_to_string(copy).unwrap();
        assert!(text.contains("dsh web: http://127.0.0.1:3080/"), "{text}");
        assert!(text.contains("next line"), "{text}");
        assert!(!text.contains("clipped-secret"), "{text}");
        assert!(!text.contains("fixture-token"), "{text}");
    }

    #[test]
    #[ignore = "需要一台能免密登录的 ssh 主机（DSH_LAUNCHER_TEST_SSH_HOST），且那台机器上装有版本"]
    fn a_real_fresh_remote_home_comes_back_with_a_profile() {
        let Ok(target) = std::env::var("DSH_LAUNCHER_TEST_SSH_HOST") else {
            eprintln!("跳过：没有设置 DSH_LAUNCHER_TEST_SSH_HOST");
            return;
        };
        let version_number = std::env::var("DSH_LAUNCHER_TEST_REMOTE_VERSION")
            .unwrap_or_else(|_| "0.2.0-rc.2".into());
        let data = ScratchDir::new("real-fresh-home");
        let transport = std::sync::Arc::new(crate::ssh::SshTransport::new());
        let host = crate::config::Host {
            id: "host-real".into(),
            display_name: format!("验收机（{target}）"),
            ssh_target: target.clone(),
            registry: None,
            extra_env: Default::default(),
            data_dir: None,
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        };
        let state = host_state(
            &data,
            crate::config::Config {
                hosts: vec![Host::local(), host.clone()],
                ..Default::default()
            },
            transport.clone(),
        );
        let run_host = crate::ssh::RemoteHost::of(&host, data.path()).unwrap();
        let home_of_that_machine = block_on(crate::remote::user_home(&*transport, &run_host))
            .unwrap()
            .home;
        let remote_data =
            std::path::PathBuf::from(&home_of_that_machine).join(".local/share/dsh-launcher");
        let version_dir = remote_data.join("versions").join(&version_number);

        {
            let mut cfg = state.config.lock().unwrap();
            cfg.hosts[1].data_dir = Some(remote_data.clone());
            cfg.versions.push(crate::config::DshVersion {
                id: "v-real".into(),
                version: version_number.clone(),
                dir: version_dir.clone(),
                host_id: host.id.clone(),
            });
        }

        let probe = format!("probe-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let home = block_on(create_home_record_in(
            &state,
            "验收 HOME",
            &remote_data.join("homes").join(&probe).to_string_lossy(),
            Some(&host.id),
        ))
        .unwrap();
        let instance = block_on(create_instance_in(
            &state,
            "验收实例",
            "v-real",
            &home.id,
            Some(&host.id),
        ))
        .unwrap_or_else(|e| panic!("建实例失败：{e}"));
        let profiles = block_on(list_profiles_for(&state, &home.id))
            .unwrap_or_else(|e| panic!("列 Profile 失败：{e}"));

        assert!(
            profiles.contains(&"web".to_string()),
            "那台机器上 {} 下的 Profile 是 {profiles:?}",
            home.path.display()
        );
        assert_eq!(instance.home_id, home.id);

        let temp = home.path.join("profiles").join("__temp__");
        let manifest = block_on(crate::remote::read_file_optional(
            &*transport,
            &run_host,
            &temp.join("package.json").to_string_lossy(),
        ))
        .unwrap_or_else(|e| panic!("{} 下读不到模板：{e}", temp.display()));
        assert!(
            manifest.is_some(),
            "模板里要有 package.json：{}",
            temp.display()
        );

        let cfg = state.config.lock().unwrap().clone();
        let version = cfg.versions[0].clone();
        let start = block_on(crate::process::spawn_remote_instance(
            &state,
            &cfg,
            &cfg.hosts[1],
            &instance,
            &version,
            "web",
        ))
        .unwrap_or_else(|e| {
            let _ = block_on(crate::remote::remove_dir(
                &*transport,
                &run_host,
                &home.path.to_string_lossy(),
            ));
            panic!("在「{target}」上启动失败：{e}")
        });

        let mut url = None;
        let mut offset = start.offset;
        let mut pending = String::new();
        for _ in 0..12 {
            let read = block_on(crate::process::read_remote_log(
                &state,
                &instance.id,
                &start.run,
                offset,
                &mut pending,
            ))
            .unwrap_or_else(|e| panic!("读那台机器上的日志失败：{e}"));
            offset = read.offset;
            if let Some(found) = read.url {
                url = Some(found);
                break;
            }
            if !read.alive {
                break;
            }
        }
        let stopped = block_on(crate::process::stop_remote_run(&state, &start.run));
        assert_eq!(
            stopped,
            crate::process::RemoteStop::Stopped,
            "那台机器上的实例没停下来"
        );
        assert!(
            url.is_some(),
            "实例起来了但没打印 URL（日志：{}）",
            start.run.log_path
        );
        let url = url.unwrap();
        assert!(url.contains("token="), "URL 要带 token：{url}");

        block_on(crate::remote::remove_dir(
            &*transport,
            &run_host,
            &home.path.to_string_lossy(),
        ))
        .unwrap();
        let logs = remote_data.join("logs");
        let log_files = block_on(crate::ssh::HostTransport::list_dir(
            &*transport,
            &run_host,
            &logs.to_string_lossy(),
        ))
        .unwrap_or_default();
        for name in log_files {
            if name.starts_with("profile-") || name.starts_with(&instance.id) {
                let _ = block_on(crate::remote::remove_dir(
                    &*transport,
                    &run_host,
                    &logs.join(&name).to_string_lossy(),
                ));
            }
        }
        let _ = block_on(crate::remote::remove_dir(
            &*transport,
            &run_host,
            &remote_data.join("running.json").to_string_lossy(),
        ));
    }

    #[test]
    fn parse_github_releases_filters_drafts_prefixes_and_invalid_versions() {
        let doc = serde_json::json!([
            {"tag_name": "dsh-v0.2.0-alpha.1", "draft": false, "published_at": "2026-01-02T00:00:00Z"},
            {"tag_name": "dsh-v0.2.0-alpha.2", "draft": true, "published_at": "2026-01-03T00:00:00Z"},
            {"tag_name": "v0.2.0", "draft": false},
            {"tag_name": "dsh-v../escape", "draft": false},
        ]);
        let versions = parse_github_releases(&doc);
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version, "0.2.0-alpha.1");
        assert_eq!(versions[0].source.as_deref(), Some("github"));
    }

    #[test]
    fn delete_host_record_rejects_builtin_local_host() {
        let data = ScratchDir::new("reject-local-delete");
        let state = host_state(
            &data,
            crate::config::Config::default(),
            crate::remote::testing::idle(),
        );
        let err = block_on(delete_host_record(&state, crate::config::LOCAL_HOST_ID)).unwrap_err();
        assert!(!err.is_empty());
    }

    #[test]
    fn update_instance_preserves_existing_icon_and_host_id() {
        let data = ScratchDir::new("preserve-icon-host");
        let version = crate::config::DshVersion {
            id: "v-1".into(),
            version: "0.1.0".into(),
            dir: data.path().join("versions/0.1.0"),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        };
        let home = crate::config::DshHome {
            id: "h-1".into(),
            name: "main".into(),
            path: data.path().join("homes/0.1.0"),
            host_id: crate::config::LOCAL_HOST_ID.into(),
        };
        let instance = crate::config::DshInstance {
            id: "inst-1".into(),
            name: "alpha".into(),
            version_id: "v-1".into(),
            home_id: "h-1".into(),
            host_id: crate::config::LOCAL_HOST_ID.into(),
            env_overrides: Default::default(),
            default_profile: None,
            last_profile: None,
            icon: Some("inst-1.png".into()),
            port: None,
        };
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), server_host("host-lab", None)],
            versions: vec![version],
            homes: vec![home],
            instances: vec![instance.clone()],
            ..Default::default()
        };
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        let mut edited = instance;
        edited.name = "beta".into();
        edited.icon = None;
        edited.host_id = "host-lab".into();

        let outcome = block_on(update_instance_in(&state, edited, None)).unwrap();
        assert_eq!(outcome.instance.name, "beta");
        assert_eq!(outcome.instance.icon.as_deref(), Some("inst-1.png"));
        assert_eq!(outcome.instance.host_id, crate::config::LOCAL_HOST_ID);
    }

    #[test]
    fn instance_names_are_unique_per_host_and_reusable_across_hosts() {
        let data = ScratchDir::new("per-host-instance-names");
        let remote = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), remote.clone()],
            versions: vec![
                crate::config::DshVersion {
                    id: "v-local".into(),
                    version: "0.1.0".into(),
                    dir: data.path().join("versions/0.1.0"),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
                crate::config::DshVersion {
                    id: "v-remote".into(),
                    version: "0.1.0".into(),
                    dir: "/srv/versions/0.1.0".into(),
                    host_id: remote.id.clone(),
                },
            ],
            homes: vec![
                crate::config::DshHome {
                    id: "h-local".into(),
                    name: "local".into(),
                    path: data.path().join("homes/0.1.0"),
                    host_id: crate::config::LOCAL_HOST_ID.into(),
                },
                crate::config::DshHome {
                    id: "h-remote".into(),
                    name: "remote".into(),
                    path: "/srv/homes/0.1.0".into(),
                    host_id: remote.id.clone(),
                },
            ],
            ..Default::default()
        };
        let fake = crate::remote::testing::FakeTransport::new().answering(
            crate::remote::testing::FakeAnswer::stdout(crate::remote::testing::marked(
                r#"{"profiles":["web"]}"#,
            )),
        );
        let state = host_state(&data, cfg, fake);

        block_on(create_instance_in(
            &state,
            "shared-name",
            "v-local",
            "h-local",
            Some(crate::config::LOCAL_HOST_ID),
        ))
        .unwrap();
        assert!(block_on(create_instance_in(
            &state,
            "shared-name",
            "v-local",
            "h-local",
            Some(crate::config::LOCAL_HOST_ID),
        ))
        .is_err());
        let remote_inst = block_on(create_instance_in(
            &state,
            "shared-name",
            "v-remote",
            "h-remote",
            Some(&remote.id),
        ))
        .unwrap();
        assert_eq!(remote_inst.host_id, remote.id);
    }

    #[test]
    fn inspect_instance_health_skips_remote_instances() {
        let data = ScratchDir::new("doctor-skip-remote");
        let remote = server_host("host-lab", None);
        let cfg = crate::config::Config {
            hosts: vec![Host::local(), remote.clone()],
            versions: vec![crate::config::DshVersion {
                id: "v-remote".into(),
                version: "0.1.0".into(),
                dir: data.path().join("nonexistent-version"),
                host_id: remote.id.clone(),
            }],
            homes: vec![crate::config::DshHome {
                id: "h-remote".into(),
                name: "remote".into(),
                path: data.path().join("nonexistent-home"),
                host_id: remote.id.clone(),
            }],
            instances: vec![crate::config::DshInstance {
                id: "inst-remote".into(),
                name: "r1".into(),
                version_id: "v-remote".into(),
                home_id: "h-remote".into(),
                host_id: remote.id,
                env_overrides: Default::default(),
                default_profile: None,
                last_profile: None,
                icon: None,
                port: None,
            }],
            ..Default::default()
        };
        let state = host_state(&data, cfg, crate::remote::testing::idle());
        let report = inspect_instance_health(&state, "inst-remote", "web").unwrap();
        assert!(report.findings.is_empty());
    }
}
