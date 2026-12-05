use crate::config::{DshInstance, DshVersion, Host, HostStatus, InstanceState, InstanceStatus};
use crate::AppState;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};

pub const STATUS_EVENT: &str = "instance://status";

#[derive(Default)]
pub(crate) struct Lifecycle {
    gate: Mutex<()>,
    pub(crate) icon_files: Mutex<()>,
    observations: std::sync::Mutex<HashMap<String, Weak<()>>>,
    local_adoptions: std::sync::Mutex<HashMap<String, u64>>,
    shutdown_started: AtomicBool,
    shutdown_finished: AtomicBool,
}

pub(crate) async fn lock_lifecycle(
    state: &AppState,
) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
    let guard = state.lifecycle.gate.lock().await;
    if state.lifecycle.shutdown_started.load(Ordering::Acquire) {
        return Err("启动器正在退出".to_string());
    }
    Ok(guard)
}

impl Lifecycle {
    fn observe(&self, id: &str) -> Arc<()> {
        let mut observations = self.observations.lock().unwrap();
        observations.retain(|_, observation| observation.strong_count() > 0);
        let observation = Arc::new(());
        observations.insert(id.to_string(), Arc::downgrade(&observation));
        observation
    }

    fn still_observing(&self, id: &str, expected: &Arc<()>) -> bool {
        self.observations
            .lock()
            .unwrap()
            .get(id)
            .and_then(Weak::upgrade)
            .is_some_and(|current| Arc::ptr_eq(&current, expected))
    }

    fn invalidate_observation(&self, id: &str) {
        self.observations.lock().unwrap().remove(id);
    }

    pub(crate) fn begin_shutdown(&self) -> bool {
        !self.shutdown_started.swap(true, Ordering::AcqRel)
    }

    pub(crate) fn shutdown_finished(&self) -> bool {
        self.shutdown_finished.load(Ordering::Acquire)
    }
}

pub struct RunningInstance {
    pub home_id: String,
    pub(crate) local_pid: Option<i32>,
    pub(crate) fixed_port: Option<u16>,
    pub kill: Arc<Notify>,
    pub profile: String,
    pub url: Option<String>,
    pub adopted: Option<Adopted>,
    pub remote: Option<RemoteRun>,
}

#[derive(Clone, Debug)]
pub struct RemoteRun {
    pub host_id: String,
    pub host: crate::ssh::RemoteHost,
    pub remote_url: Option<String>,
    pub pid: i32,
    pub started_at: Option<u64>,
    pub data_dir: PathBuf,
    pub log_path: String,
}

impl RemoteRun {
    fn same_process(&self, expected: &Self) -> bool {
        self.host == expected.host
            && self.pid == expected.pid
            && self.started_at == expected.started_at
    }

    fn of(
        host: &Host,
        run_host: crate::ssh::RemoteHost,
        data_dir: PathBuf,
        instance_id: &str,
        pid: i32,
        started_at: Option<u64>,
    ) -> Self {
        let log_path = data_dir
            .join("logs")
            .join(format!("{instance_id}.log"))
            .to_string_lossy()
            .to_string();
        Self {
            host_id: host.id.clone(),
            host: run_host,
            remote_url: None,
            pid,
            started_at,
            data_dir,
            log_path,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRunRecord {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    pub profile: String,
    pub pid: i32,
    #[serde(default)]
    pub started_at: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Adopted {
    pub pid: i32,
    pub port: u16,
    pub host: String,
}

struct PortOwner {
    pid: i32,
    command: String,
    args: String,
    started_at: Option<u64>,
}

enum LocalPortState {
    Available,
    Occupied,
    Unknown(std::io::Error),
}

fn local_port_state(address: SocketAddr) -> LocalPortState {
    match TcpListener::bind(address) {
        Ok(_) => LocalPortState::Available,
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => LocalPortState::Occupied,
        Err(error) => LocalPortState::Unknown(error),
    }
}

#[derive(Clone, Copy)]
struct LocalListener {
    pid: i32,
    address: SocketAddr,
}

impl LocalListener {
    fn serves(self, address: SocketAddr) -> bool {
        self.address.port() == address.port()
            && (self.address.ip() == address.ip()
                || (self.address.is_ipv4() == address.is_ipv4()
                    && self.address.ip().is_unspecified()))
    }
}

async fn local_listeners(port: u16) -> Option<Vec<LocalListener>> {
    let mut cmd = Command::new("lsof");
    hide_console(&mut cmd);
    cmd.args([
        "-nP",
        &format!("-iTCP:{port}"),
        "-sTCP:LISTEN",
        "-Fptn",
        "-a",
    ])
    .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(1), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut listeners = Vec::new();
    let mut pid = None;
    let mut address_type = "";
    for line in text.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse::<i32>().ok().filter(|pid| *pid > 0);
        } else if line.starts_with('f') {
            address_type = "";
        } else if let Some(value) = line.strip_prefix('t') {
            address_type = value;
        } else if let Some(value) = line.strip_prefix('n') {
            let address = value.parse::<SocketAddr>().ok().or_else(|| {
                let wildcard_port = value.strip_prefix("*:")?.parse().ok()?;
                let ip = match address_type {
                    "IPv4" => IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                    "IPv6" => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
                    _ => return None,
                };
                Some(SocketAddr::new(ip, wildcard_port))
            });
            if let (Some(pid), Some(address)) = (pid, address) {
                listeners.push(LocalListener { pid, address });
            }
        }
    }
    Some(listeners)
}

fn listener_pids(listeners: impl Iterator<Item = LocalListener>) -> Vec<i32> {
    let mut pids = Vec::new();
    for listener in listeners {
        if !pids.contains(&listener.pid) {
            pids.push(listener.pid);
        }
    }
    pids
}

fn endpoint_pids(listeners: &[LocalListener], address: SocketAddr) -> Vec<i32> {
    listener_pids(
        listeners
            .iter()
            .copied()
            .filter(|listener| listener.serves(address)),
    )
}

fn browser_address(address: SocketAddr) -> SocketAddr {
    let ip = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, address.port())
}

struct LocalWebUrl {
    url: reqwest::Url,
    addresses: Vec<SocketAddr>,
}

impl LocalWebUrl {
    async fn resolve(raw: &str) -> Option<Self> {
        let mut url = reqwest::Url::parse(raw.trim()).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let port = url.port_or_known_default()?;
        let host = url.host_str()?;
        let addresses = if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
            let address = browser_address(SocketAddr::new(ip, port));
            if ip.is_unspecified() {
                url.set_ip_host(address.ip()).ok()?;
            }
            vec![address]
        } else {
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                tokio::net::lookup_host((host, port)),
            )
            .await
            .ok()?
            .ok()?
            .collect()
        };
        Some(Self { url, addresses })
    }

    fn verified_addresses(
        &self,
        listeners: &[LocalListener],
        owns_pid: impl Fn(i32) -> bool,
    ) -> Option<Vec<SocketAddr>> {
        let localhost = self.url.domain() == Some("localhost");
        let mut verified = Vec::new();
        for &address in &self.addresses {
            if localhost && !address.ip().is_loopback() {
                return None;
            }
            let pids = endpoint_pids(listeners, address);
            if localhost && pids.is_empty() {
                continue;
            }
            if pids.is_empty() || pids.into_iter().any(|pid| !owns_pid(pid)) {
                return None;
            }
            verified.push(address);
        }
        (!verified.is_empty()).then_some(verified)
    }
}

async fn local_listener_pids(port: u16, address: Option<SocketAddr>) -> Option<Vec<i32>> {
    let listeners = local_listeners(port).await?;
    Some(listener_pids(listeners.into_iter().filter(|listener| {
        address.is_none_or(|address| listener.serves(address))
    })))
}

async fn probe_port_owner(port: u16) -> Option<PortOwner> {
    probe_local_listener(port, None).await
}

async fn probe_local_listener(port: u16, address: Option<SocketAddr>) -> Option<PortOwner> {
    let pids = local_listener_pids(port, address).await?;
    let pid = match pids.as_slice() {
        [pid] => *pid,
        [pid, ..] if address.is_none() => *pid,
        _ => return None,
    };
    Some(local_port_owner(pid).await)
}

async fn conflicting_local_owner(address: SocketAddr) -> Option<PortOwner> {
    let listeners = local_listeners(address.port()).await?;
    let pids = listener_pids(listeners.into_iter().filter(|listener| {
        listener.serves(address)
            || (address.ip().is_unspecified() && address.is_ipv4() == listener.address.is_ipv4())
    }));
    let [pid] = pids.as_slice() else { return None };
    Some(local_port_owner(*pid).await)
}

async fn local_port_owner(pid: i32) -> PortOwner {
    let started_at = local_start_time(pid);
    let command = process_field(pid, "comm").await.unwrap_or_default();
    let args = process_field(pid, "args").await.unwrap_or_default();
    let started_at = started_at.filter(|time| local_start_time(pid) == Some(*time));
    PortOwner {
        pid,
        command,
        args,
        started_at,
    }
}

async fn process_field(pid: i32, field: &str) -> Option<String> {
    let mut cmd = Command::new("ps");
    hide_console(&mut cmd);
    cmd.args(["-p", &pid.to_string(), "-o", &format!("{field}=")])
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(1), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn looks_like_dsh(command: &str, args: &str) -> bool {
    let looks = |text: &str| text.to_ascii_lowercase().contains("dsh");
    looks(command) || looks(args)
}

fn pid_alive(pid: i32) -> bool {
    unsafe {
        libc::kill(pid, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
}

#[cfg(target_os = "macos")]
fn local_process_info(pid: i32) -> Option<(i32, u64)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    Some((
        info.pbi_ppid as i32,
        info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
    ))
}

#[cfg(target_os = "linux")]
fn local_process_info(pid: i32) -> Option<(i32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let parent = fields.nth(1)?.parse().ok()?;
    let started = fields.nth(17)?.parse().ok()?;
    Some((parent, started))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn local_process_info(_pid: i32) -> Option<(i32, u64)> {
    None
}

fn local_start_time(pid: i32) -> Option<u64> {
    local_process_info(pid).map(|(_, started)| started)
}

#[derive(Clone, Copy)]
struct LocalLaunchProcess {
    pid: i32,
    started: u64,
}

impl LocalLaunchProcess {
    fn includes(self, mut pid: i32) -> bool {
        let mut last_started = u64::MAX;
        while pid > 1 {
            let Some((parent, started)) = local_process_info(pid) else {
                return false;
            };
            if started > last_started || started < self.started {
                return false;
            }
            if pid == self.pid {
                return started == self.started;
            }
            if parent == pid {
                return false;
            }
            pid = parent;
            last_started = started;
        }
        false
    }
}

fn signal_local_adoption(state: &AppState, id: &str, pid: i32) -> Result<Option<u64>, String> {
    if pid <= 0 {
        return Err("本机运行记录没有有效的进程编号".into());
    }
    if !pid_alive(pid) {
        return Ok(None);
    }
    let recorded = state
        .lifecycle
        .local_adoptions
        .lock()
        .unwrap()
        .get(id)
        .copied();
    match (recorded, local_start_time(pid)) {
        (Some(expected), Some(actual)) if expected == actual => {
            if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
                return Ok(Some(expected));
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None);
            }
            Err(format!("停止本机进程（pid {pid}）失败：{error}"))
        }
        (Some(_), Some(_)) => Ok(None),
        _ => Err(format!("无法核对本机进程（pid {pid}）的启动时间")),
    }
}

fn local_process_gone(pid: i32, started_at: u64) -> bool {
    !pid_alive(pid) || local_start_time(pid).is_some_and(|current| current != started_at)
}

async fn adopt_external_process<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    instance: &DshInstance,
    profile: &str,
    address: SocketAddr,
    owner: PortOwner,
) -> Result<(), String> {
    let instance_id = &instance.id;
    let port = address.port();
    let pid = owner.pid;
    {
        let running = state.running.lock().await;
        if let Some((id, _)) = running.iter().find(|(id, entry)| {
            *id != instance_id
                && entry.remote.is_none()
                && (entry.local_pid == Some(pid)
                    || (instance.port == Some(port) && entry.fixed_port == Some(port)))
        }) {
            return Err(format!("端口 {port} 已由实例「{id}」使用，请修改实例端口"));
        }
    }
    let Some(started_at) = owner.started_at.filter(|_| {
        pid != std::process::id() as i32 && looks_like_dsh(&owner.command, &owner.args)
    }) else {
        return Err(local_port_occupied(address, Some(&owner)));
    };
    let data_dir = state.data_dir.clone();
    let browser_address = browser_address(address);
    let bare = format!("http://{browser_address}");
    let remembered_url = recall_url(&data_dir, instance_id);
    let auth_timeout = std::time::Duration::from_secs(if instance.port.is_some() { 1 } else { 30 });
    let candidate = match remembered_url.as_deref() {
        Some(url) => LocalWebUrl::resolve(url)
            .await
            .filter(|url| url.url.port_or_known_default() == Some(port)),
        None => None,
    };
    let mut listeners = local_listeners(port).await.unwrap_or_default();
    let owns_binding = |listeners: &[LocalListener]| {
        endpoint_pids(listeners, address) == [pid]
            && endpoint_pids(listeners, browser_address) == [pid]
            && local_start_time(pid) == Some(started_at)
    };
    if !owns_binding(&listeners) {
        return Err(local_port_occupied(address, None));
    }
    let mut remembered = None;
    let mut forget_remembered = remembered_url.is_some();
    if let Some(candidate) = candidate {
        if let Some(addresses) = candidate.verified_addresses(&listeners, |owner| owner == pid) {
            let authenticated = tokio::time::timeout(
                auth_timeout,
                crate::native::NativeClient::verify_local_token(&candidate.url, &addresses),
            )
            .await;
            listeners = local_listeners(port).await.unwrap_or_default();
            match authenticated {
                Ok(Ok(())) => {
                    if owns_binding(&listeners)
                        && candidate
                            .verified_addresses(&listeners, |owner| owner == pid)
                            .as_deref()
                            == Some(addresses.as_slice())
                    {
                        remembered = Some(candidate.url.to_string());
                        forget_remembered = false;
                    }
                }
                Ok(Err(_)) => {}
                Err(_) => forget_remembered = false,
            }
        }
    }
    if !owns_binding(&listeners) || (instance.port.is_none() && remembered.is_none()) {
        return Err(local_port_occupied(address, None));
    }
    if forget_remembered {
        forget_url(&data_dir, instance_id);
    }
    let url = remembered.clone().unwrap_or(bare);
    let kill = Arc::new(Notify::new());
    {
        let mut running = state.running.lock().await;
        if running.contains_key(instance_id) {
            return Err("实例已在运行".to_string());
        }
        if local_start_time(pid) != Some(started_at) {
            return Err(local_port_occupied(address, None));
        }
        state
            .lifecycle
            .local_adoptions
            .lock()
            .unwrap()
            .insert(instance_id.clone(), started_at);
        running.insert(
            instance_id.to_string(),
            RunningInstance {
                home_id: instance.home_id.clone(),
                local_pid: Some(pid),
                fixed_port: instance.port,
                kill: kill.clone(),
                profile: profile.to_string(),
                url: Some(url.clone()),
                adopted: Some(Adopted {
                    pid,
                    port,
                    host: browser_address.ip().to_string(),
                }),
                remote: None,
            },
        );
    }
    if remembered.is_some() {
        crate::log_info!(
            "实例 {instance_id} 端口 {address} 被仍在运行的外部进程占用（pid {pid}），已收养为运行中并沿用上次的启动 token"
        );
    } else {
        crate::log_info!(
            "实例 {instance_id} 端口 {address} 被外部 DSH 进程占用（pid {pid}），已收养为运行中（无可用 token）"
        );
    }
    emit_status(
        app,
        &InstanceStatus {
            id: instance_id.to_string(),
            state: InstanceState::Running,
            url: Some(url),
            remote_url: None,
            profile: Some(profile.to_string()),
            exit_code: None,
        },
    );
    crate::tray::rebuild_tray_menu(app).await;

    let watcher_app = app.clone();
    let watcher_instance = instance.clone();
    let watcher_profile = profile.to_string();
    tauri::async_runtime::spawn(async move {
        let watcher_id = &watcher_instance.id;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let state = watcher_app.state::<AppState>();
            let still_ours = {
                let running = state.running.lock().await;
                running
                    .get(watcher_id)
                    .map(|r| Arc::ptr_eq(&r.kill, &kill))
                    .unwrap_or(false)
            };
            if !still_ours {
                return;
            }
            if !local_process_gone(pid, started_at) {
                continue;
            }
            let Ok(lifecycle) = lock_lifecycle(&state).await else {
                return;
            };
            crate::log_info!("实例 {watcher_id} 收养的外部进程（pid {pid}）已退出");
            let observation = unregister_local_entry(
                &watcher_app,
                &state,
                watcher_id,
                &kill,
                InstanceStatus {
                    id: watcher_id.clone(),
                    state: InstanceState::Exited,
                    url: None,
                    remote_url: None,
                    profile: Some(watcher_profile.clone()),
                    exit_code: None,
                },
                watcher_instance.port.is_some(),
            )
            .await;
            drop(lifecycle);
            if let Some(observation) = observation {
                recover_local_successor(
                    &watcher_app,
                    &state,
                    &watcher_instance,
                    &watcher_profile,
                    address.port(),
                    observation,
                )
                .await;
            }
            return;
        }
    });
    Ok(())
}

fn local_port_occupied(address: SocketAddr, owner: Option<&PortOwner>) -> String {
    let details = owner.map_or_else(String::new, |owner| {
        let command = if owner.command.is_empty() {
            "未知进程"
        } else {
            &owner.command
        };
        format!("（pid {}，{command}）", owner.pid)
    });
    format!("本机端口 {address} 已被占用{details}，请先释放该端口或修改实例端口")
}

async fn adopt_occupied_local_port<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    inst: &DshInstance,
    profile: &str,
    address: SocketAddr,
) -> Result<(), String> {
    let Some(owner) = probe_local_listener(address.port(), Some(address)).await else {
        return Err(local_port_occupied(
            address,
            conflicting_local_owner(address).await.as_ref(),
        ));
    };
    adopt_external_process(app, state, inst, profile, address, owner).await
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"dsh web: (https?://[^\s]+)").unwrap())
}

pub(crate) fn port_of_url(url: &str) -> Option<u16> {
    reqwest::Url::parse(url.trim()).ok()?.port()
}

pub async fn adopt_surviving_instances<R: tauri::Runtime>(app: &AppHandle<R>) {
    let state = app.state::<AppState>();
    let Ok(_lifecycle) = lock_lifecycle(&state).await else {
        return;
    };
    let data_dir = state.data_dir.clone();
    struct Candidate {
        instance: DshInstance,
        profile: String,
        fixed_address: Option<SocketAddr>,
        remembered: Option<String>,
    }
    let candidates: Vec<Candidate> = {
        let cfg = state.config.lock().unwrap();
        cfg.instances
            .iter()
            .filter(|inst| {
                inst.host_id.trim().is_empty() || inst.host_id == crate::config::LOCAL_HOST_ID
            })
            .filter_map(|inst| {
                let remembered = recall_url(&data_dir, &inst.id);
                if inst.port.is_none() && remembered.is_none() {
                    return None;
                }
                let profile = recall_profile(&data_dir, &inst.id)
                    .or_else(|| inst.last_profile.clone())
                    .or_else(|| inst.default_profile.clone())
                    .unwrap_or_else(|| "web".to_string());
                let home = cfg.homes.iter().find(|home| home.id == inst.home_id);
                let fixed_address = inst
                    .port
                    .map(|port| {
                        local_web_address(home.map(|home| home.path.as_path()), &profile, port)
                    })
                    .transpose()
                    .ok()?;
                Some(Candidate {
                    instance: inst.clone(),
                    profile,
                    fixed_address,
                    remembered,
                })
            })
            .collect()
    };
    for c in candidates {
        if let Some(address) = c.fixed_address {
            if matches!(local_port_state(address), LocalPortState::Occupied) {
                let _ =
                    adopt_occupied_local_port(app, &state, &c.instance, &c.profile, address).await;
            }
        } else if let Some(url) = c.remembered {
            let Some(url) = LocalWebUrl::resolve(&url).await else {
                continue;
            };
            let Some(port) = url.url.port_or_known_default() else {
                continue;
            };
            let Some(listeners) = local_listeners(port).await else {
                continue;
            };
            let Some(addresses) = url.verified_addresses(&listeners, |_| true) else {
                continue;
            };
            let pids = listener_pids(
                listeners
                    .into_iter()
                    .filter(|listener| addresses.iter().any(|&address| listener.serves(address))),
            );
            let [pid] = pids.as_slice() else {
                continue;
            };
            let owner = local_port_owner(*pid).await;
            let _ =
                adopt_external_process(app, &state, &c.instance, &c.profile, addresses[0], owner)
                    .await;
        }
    }
}

fn remembered_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("running.json")
}

fn read_remembered(data_dir: &std::path::Path) -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(remembered_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_remembered(data_dir: &std::path::Path, map: &serde_json::Map<String, serde_json::Value>) {
    let path = remembered_path(data_dir);
    let tmp = path.with_extension("json.tmp");
    let Ok(raw) = serde_json::to_string_pretty(&serde_json::Value::Object(map.clone())) else {
        return;
    };
    if std::fs::write(&tmp, raw).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub(crate) fn remember_url(
    data_dir: &std::path::Path,
    instance_id: &str,
    url: &str,
    profile: &str,
) {
    let mut map = read_remembered(data_dir);
    map.insert(
        instance_id.to_string(),
        serde_json::json!({ "url": url, "profile": profile }),
    );
    write_remembered(data_dir, &map);
}

pub(crate) fn forget_url(data_dir: &std::path::Path, instance_id: &str) {
    let mut map = read_remembered(data_dir);
    if map.remove(instance_id).is_some() {
        write_remembered(data_dir, &map);
    }
}

pub(crate) fn recall_url(data_dir: &std::path::Path, instance_id: &str) -> Option<String> {
    read_remembered(data_dir)
        .get(instance_id)
        .and_then(|v| v.get("url"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

pub(crate) fn recall_profile(data_dir: &std::path::Path, instance_id: &str) -> Option<String> {
    read_remembered(data_dir)
        .get(instance_id)
        .and_then(|v| v.get("profile"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

pub(crate) fn manageable_url(entry: &RunningEntry) -> Option<&str> {
    entry
        .remote_url
        .as_deref()
        .or(entry.url.as_deref())
        .filter(|url| token_of(url).is_some_and(|token| !token.is_empty()))
}

const NOT_RUNNING: &str = "实例未在运行或尚未就绪";

const ADDRESS_UNKNOWN: &str = "实例在那台机器上运行，但启动器不知道它的地址（DSH 自己重启后启动 token 没能找回来）。点「重试」再找一次；还找不到就从启动器重启这个实例。";

const ADDRESS_SEARCH_BYTES: usize = 64 * 1024;

const ADDRESS_CANDIDATES: usize = 8;

fn urls_in(text: &str) -> Vec<String> {
    text.lines().filter_map(url_in).collect()
}

async fn find_remote_address(state: &AppState, run: &RemoteRun) -> Option<String> {
    let transport = &*state.host_transport;
    let mut sources: Vec<Vec<String>> = Vec::new();
    match crate::remote::stdout_tail(
        transport,
        &run.host,
        &run.log_path,
        run.pid,
        ADDRESS_SEARCH_BYTES,
    )
    .await
    {
        Ok(tail) => sources.push(
            tail.ready_url
                .into_iter()
                .chain(urls_in(&tail.text))
                .collect(),
        ),
        Err(e) => crate::log_warn!(
            "实例 pid {}（{}）的输出位置读不到：{e}",
            run.pid,
            run.host.target
        ),
    }
    match crate::remote::log_tail(transport, &run.host, &run.log_path, ADDRESS_SEARCH_BYTES).await {
        Ok(tail) if tail.exists => sources.push(urls_in(&tail.text)),
        Ok(_) => {}
        Err(e) => crate::log_warn!("实例 pid {} 的远端日志读不到：{e}", run.pid),
    }
    let candidates = sources.into_iter().flat_map(|urls| urls.into_iter().rev());
    let mut tried: Vec<String> = Vec::new();
    for url in candidates {
        if token_of(&url).is_none() || tried.contains(&url) {
            continue;
        }
        if tried.len() >= ADDRESS_CANDIDATES {
            break;
        }
        tried.push(url.clone());
        match crate::remote::mint_headers(transport, &run.host, &url).await {
            Ok(mint) => {
                let accepted = mint
                    .cookie
                    .as_deref()
                    .map(|pair| crate::native::cookie_pair_matches(&url, pair))
                    .unwrap_or(false);
                if accepted {
                    return Some(url);
                }
                crate::log_debug!(
                    "实例 pid {} 曾经打印的地址 {url} 没有被那台机器接受（HTTP {}）",
                    run.pid,
                    mint.status
                );
            }
            Err(e) => crate::log_warn!("在那台机器上确认 {url} 失败：{e}"),
        }
    }
    None
}

async fn repair_remote_address(
    state: &AppState,
    instance_id: &str,
    profile: &str,
    run: &RemoteRun,
) -> Option<String> {
    let remote_url = find_remote_address(state, run).await?;
    crate::log_info!(
        "实例 {instance_id} 在「{}」上运行的 pid {} 找回了地址：{remote_url}",
        run.host.target,
        run.pid
    );
    if !remote_entry_matches(state, instance_id, run).await {
        return None;
    }
    if let Err(e) =
        remember_observed_remote_run(state, instance_id, profile, run, Some(&remote_url), run).await
    {
        crate::log_warn!("实例 {instance_id} 的远端运行记录没写上（{e}）");
    }
    let mut running = state.running.lock().await;
    let entry = running.get_mut(instance_id)?;
    let current = entry
        .remote
        .as_mut()
        .filter(|current| current.same_process(run))?;
    if let Some(existing) = current.remote_url.as_ref() {
        return Some(existing.clone());
    }
    current.remote_url = Some(remote_url.clone());
    Some(remote_url)
}

async fn repair_remote_address_and_emit<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    profile: &str,
    run: &RemoteRun,
) {
    let Some(remote_url) = repair_remote_address(state, id, profile, run).await else {
        return;
    };
    if let Err(e) =
        publish_reachable_remote_url(state, id, run, &remote_url, None, NOT_RUNNING).await
    {
        crate::log_warn!("实例 {id} 的端口转发没建起来：{e}");
    }
    emit_address_found(app, state, id, run).await;
}

async fn emit_address_found<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    expected: &RemoteRun,
) {
    let running = state.running.lock().await;
    let Some(entry) = running.get(id) else { return };
    let Some(run) = entry
        .remote
        .as_ref()
        .filter(|run| run.same_process(expected))
    else {
        return;
    };
    emit_status(
        app,
        &InstanceStatus {
            id: id.to_string(),
            state: InstanceState::Running,
            url: entry.url.clone(),
            remote_url: run.remote_url.clone(),
            profile: Some(entry.profile.clone()),
            exit_code: None,
        },
    );
}

pub(crate) async fn local_address_for(
    state: &AppState,
    instance_id: &str,
    host: &crate::ssh::RemoteHost,
    remote_url: &str,
) -> Option<String> {
    match crate::tunnel::reachable_url(state, host, remote_url).await {
        Ok(local) => Some(local),
        Err(e) => {
            crate::log_warn!("实例 {instance_id} 的端口转发没建起来：{e}");
            None
        }
    }
}

pub(crate) async fn reachable_url_for(
    state: &AppState,
    instance_id: &str,
) -> Result<String, String> {
    resolve_running_url(state, instance_id, None).await
}

async fn resolve_running_url(
    state: &AppState,
    instance_id: &str,
    expected: Option<&Arc<Notify>>,
) -> Result<String, String> {
    let run_changed = expected.map_or(NOT_RUNNING, |_| PLUGIN_RUN_CHANGED);
    let (url, remote, profile, identity) = {
        let entry = state.running.lock().await;
        let Some(entry) = entry.get(instance_id) else {
            return Err(run_changed.to_string());
        };
        if expected.is_some_and(|identity| !Arc::ptr_eq(&entry.kill, identity)) {
            return Err(run_changed.to_string());
        }
        (
            entry.url.clone(),
            entry.remote.clone(),
            entry.profile.clone(),
            entry.kill.clone(),
        )
    };
    let Some(run) = remote else {
        return url.ok_or_else(|| NOT_RUNNING.to_string());
    };
    let remote_url = match run.remote_url.clone() {
        Some(remote_url) => remote_url,
        None => repair_remote_address(state, instance_id, &profile, &run)
            .await
            .ok_or_else(|| ADDRESS_UNKNOWN.to_string())?,
    };
    publish_reachable_remote_url(
        state,
        instance_id,
        &run,
        &remote_url,
        Some(&identity),
        run_changed,
    )
    .await
}

async fn publish_reachable_remote_url(
    state: &AppState,
    instance_id: &str,
    run: &RemoteRun,
    remote_url: &str,
    identity: Option<&Arc<Notify>>,
    run_changed: &str,
) -> Result<String, String> {
    let reachable = crate::tunnel::reachable_url(state, &run.host, remote_url).await;
    let mut running = state.running.lock().await;
    let entry = running.get_mut(instance_id).filter(|entry| {
        identity.is_none_or(|identity| Arc::ptr_eq(&entry.kill, identity))
            && entry.remote.as_ref().is_some_and(|current| {
                current.same_process(run) && current.remote_url.as_deref() == Some(remote_url)
            })
    });
    let Some(entry) = entry else {
        return Err(run_changed.to_string());
    };
    entry.url = reachable.as_ref().ok().cloned();
    reachable
}

pub(crate) async fn reachable_url_and_emit<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    instance_id: &str,
) -> Result<String, String> {
    let result = reachable_url_for(state, instance_id).await;
    if let Some(status) = list_statuses(state)
        .await
        .into_iter()
        .find(|status| status.id == instance_id && status.remote_url.is_some())
    {
        emit_status(app, &status);
    }
    result
}

const REMOTE_TAIL_WAIT_SECS: u64 = 10;

const REMOTE_FOLLOW_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

fn remote_record_path(data_dir: &Path) -> String {
    data_dir.join("running.json").to_string_lossy().to_string()
}

static REMOTE_RECORD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const REMOTE_RECORD_ATTEMPTS: usize = 4;

type RemoteRecordMap = serde_json::Map<String, serde_json::Value>;

async fn read_remote_record_bytes(
    state: &AppState,
    host: &crate::ssh::RemoteHost,
    path: &str,
) -> Result<Option<Vec<u8>>, String> {
    crate::remote::read_file_optional(&*state.host_transport, host, path)
        .await
        .map_err(|e| format!("读取那台机器上的运行记录失败（{path}）：{e}"))
}

fn parse_remote_records(bytes: Option<&[u8]>, path: &str) -> Result<RemoteRecordMap, String> {
    let Some(bytes) = bytes else {
        return Ok(RemoteRecordMap::new());
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(RemoteRecordMap::new());
    }
    serde_json::from_slice(bytes)
        .map_err(|_| format!("那台机器上的运行记录不是有效的 JSON 对象（{path}）"))
}

async fn read_remote_records(
    state: &AppState,
    host: &crate::ssh::RemoteHost,
    data_dir: &Path,
) -> Result<RemoteRecordMap, String> {
    let path = remote_record_path(data_dir);
    let bytes = read_remote_record_bytes(state, host, &path).await?;
    parse_remote_records(bytes.as_deref(), &path)
}

async fn update_remote_records(
    state: &AppState,
    run: &RemoteRun,
    update: impl Fn(&mut RemoteRecordMap) -> bool,
) -> Result<(), String> {
    update_remote_records_if_current(state, run, None, update).await
}

async fn update_remote_records_if_current(
    state: &AppState,
    run: &RemoteRun,
    current_id: Option<&str>,
    update: impl Fn(&mut RemoteRecordMap) -> bool,
) -> Result<(), String> {
    let _guard = REMOTE_RECORD_LOCK.lock().await;
    let path = remote_record_path(&run.data_dir);
    for _ in 0..REMOTE_RECORD_ATTEMPTS {
        let previous = read_remote_record_bytes(state, &run.host, &path).await?;
        let mut map = parse_remote_records(previous.as_deref(), &path)?;
        if let Some(id) = current_id {
            if !remote_entry_matches(state, id, run).await {
                return Ok(());
            }
        }
        if !update(&mut map) {
            return Ok(());
        }
        let raw =
            serde_json::to_vec_pretty(&map).map_err(|e| format!("序列化运行记录失败：{e}"))?;
        let replaced = state
            .host_transport
            .replace_file_if_unchanged(&run.host, &path, previous.as_deref(), raw)
            .await
            .map_err(|e| format!("写入那台机器上的运行记录失败（{path}）：{e}"))?;
        if replaced {
            return Ok(());
        }
    }
    Err(format!(
        "那台机器上的运行记录持续被其他启动器修改（{path}），请重试"
    ))
}

pub(crate) async fn remember_remote_run(
    state: &AppState,
    instance_id: &str,
    record: &RemoteRunRecord,
    run: &RemoteRun,
) -> Result<(), String> {
    let value = serde_json::to_value(record).map_err(|e| format!("序列化运行记录失败：{e}"))?;
    update_remote_records(state, run, |map| {
        map.insert(instance_id.to_string(), value.clone());
        true
    })
    .await
}

pub(crate) async fn refresh_remote_run_record(
    state: &AppState,
    instance_id: &str,
    record: &RemoteRunRecord,
    run: &RemoteRun,
) -> Result<(), String> {
    let value = serde_json::to_value(record).map_err(|e| format!("序列化运行记录失败：{e}"))?;
    update_remote_records(state, run, |map| {
        let Some(current) = map.get_mut(instance_id) else {
            return false;
        };
        if current["pid"].as_i64() != Some(i64::from(run.pid))
            || current["started_at"].as_u64() != run.started_at
        {
            return false;
        }
        *current = value.clone();
        true
    })
    .await
}

fn remote_record_matches(record: &serde_json::Value, run: &RemoteRun) -> bool {
    record["pid"].as_i64() == Some(i64::from(run.pid))
        && record["started_at"].as_u64() == run.started_at
}

async fn remember_observed_remote_run(
    state: &AppState,
    id: &str,
    profile: &str,
    run: &RemoteRun,
    remote_url: Option<&str>,
    previous: &RemoteRun,
) -> Result<(), String> {
    let record = RemoteRunRecord {
        url: remote_url.map(str::to_string),
        token: remote_url.and_then(token_of),
        profile: profile.to_string(),
        pid: run.pid,
        started_at: run.started_at,
    };
    let value = serde_json::to_value(record).map_err(|e| format!("序列化运行记录失败：{e}"))?;
    update_remote_records_if_current(state, run, Some(id), |map| {
        if recorded_remote_owner(map, id, run.pid, run.started_at).is_some()
            || map
                .get(id)
                .is_some_and(|entry| !remote_record_matches(entry, previous))
        {
            return false;
        }
        map.insert(id.to_string(), value.clone());
        true
    })
    .await
}

async fn clean_retired_remote_run(state: &AppState, id: &str, run: &RemoteRun) {
    if let Err(e) = update_remote_records(state, run, |map| {
        if map
            .get(id)
            .is_some_and(|entry| remote_record_matches(entry, run))
        {
            map.remove(id);
            true
        } else {
            false
        }
    })
    .await
    {
        crate::log_warn!("实例 {id} 的远端运行记录没能清掉：{e}");
    }
    if !state.running.lock().await.contains_key(id) {
        withdraw_forward(state, run).await;
    }
}

pub(crate) async fn forget_remote_run(
    state: &AppState,
    instance_id: &str,
    run: &RemoteRun,
) -> Result<(), String> {
    update_remote_records(state, run, |map| map.remove(instance_id).is_some()).await
}

fn token_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url.trim())
        .ok()?
        .query_pairs()
        .find(|(k, _)| k == "token")
        .map(|(_, value)| value.to_string())
}

pub(crate) fn url_in(line: &str) -> Option<String> {
    url_re().captures(line).map(|cap| cap[1].to_string())
}

fn profile_package_json(home_path: &Path, profile: &str) -> PathBuf {
    crate::profile::profile_dir(home_path, profile)
        .ok()
        .map(|dir| dir.join("package.json"))
        .unwrap_or_else(|| {
            home_path
                .join("profiles")
                .join(profile)
                .join("package.json")
        })
}

fn web_profile_document(raw: &str) -> bool {
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    doc.pointer("/dsh/profile/bundles")
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .any(|b| b.as_str() == Some("@deepseek-ai/dsh-web-app"))
        })
        .unwrap_or(false)
}

fn is_web_profile_from_manifest(profile: &str, manifest: Option<&str>) -> bool {
    manifest.map_or(profile == "web", web_profile_document)
}

async fn assert_remote_lan_bind_port(
    state: &AppState,
    run_host: &crate::ssh::RemoteHost,
    home_path: &Path,
    profile: &str,
    port: u16,
    document: Option<Vec<u8>>,
) {
    let Some(patch) = crate::profile::lan_bind_patch_path(home_path, profile) else {
        return;
    };
    let Some(bytes) = document else {
        return;
    };
    let path = patch.to_string_lossy().to_string();
    let raw = String::from_utf8_lossy(&bytes).to_string();
    let updated = crate::profile::set_lan_bind_port(&raw, port);
    if updated == raw {
        return;
    }
    if let Err(e) = state
        .host_transport
        .write_file(run_host, &path, updated.into_bytes())
        .await
    {
        crate::log_warn!("固定那台机器上 profile 的端口失败（{path}）: {e}");
    }
}

struct ProfileDocuments {
    modules: Option<Vec<u8>>,
    workspace: Option<Vec<u8>>,
    npmrc: Option<Vec<u8>>,
}

async fn pin_remote_profile_store(
    state: &AppState,
    run_host: &crate::ssh::RemoteHost,
    home_path: &Path,
    profile: &str,
    data_dir: &Path,
    documents: ProfileDocuments,
) {
    let Ok(dir) = crate::profile::profile_dir(home_path, profile) else {
        return;
    };
    let text = |bytes: Option<Vec<u8>>| bytes.map(|b| String::from_utf8_lossy(&b).to_string());

    let linked = text(documents.modules)
        .as_deref()
        .and_then(crate::plugins::linked_store_document);
    let store = crate::plugins::store_target_from(
        linked.as_deref(),
        &crate::toolchain::store_dir(data_dir),
    );

    let workspace_path = dir.join("pnpm-workspace.yaml");
    let workspace_raw = text(documents.workspace);
    if let Some(out) = crate::plugins::store_pin_document(workspace_raw.as_deref(), &store) {
        let path = workspace_path.to_string_lossy().to_string();
        if let Err(e) = state
            .host_transport
            .write_file(run_host, &path, out.into_bytes())
            .await
        {
            crate::log_warn!("固定那台机器上 profile 的 pnpm store 失败（{path}）: {e}");
        }
    }

    let npmrc_path = dir.join(".npmrc");
    let npmrc_raw = text(documents.npmrc).unwrap_or_default();
    if let Some(out) = crate::plugins::npmrc_document(&npmrc_raw) {
        let path = npmrc_path.to_string_lossy().to_string();
        if let Err(e) = state
            .host_transport
            .write_file(run_host, &path, out.into_bytes())
            .await
        {
            crate::log_warn!("固定那台机器上 profile 的 peer 策略失败（{path}）: {e}");
        }
    }
}

pub(crate) fn remote_instance_log_path(data_dir: &Path, instance_id: &str) -> String {
    data_dir
        .join("logs")
        .join(format!("{instance_id}.log"))
        .to_string_lossy()
        .to_string()
}

#[derive(Clone, Debug)]
pub(crate) struct RemoteStart {
    pub run: RemoteRun,
    pub offset: u64,
}

async fn remote_version_bin(
    state: &AppState,
    host: &crate::ssh::RemoteHost,
    version: &DshVersion,
) -> Result<(PathBuf, bool), String> {
    let (checkout, ready) = crate::remote::cli_layout(&*state.host_transport, host, &version.dir)
        .await
        .map_err(|e| format!("无法确认那台机器上的 DSH 入口：{e}"))?;
    let bin = crate::launch::version_bin_for_layout(&version.dir, checkout);
    if !ready {
        return Err(format!(
            "版本 {} 安装不完整（缺少 {}），请重新安装",
            version.version,
            bin.display()
        ));
    }
    Ok((bin, checkout))
}

pub(crate) async fn spawn_remote_instance(
    state: &AppState,
    cfg: &crate::config::Config,
    host: &Host,
    inst: &DshInstance,
    version: &DshVersion,
    profile: &str,
) -> Result<RemoteStart, String> {
    let run_host = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
    let data_dir = host.data_dir(&state.data_dir)?;

    let (bin, checkout) = remote_version_bin(state, &run_host, version).await?;
    let home_path = cfg
        .homes
        .iter()
        .find(|h| h.id == inst.home_id)
        .map(|h| h.path.clone());
    let profile_pkg = home_path
        .as_deref()
        .map(|home| profile_package_json(home, profile));
    let startup = crate::launch::web_app_startup_for_layout(&version.dir, checkout);
    let patch = home_path
        .as_deref()
        .and_then(|home| crate::profile::lan_bind_patch_path(home, profile));
    let profile_dir = home_path
        .as_deref()
        .and_then(|home| crate::profile::profile_dir(home, profile).ok());

    let modules_path = profile_dir
        .as_ref()
        .map(|d| d.join("node_modules/.modules.yaml"));
    let workspace_path = profile_dir.as_ref().map(|d| d.join("pnpm-workspace.yaml"));
    let npmrc_path = profile_dir.as_ref().map(|d| d.join(".npmrc"));

    let mut paths = Vec::new();
    let optional: [Option<&Path>; 6] = [
        profile_pkg.as_deref(),
        Some(startup.as_path()),
        patch.as_deref(),
        modules_path.as_deref(),
        workspace_path.as_deref(),
        npmrc_path.as_deref(),
    ];
    for path in optional.iter().flatten() {
        paths.push(path.to_string_lossy().to_string());
    }
    let mut answers = crate::remote::read_files(&*state.host_transport, &run_host, &paths)
        .await
        .map_err(|e| format!("无法读取「{}」上的文件：{e}", host.display_name))?
        .into_iter();
    let mut next = |asked: bool| -> Option<Vec<u8>> {
        if asked {
            answers.next().flatten()
        } else {
            None
        }
    };

    let profile_doc = next(profile_pkg.is_some());
    let is_web = is_web_profile_from_manifest(
        profile,
        profile_doc
            .as_deref()
            .map(String::from_utf8_lossy)
            .as_deref(),
    );
    let startup_doc = next(true);
    let patch_doc = next(patch.is_some());
    let has_profile_dir = profile_dir.is_some();
    let modules_doc = next(has_profile_dir);
    let workspace_doc = next(has_profile_dir);
    let npmrc_doc = next(has_profile_dir);

    let web_port = is_web.then(|| inst.port.unwrap_or(0));

    if let (true, Some(home)) = (is_web, home_path.as_deref()) {
        assert_remote_lan_bind_port(
            state,
            &run_host,
            home,
            profile,
            inst.port.unwrap_or(0),
            patch_doc,
        )
        .await;
    }
    if let Some(home) = home_path.as_deref() {
        pin_remote_profile_store(
            state,
            &run_host,
            home,
            profile,
            &data_dir,
            ProfileDocuments {
                modules: modules_doc,
                workspace: workspace_doc,
                npmrc: npmrc_doc,
            },
        )
        .await;
    }

    let (node, path_dirs) = crate::runtime::remote_spawn_tools(state, host, &run_host).await?;
    let no_open = web_port.is_some()
        && startup_doc
            .as_deref()
            .map(|bytes| crate::launch::supports_no_open(&String::from_utf8_lossy(bytes)))
            .unwrap_or(false);
    let instance_argv = crate::launch::instance_argv(&node, &bin, profile, web_port, no_open);

    let mut argv = vec!["/usr/bin/env".to_string()];
    for (key, value) in crate::launch::instance_env_for(cfg, &inst.id, host)? {
        argv.push(format!("{key}={value}"));
    }
    argv.extend(instance_argv);

    let log_path = crate::process::remote_instance_log_path(&data_dir, &inst.id);

    let offset = crate::remote::log_size(&*state.host_transport, &run_host, &log_path)
        .await
        .map_err(|e| format!("无法读取那台机器上的日志（{log_path}）：{e}"))?;

    let pid = state
        .host_transport
        .spawn_detached(
            &run_host,
            &crate::remote::instance_output_argv(&node, &log_path, argv),
            &log_path,
            &path_dirs,
        )
        .await
        .map_err(|e| format!("在「{}」上启动失败：{e}", host.display_name))?;
    let started_at = crate::remote::process_start_time(&*state.host_transport, &run_host, pid)
        .await
        .ok()
        .flatten();
    let started_at = match started_at {
        Some(_) => started_at,
        None => {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let retry = crate::remote::process_start_time(&*state.host_transport, &run_host, pid)
                .await
                .ok()
                .flatten();
            if retry.is_none() {
                crate::log_warn!(
                    "读不到远端 pid {pid} 的启动时间：停止时会先要求核对，而不是直接发信号"
                );
            }
            retry
        }
    };

    let run = RemoteRun {
        host_id: host.id.clone(),
        host: run_host,
        remote_url: None,
        pid,
        started_at,
        data_dir,
        log_path,
    };
    let record = RemoteRunRecord {
        url: None,
        token: None,
        profile: profile.to_string(),
        pid,
        started_at,
    };
    if let Err(e) = remember_remote_run(state, &inst.id, &record, &run).await {
        crate::log_warn!(
            "实例 {} 的远端运行记录没写上（{e}）；进程已在 pid {pid} 上跑",
            inst.id
        );
    }

    Ok(RemoteStart { run, offset })
}

const REMOTE_PRIME_LOG_LINES: usize = 200;
const REMOTE_PRIME_WAIT: std::time::Duration = std::time::Duration::from_secs(90);

pub(crate) async fn ensure_remote_web_profile_template(
    state: &AppState,
    host: &Host,
    version: &DshVersion,
    home_path: &Path,
) -> Result<(), String> {
    let transport = &*state.host_transport;
    let run_host = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
    let data_dir = host.data_dir(&state.data_dir)?;
    let profiles = crate::profile::profiles_dir(home_path);

    let listed =
        crate::remote::list_profiles_info(transport, &run_host, &profiles.to_string_lossy())
            .await
            .map_err(|e| format!("无法读取「{}」上的 Profile 列表：{e}", host.display_name))?;
    if listed.is_user_default || !listed.profiles.is_empty() {
        return Ok(());
    }

    let (bin, _) = remote_version_bin(state, &run_host, version).await?;

    let node = crate::runtime::node_for_spawn_checked_for(state, Some(&host.id)).await?;
    let mut argv = vec![
        "/usr/bin/env".to_string(),
        format!("DSH_HOME={}", home_path.to_string_lossy()),
    ];
    argv.extend(crate::launch::template_boot_argv(&node, &bin, 0));

    let log_path = remote_prime_log_path(&data_dir, home_path);
    let offset = crate::remote::log_size(transport, &run_host, &log_path)
        .await
        .map_err(|e| format!("无法读取那台机器上的日志（{log_path}）：{e}"))?;
    let pid = state
        .host_transport
        .spawn_detached(
            &run_host,
            &crate::remote::instance_output_argv(&node, &log_path, argv),
            &log_path,
            &[],
        )
        .await
        .map_err(|e| format!("在「{}」上启动失败：{e}", host.display_name))?;
    let started_at = crate::remote::process_start_time(transport, &run_host, pid)
        .await
        .ok()
        .flatten();
    let run = RemoteRun {
        host_id: host.id.clone(),
        host: run_host,
        remote_url: None,
        pid,
        started_at,
        data_dir: data_dir.clone(),
        log_path: log_path.clone(),
    };

    let mut offset = offset;
    let mut pending = String::new();
    let mut tail: Vec<String> = Vec::new();
    let mut ready = false;
    let deadline = std::time::Instant::now() + REMOTE_PRIME_WAIT;
    let followed = loop {
        let chunk = match crate::remote::tail(
            transport,
            &run.host,
            &log_path,
            offset,
            pid,
            REMOTE_TAIL_WAIT_SECS,
        )
        .await
        {
            Ok(chunk) => chunk,
            Err(e) => break Err(format!("读取那台机器上的日志失败（{log_path}）：{e}")),
        };
        offset = chunk.offset;
        pending.push_str(&chunk.text);
        let mut lines = Vec::new();
        if crate::remote::take_log_lines(&mut pending, &mut lines) {
            crate::log_warn!(
                "「{}」上预热 profile 的输出有一行超过 {} 字节，已截断",
                host.display_name,
                crate::remote::MAX_LOG_LINE_BYTES
            );
        }
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            if url_in(&line).is_some() {
                ready = true;
            }
            if tail.len() >= REMOTE_PRIME_LOG_LINES {
                tail.remove(0);
            }
            tail.push(line);
        }
        if ready || !chunk.alive || std::time::Instant::now() >= deadline {
            break Ok(());
        }
    };

    let stop_failure = prime_stop_failure(host, pid, stop_remote_run(state, &run).await);
    if let Err(reason) = followed {
        let reason = match stop_failure {
            Some(stop) => format!("{reason}。{stop}"),
            None => reason,
        };
        return Err(crate::applog::redact_urls(&reason).into_owned());
    }
    if let Some(said) = stop_failure {
        return Err(crate::applog::redact_urls(&said).into_owned());
    }

    if !ready {
        return Err(format!(
            "在「{}」上生成 web profile 超时或失败：{}",
            host.display_name,
            prime_log_summary(&tail)
        ));
    }

    let web_dir = profiles.join("web");
    let temp_dir = profiles.join("__temp__");
    crate::remote::copy_profile(
        transport,
        &run.host,
        &web_dir.to_string_lossy(),
        &temp_dir.to_string_lossy(),
    )
    .await
    .map_err(|e| format!("复制 __temp__ profile 失败：{e}"))?;
    scrub_remote_profile_port_pin(state, &run.host, &temp_dir).await;
    crate::log_info!(
        "「{}」上 {} 的 web profile 模板已建好（pid {pid}）",
        host.display_name,
        home_path.display()
    );
    Ok(())
}

fn remote_prime_log_path(data_dir: &Path, home_path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(home_path.to_string_lossy().as_bytes());
    let short: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    data_dir
        .join("logs")
        .join(format!("profile-{short}.log"))
        .to_string_lossy()
        .to_string()
}

fn prime_stop_failure(host: &Host, pid: i32, outcome: RemoteStop) -> Option<String> {
    match outcome {
        RemoteStop::Stopped => None,
        RemoteStop::Unreachable(reason) => Some(format!(
            "「{}」上生成 web profile 的进程（pid {pid}）没能停下：{reason}",
            host.display_name
        )),
        RemoteStop::NotSignalled(reason)
        | RemoteStop::Reused(reason)
        | RemoteStop::StillRunning(reason) => Some(format!(
            "「{}」上生成 web profile 的进程（pid {pid}）还在：{reason}",
            host.display_name
        )),
    }
}

fn prime_log_summary(tail: &[String]) -> String {
    let errors: Vec<&String> = tail
        .iter()
        .filter(|line| line.to_lowercase().contains("error"))
        .collect();
    let source: &[&String] = if errors.is_empty() {
        &tail.iter().collect::<Vec<_>>()
    } else {
        &errors
    };
    let said = source
        .iter()
        .rev()
        .take(2)
        .rev()
        .map(|line| line.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    if said.is_empty() {
        "DSH 没有打印出任何输出".to_string()
    } else {
        crate::applog::redact_urls(&said).into_owned()
    }
}

async fn scrub_remote_profile_port_pin(
    state: &AppState,
    run_host: &crate::ssh::RemoteHost,
    profile_dir: &Path,
) {
    let patch = profile_dir.join("cordis.patch.yml");
    let path = patch.to_string_lossy().to_string();
    let raw = match crate::remote::read_file_optional(&*state.host_transport, run_host, &path).await
    {
        Ok(Some(bytes)) => String::from_utf8_lossy(&bytes).to_string(),
        Ok(None) | Err(_) => return,
    };
    let scrubbed = crate::profile::scrub_port_pin(&raw);
    if scrubbed == raw {
        return;
    }
    if let Err(e) = state
        .host_transport
        .write_file(run_host, &path, scrubbed.into_bytes())
        .await
    {
        crate::log_warn!("清掉那台机器上 profile 模板的端口钉死失败（{path}）: {e}");
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteLogRead {
    pub offset: u64,
    pub url: Option<String>,
    pub alive: bool,
}

pub(crate) async fn read_remote_log(
    state: &AppState,
    instance_id: &str,
    run: &RemoteRun,
    offset: u64,
    pending: &mut String,
) -> Result<RemoteLogRead, String> {
    let chunk = crate::remote::tail_instance(
        &*state.host_transport,
        &run.host,
        &run.log_path,
        offset,
        run.pid,
        REMOTE_TAIL_WAIT_SECS,
    )
    .await
    .map_err(|e| format!("读取那台机器上的日志失败（{}）：{e}", run.log_path))?;

    pending.push_str(&chunk.text);
    let mut lines = Vec::new();
    if crate::remote::take_log_lines(pending, &mut lines) {
        crate::log_warn!(
            "实例 {instance_id} 的输出有一行超过 {} 字节，已截断",
            crate::remote::MAX_LOG_LINE_BYTES
        );
    }
    let url = chunk.ready_url.or_else(|| {
        lines
            .iter()
            .filter_map(|line| url_in(line))
            .find(|url| !url.ends_with("[已隐藏]"))
    });

    Ok(RemoteLogRead {
        offset: chunk.offset,
        url,
        alive: chunk.alive,
    })
}

async fn remember_remote_ready(
    state: &AppState,
    id: &str,
    profile: &str,
    run: &RemoteRun,
    url: &str,
) -> Result<(), String> {
    let record = RemoteRunRecord {
        url: Some(url.to_string()),
        token: token_of(url),
        profile: profile.to_string(),
        pid: run.pid,
        started_at: run.started_at,
    };
    refresh_remote_run_record(state, id, &record, run).await
}

async fn start_remote_instance<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    cfg: &crate::config::Config,
    host: &Host,
    inst: &DshInstance,
    version: &DshVersion,
    profile: &str,
) -> Result<(), String> {
    let (run_host, data_dir) = remote_parts(host, &state.data_dir)?;
    if let Some(port) = inst.port {
        check_fixed_port(state, &inst.id, Some(&run_host.target), port).await?;
    }
    emit_status(
        app,
        &InstanceStatus {
            id: inst.id.clone(),
            state: InstanceState::Starting,
            url: None,
            remote_url: None,
            profile: Some(profile.to_string()),
            exit_code: None,
        },
    );

    let result = start_remote_instance_reserved(
        app, state, cfg, host, inst, version, profile, run_host, data_dir,
    )
    .await;
    if let Err(error) = &result {
        let final_state = if state.host_unreachable_reason(&host.id).is_some() {
            InstanceState::Unreachable
        } else {
            InstanceState::Stopped
        };
        crate::log_warn!("实例 {} 启动失败：{error}", inst.id);
        emit_status(
            app,
            &InstanceStatus {
                id: inst.id.clone(),
                state: final_state,
                url: None,
                remote_url: None,
                profile: Some(profile.to_string()),
                exit_code: None,
            },
        );
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn start_remote_instance_reserved<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    cfg: &crate::config::Config,
    host: &Host,
    inst: &DshInstance,
    version: &DshVersion,
    profile: &str,
    run_host: crate::ssh::RemoteHost,
    data_dir: PathBuf,
) -> Result<(), String> {
    match check_remote_instance(state, inst, host).await {
        RemoteVerdict::Running {
            pid,
            started_at,
            url,
            profile: running_profile,
        } => {
            state.set_host_status(&host.id, HostStatus::reachable());
            let adopted = adopt_remote_process(
                app,
                state,
                inst,
                &running_profile,
                RemoteRun::of(host, run_host, data_dir, &inst.id, pid, started_at),
                url,
            )
            .await;
            return if adopted {
                Ok(())
            } else {
                Err(format!(
                    "端口 {} 的 DSH 进程已由另一个实例管理，请修改实例端口",
                    inst.port.unwrap_or(0)
                ))
            };
        }
        RemoteVerdict::Occupied { pid, command } => {
            state.set_host_status(&host.id, HostStatus::reachable());
            return Err(format!(
                "端口 {} 在「{}」上已被其他进程占用（pid {}，{}），请先释放该端口或修改实例端口",
                inst.port.unwrap_or(0),
                host.display_name,
                pid.map(|p| p.to_string())
                    .unwrap_or_else(|| "未知".to_string()),
                if command.is_empty() {
                    "未知进程"
                } else {
                    &command
                }
            ));
        }
        RemoteVerdict::OwnedElsewhere(reason) => {
            state.set_host_status(&host.id, HostStatus::reachable());
            return Err(reason);
        }
        RemoteVerdict::Stopped => state.set_host_status(&host.id, HostStatus::reachable()),
        RemoteVerdict::Unreachable(reason) => {
            state.set_host_status(&host.id, HostStatus::unreachable(reason.clone()));
            return Err(format!(
                "无法确认「{}」上的端口状态，已停止启动：{reason}",
                host.display_name
            ));
        }
    }

    let start = spawn_remote_instance(state, cfg, host, inst, version, profile).await?;

    crate::log_info!(
        "实例 {} 已在「{}」上拉起（pid {}，profile: {profile}）",
        inst.id,
        host.display_name,
        start.run.pid
    );

    if let Err(e) = register_running(
        app,
        state,
        &inst.id,
        RunningInstance {
            home_id: inst.home_id.clone(),
            local_pid: None,
            fixed_port: inst.port,
            kill: Arc::new(Notify::new()),
            profile: profile.to_string(),
            url: None,
            adopted: None,
            remote: Some(start.run.clone()),
        },
    )
    .await
    {
        crate::log_warn!(
            "实例 {} 在「{}」上已拉起，但登记运行状态失败：{e}",
            inst.id,
            host.display_name
        );
        return Err(e);
    }
    follow_remote_instance(app, &inst.id, profile, start.run, start.offset);
    Ok(())
}

fn follow_remote_instance<R: tauri::Runtime>(
    app: &AppHandle<R>,
    instance_id: &str,
    profile: &str,
    run: RemoteRun,
    offset: u64,
) {
    let app = app.clone();
    let id = instance_id.to_string();
    let profile = profile.to_string();
    tauri::async_runtime::spawn(async move {
        let mut offset = offset;
        let mut pending = String::new();
        let mut announced = false;
        let mut fallback_status = None;
        loop {
            let state = app.state::<AppState>();
            if !remote_entry_matches(&state, &id, &run).await {
                return;
            }

            let read = read_remote_log(&state, &id, &run, offset, &mut pending).await;
            let verify_process = read.is_err()
                || (fallback_status == Some(InstanceState::Unreachable)
                    && read
                        .as_ref()
                        .is_ok_and(|read| read.alive && read.url.is_none()));
            if !announced && verify_process {
                match check_remote_follow_process(&app, &state, &id, &run, &mut fallback_status)
                    .await
                {
                    Some(FollowProcess::Gone) => {
                        if !reconcile_remote_exit(&app, &state, &id, &run).await {
                            return;
                        }
                        tokio::time::sleep(REMOTE_WATCH_BACKOFF).await;
                        continue;
                    }
                    Some(FollowProcess::Retry) => {}
                    None => return,
                }
            }
            let read = match read {
                Ok(read) => read,
                Err(e) => {
                    crate::log_warn!("实例 {id} 的远端日志暂时读不到：{e}");
                    tokio::time::sleep(REMOTE_FOLLOW_RETRY).await;
                    continue;
                }
            };
            offset = read.offset;
            if let Some(remote_url) = read.url.filter(|_| !announced) {
                announced = true;
                if !publish_remote_ready(&app, &state, &id, &profile, &run, remote_url).await {
                    return;
                }
            }

            if !read.alive {
                if reconcile_remote_exit(&app, &state, &id, &run).await {
                    tokio::time::sleep(REMOTE_WATCH_BACKOFF).await;
                    continue;
                }
                return;
            }
        }
    });
}

enum FollowProcess {
    Gone,
    Retry,
}

async fn check_remote_follow_process<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    run: &RemoteRun,
    last_status: &mut Option<InstanceState>,
) -> Option<FollowProcess> {
    let observed =
        crate::remote::observe_process_start(&*state.host_transport, &run.host, run.pid).await;
    let _commit = lock_lifecycle(state).await.ok()?;
    let snapshot = running_snapshot(state, id).await?;
    let current = snapshot
        .remote
        .as_ref()
        .filter(|current| current.same_process(run))?;
    let status = match observed {
        Ok(observed) => {
            state.set_host_status(&run.host_id, HostStatus::reachable());
            if observed.gone
                || matches!(
                    (run.started_at, observed.started_at),
                    (Some(expected), Some(actual)) if expected != actual
                )
            {
                return Some(FollowProcess::Gone);
            }
            if run.started_at.is_some() && run.started_at == observed.started_at {
                InstanceState::Running
            } else {
                InstanceState::Unreachable
            }
        }
        Err(e) => {
            if e.kind != crate::ssh::HostErrorKind::RemoteCommand {
                state.set_host_status(&run.host_id, HostStatus::unreachable(e.to_string()));
            }
            InstanceState::Unreachable
        }
    };
    if last_status.as_ref() != Some(&status) {
        *last_status = Some(status.clone());
        emit_status(
            app,
            &InstanceStatus {
                id: id.to_string(),
                state: status,
                url: snapshot.url,
                remote_url: current.remote_url.clone(),
                profile: Some(snapshot.profile),
                exit_code: None,
            },
        );
    }
    Some(FollowProcess::Retry)
}

async fn publish_remote_ready<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    profile: &str,
    run: &RemoteRun,
    remote_url: String,
) -> bool {
    {
        let Ok(_commit) = lock_lifecycle(state).await else {
            return false;
        };
        let mut running = state.running.lock().await;
        let Some(current) = running
            .get_mut(id)
            .and_then(|entry| entry.remote.as_mut())
            .filter(|current| current.same_process(run))
        else {
            return false;
        };
        current.remote_url = Some(remote_url.clone());
    }
    if let Err(e) = remember_remote_ready(state, id, profile, run, &remote_url).await {
        crate::log_warn!("实例 {id} 的远端运行记录没写上（{e}）");
    }
    let local_url = local_address_for(state, id, &run.host, &remote_url).await;
    let Ok(_commit) = lock_lifecycle(state).await else {
        return false;
    };
    let mut running = state.running.lock().await;
    let Some(entry) = running.get_mut(id).filter(|entry| {
        entry.remote.as_ref().is_some_and(|current| {
            current.same_process(run) && current.remote_url.as_ref() == Some(&remote_url)
        })
    }) else {
        return false;
    };
    entry.url = local_url.clone();
    state.set_host_status(&run.host_id, HostStatus::reachable());
    crate::log_info!("实例 {id} 已就绪：{remote_url}");
    emit_status(
        app,
        &InstanceStatus {
            id: id.to_string(),
            state: InstanceState::Running,
            url: local_url,
            remote_url: Some(remote_url),
            profile: Some(profile.to_string()),
            exit_code: None,
        },
    );
    true
}

const REMOTE_STOP_WAIT_SECS: u64 = 20;

const REMOTE_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
const REMOTE_WATCH_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);

const REMOTE_SUCCESSOR_ATTEMPTS: usize = 10;
const REMOTE_SUCCESSOR_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

const REMOTE_STOP_REPLACEMENT_ROUNDS: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteVerdict {
    Running {
        pid: i32,
        started_at: Option<u64>,
        url: Option<String>,
        profile: String,
    },
    Stopped,
    Occupied {
        pid: Option<i32>,
        command: String,
    },
    OwnedElsewhere(String),
    Unreachable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteStop {
    Stopped,
    NotSignalled(String),
    Reused(String),
    StillRunning(String),
    Unreachable(String),
}

pub(crate) async fn stop_remote_run(state: &AppState, run: &RemoteRun) -> RemoteStop {
    let target = run.host.target.clone();
    let outcome = crate::remote::stop_run(
        &*state.host_transport,
        &run.host,
        run.pid,
        run.started_at,
        REMOTE_STOP_WAIT_SECS,
    )
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(e) => {
            crate::log_warn!("停止远端实例失败（{target}，pid {}）：{e}", run.pid);
            let reason = format!("在「{target}」上停止 pid {} 失败：{e}", run.pid);
            return if e.kind == crate::ssh::HostErrorKind::RemoteCommand {
                RemoteStop::NotSignalled(reason)
            } else {
                RemoteStop::Unreachable(reason)
            };
        }
    };
    match outcome {
        StopOutcome::Stopped | StopOutcome::Gone => RemoteStop::Stopped,
        StopOutcome::Reused { now, recorded } => RemoteStop::Reused(format!(
            "pid {} 在「{target}」上已被系统复用（现在的启动时间 {}，启动时记下的是 {}）：没有发信号",
            run.pid,
            now.map(|n| n.to_string()).unwrap_or_else(|| "读不到".to_string()),
            recorded
                .map(|n| n.to_string())
                .unwrap_or_else(|| "没记下".to_string())
        )),
        StopOutcome::Unreadable => RemoteStop::NotSignalled(format!(
            "「{target}」上读不到 pid {} 的启动时间（/proc/<pid>/stat 打不开），没法确认它还是启动时那个进程：没有发信号。请在那台机器上核对后自行停止：ssh {target} 'kill -TERM -- -{}'",
            run.pid, run.pid
        )),
        StopOutcome::Unprepared => RemoteStop::NotSignalled(format!(
            "启动时没能记下 pid {} 的启动时间，现在无法确认它还是那个进程：没有发信号。请在那台机器上核对后停止：ssh {target} 'kill -TERM -- -{}'",
            run.pid, run.pid
        )),
        StopOutcome::Refused => RemoteStop::NotSignalled(format!(
            "「{target}」上给 pid {} 发终止信号被拒绝（权限不足？），进程还在",
            run.pid
        )),
        StopOutcome::Lingering => RemoteStop::StillRunning(format!(
            "远端进程（{target}，pid {}）在 {REMOTE_STOP_WAIT_SECS} 秒内没有响应终止信号",
            run.pid
        )),
    }
}

fn recall_remote_run(
    records: &RemoteRecordMap,
    instance_id: &str,
) -> Result<Option<RemoteRunRecord>, String> {
    records
        .get(instance_id)
        .map(|value| {
            let record: RemoteRunRecord = serde_json::from_value(value.clone())
                .map_err(|_| format!("实例 {instance_id} 的远端运行记录无法读取"))?;
            if record.pid <= 0 {
                return Err(format!(
                    "实例 {instance_id} 的远端运行记录没有有效的进程编号"
                ));
            }
            Ok(record)
        })
        .transpose()
}

fn recorded_remote_owner(
    records: &RemoteRecordMap,
    instance_id: &str,
    pid: i32,
    started_at: Option<u64>,
) -> Option<String> {
    records.iter().find_map(|(id, record)| {
        if id == instance_id || record["pid"].as_i64() != Some(i64::from(pid)) {
            return None;
        }
        match (record["started_at"].as_u64(), started_at) {
            (Some(recorded), Some(current)) if recorded != current => None,
            _ => Some(format!(
                "远端进程由另一个实例「{id}」管理，请先核对实例端口"
            )),
        }
    })
}

fn remote_parts(
    host: &Host,
    launcher_data_dir: &Path,
) -> Result<(crate::ssh::RemoteHost, PathBuf), String> {
    if host.builtin {
        return Err(format!(
            "「{}」是本机，它上面没有远端进程",
            host.display_name
        ));
    }
    let run_host =
        crate::ssh::RemoteHost::of(host, launcher_data_dir).map_err(|error| error.message)?;
    let data_dir = host.data_dir(launcher_data_dir)?;
    Ok((run_host, data_dir))
}

pub(crate) async fn check_remote_instance(
    state: &AppState,
    inst: &DshInstance,
    host: &Host,
) -> RemoteVerdict {
    check_remote_instance_for(state, inst, host, false).await
}

async fn check_remote_instance_for(
    state: &AppState,
    inst: &DshInstance,
    host: &Host,
    for_stop: bool,
) -> RemoteVerdict {
    let (run_host, data_dir) = match remote_parts(host, &state.data_dir) {
        Ok(parts) => parts,
        Err(reason) => return RemoteVerdict::Unreachable(reason),
    };
    let transport = &*state.host_transport;
    let records = match read_remote_records(state, &run_host, &data_dir).await {
        Ok(records) => records,
        Err(e) => return RemoteVerdict::Unreachable(e),
    };
    let record = match recall_remote_run(&records, &inst.id) {
        Ok(record) => record,
        Err(e) => return RemoteVerdict::Unreachable(e),
    };
    let profile = record
        .as_ref()
        .map(|r| r.profile.clone())
        .or_else(|| inst.last_profile.clone())
        .or_else(|| inst.default_profile.clone())
        .unwrap_or_else(|| "web".to_string());
    let url = record.as_ref().and_then(|r| r.url.clone());
    if let Some(record) = record.as_ref().filter(|_| for_stop || url.is_none()) {
        if for_stop {
            if let Some(reason) =
                recorded_remote_owner(&records, &inst.id, record.pid, record.started_at)
            {
                return RemoteVerdict::OwnedElsewhere(reason);
            }
            return RemoteVerdict::Running {
                pid: record.pid,
                started_at: record.started_at,
                url,
                profile,
            };
        }
        match crate::remote::observe_process_start(transport, &run_host, record.pid).await {
            Ok(observed) if observed.gone => {}
            Ok(observed) if record.started_at.is_some() && observed.started_at.is_some() => {
                if observed.started_at == record.started_at {
                    if let Some(reason) =
                        recorded_remote_owner(&records, &inst.id, record.pid, observed.started_at)
                    {
                        return RemoteVerdict::OwnedElsewhere(reason);
                    }
                    return RemoteVerdict::Running {
                        pid: record.pid,
                        started_at: observed.started_at,
                        url: None,
                        profile,
                    };
                }
            }
            _ => {
                return RemoteVerdict::Unreachable(format!(
                    "实例 {} 有远端运行记录，但无法核对 pid {} 的身份；请先停止实例",
                    inst.id, record.pid
                ))
            }
        }
    }
    let Some(port) = inst.port.or_else(|| url.as_deref().and_then(port_of_url)) else {
        return RemoteVerdict::Stopped;
    };
    let owner = match crate::remote::port_owner(transport, &run_host, port).await {
        Ok(owner) => owner,
        Err(e) => {
            return RemoteVerdict::Unreachable(format!(
                "在「{}」上查端口 {port} 的占用者失败：{e}",
                host.display_name
            ))
        }
    };
    let Some(owner) = owner else {
        return RemoteVerdict::Stopped;
    };
    let Some(pid) = owner.pid else {
        return if inst.port.is_some() {
            RemoteVerdict::Occupied {
                pid: None,
                command: owner.command,
            }
        } else {
            RemoteVerdict::Stopped
        };
    };
    if !looks_like_dsh(&owner.command, &owner.args) {
        return if inst.port.is_some() {
            RemoteVerdict::Occupied {
                pid: Some(pid),
                command: owner.command,
            }
        } else {
            RemoteVerdict::Stopped
        };
    }
    if inst.port.is_none() {
        let Some(url) = url.as_deref() else {
            return RemoteVerdict::Stopped;
        };
        let mint = match crate::remote::mint_headers(transport, &run_host, url).await {
            Ok(mint) => mint,
            Err(e) => {
                return RemoteVerdict::Unreachable(format!(
                    "在「{}」上确认实例 {} 失败（{}）",
                    host.display_name,
                    crate::applog::redact_urls(url),
                    e.label()
                ))
            }
        };
        let accepted = mint
            .cookie
            .as_deref()
            .map(|pair| crate::native::cookie_pair_matches(url, pair))
            .unwrap_or(false);
        if !accepted {
            crate::log_debug!(
                "实例 {} 在那台机器的端口 {port} 上有 DSH 样的进程，但记下的 token 没有被接受（HTTP {}）：不认领",
                inst.id,
                mint.status
            );
            return RemoteVerdict::Stopped;
        }
    }
    let started_at = match crate::remote::process_start_time(transport, &run_host, pid).await {
        Ok(Some(started_at)) => started_at,
        _ => {
            return RemoteVerdict::Unreachable(format!(
                "在「{}」上无法核对端口 {port} 的进程（pid {pid}）的启动时间",
                host.display_name
            ))
        }
    };
    if let Some(reason) = recorded_remote_owner(&records, &inst.id, pid, Some(started_at)) {
        return RemoteVerdict::OwnedElsewhere(reason);
    }
    RemoteVerdict::Running {
        pid,
        started_at: Some(started_at),
        url,
        profile,
    }
}

async fn adopt_remote_process<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    inst: &DshInstance,
    profile: &str,
    mut run: RemoteRun,
    remote_url: Option<String>,
) -> bool {
    run.remote_url = remote_url;
    if !register_remote_adoption(state, inst, profile, &run, None).await {
        return false;
    }
    finish_remote_adoption(app, state, &inst.id, profile, run).await;
    true
}

async fn register_remote_adoption(
    state: &AppState,
    inst: &DshInstance,
    profile: &str,
    run: &RemoteRun,
    replacing: Option<i32>,
) -> bool {
    let mut running = state.running.lock().await;
    let entry = RunningInstance {
        home_id: inst.home_id.clone(),
        local_pid: None,
        fixed_port: inst.port,
        kill: Arc::new(Notify::new()),
        profile: profile.to_string(),
        url: None,
        adopted: None,
        remote: Some(run.clone()),
    };
    install_remote_entry(&mut running, &inst.id, entry, replacing)
}

async fn finish_remote_adoption<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    instance_id: &str,
    profile: &str,
    run: RemoteRun,
) {
    if !remote_entry_matches(state, instance_id, &run).await {
        return;
    }
    let local_url = match run.remote_url.as_deref() {
        Some(url) => local_address_for(state, instance_id, &run.host, url).await,
        None => None,
    };
    let current = {
        let mut running = state.running.lock().await;
        let Some(entry) = running.get_mut(instance_id) else {
            return;
        };
        let Some(current) = entry
            .remote
            .as_ref()
            .filter(|current| current.same_process(&run))
        else {
            return;
        };
        if current.remote_url == run.remote_url {
            entry.url = local_url;
        }
        state.set_host_status(&current.host_id, HostStatus::reachable());
        emit_status(
            app,
            &InstanceStatus {
                id: instance_id.to_string(),
                state: InstanceState::Running,
                url: entry.url.clone(),
                remote_url: current.remote_url.clone(),
                profile: Some(profile.to_string()),
                exit_code: None,
            },
        );
        current.clone()
    };
    crate::tray::rebuild_tray_menu(app).await;
    watch_remote_process(app, instance_id, profile, current);
}

fn install_remote_entry(
    running: &mut std::collections::HashMap<String, RunningInstance>,
    instance_id: &str,
    entry: RunningInstance,
    replacing: Option<i32>,
) -> bool {
    if !can_adopt_remote_entry(running.get(instance_id), replacing)
        || entry
            .remote
            .as_ref()
            .is_some_and(|run| remote_owned_elsewhere(running, instance_id, run))
    {
        return false;
    }
    running.remove(instance_id);
    running.insert(instance_id.to_string(), entry);
    true
}

fn remote_owned_elsewhere(
    running: &std::collections::HashMap<String, RunningInstance>,
    instance_id: &str,
    run: &RemoteRun,
) -> bool {
    running.iter().any(|(id, entry)| {
        id != instance_id
            && entry.remote.as_ref().is_some_and(|other| {
                other.host.target == run.host.target
                    && other.pid == run.pid
                    && match (other.started_at, run.started_at) {
                        (Some(other), Some(mine)) => other == mine,
                        _ => true,
                    }
            })
    })
}

fn can_adopt_remote_entry(existing: Option<&RunningInstance>, replacing: Option<i32>) -> bool {
    match existing {
        None => replacing.is_none(),
        Some(entry) => match replacing {
            Some(old_pid) => entry.remote.as_ref().map(|run| run.pid) == Some(old_pid),
            None => false,
        },
    }
}

fn watch_remote_process<R: tauri::Runtime>(
    app: &AppHandle<R>,
    instance_id: &str,
    profile: &str,
    run: RemoteRun,
) {
    let app = app.clone();
    let id = instance_id.to_string();
    let profile = profile.to_string();
    tauri::async_runtime::spawn(async move {
        let mut interval = REMOTE_WATCH_INTERVAL;
        let mut reported_lost = false;
        loop {
            tokio::time::sleep(interval).await;
            let state = app.state::<AppState>();
            if !remote_entry_matches(&state, &id, &run).await {
                return;
            }
            let Some(_checking) = state.monitor_host(&run.host_id) else {
                continue;
            };
            let alive = crate::remote::alive(&*state.host_transport, &run.host, run.pid).await;
            if matches!(alive, Ok(false)) {
                if !reconcile_remote_exit(&app, &state, &id, &run).await {
                    return;
                }
                interval = REMOTE_WATCH_BACKOFF;
                reported_lost = true;
                continue;
            }
            let Ok(_commit) = lock_lifecycle(&state).await else {
                return;
            };
            let Some(snapshot) = running_snapshot(&state, &id).await else {
                return;
            };
            let Some(current) = snapshot
                .remote
                .as_ref()
                .filter(|current| current.same_process(&run))
            else {
                return;
            };
            match alive {
                Ok(_) => {
                    state.set_host_status(&run.host_id, HostStatus::reachable());
                    if reported_lost {
                        reported_lost = false;
                        emit_address_found(&app, &state, &id, current).await;
                    }
                    interval = REMOTE_WATCH_INTERVAL;
                }
                Err(e) => {
                    crate::log_warn!("实例 {id} 的远端进程暂时问不到（{}）：{e}", run.host.target);
                    reported_lost = true;
                    state.set_host_status(
                        &run.host_id,
                        HostStatus::unreachable(format!("读取远端实例状态失败：{e}")),
                    );
                    emit_status(
                        &app,
                        &InstanceStatus {
                            id: id.clone(),
                            state: InstanceState::Unreachable,
                            url: None,
                            remote_url: current.remote_url.clone(),
                            profile: Some(profile.clone()),
                            exit_code: None,
                        },
                    );
                    interval = REMOTE_WATCH_INTERVAL;
                }
            }
        }
    });
}

async fn await_remote_successor(
    state: &AppState,
    inst: &DshInstance,
    host: &Host,
    run: &RemoteRun,
) -> Result<Option<(i32, Option<u64>, Option<String>)>, String> {
    let run_host = &run.host;
    let Some(port) = inst
        .port
        .or_else(|| run.remote_url.as_deref().and_then(port_of_url))
    else {
        return Ok(None);
    };
    let transport = &*state.host_transport;
    let mut saw_dsh_without_address = false;
    for attempt in 0..REMOTE_SUCCESSOR_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(REMOTE_SUCCESSOR_INTERVAL).await;
        }
        let owner = crate::remote::port_owner(transport, run_host, port)
            .await
            .map_err(|e| {
                format!(
                    "在「{}」上查端口 {port} 的占用者失败：{e}",
                    host.display_name
                )
            })?;
        let Some(owner) = owner else { continue };
        let Some(pid) = owner.pid else {
            return Err(format!(
                "「{}」上端口 {port} 被占用，但读不到占用者的 pid",
                host.display_name
            ));
        };
        if pid == run.pid || !looks_like_dsh(&owner.command, &owner.args) {
            continue;
        }
        let started_at = crate::remote::process_start_time(transport, run_host, pid)
            .await
            .map_err(|e| {
                format!(
                    "无法读取「{}」上 pid {pid} 的启动时间：{e}",
                    run_host.target
                )
            })?;
        let Some(started_at) = started_at else {
            continue;
        };
        let records = read_remote_records(state, run_host, &run.data_dir).await?;
        if recorded_remote_owner(&records, &inst.id, pid, Some(started_at)).is_some() {
            return Ok(None);
        }
        let successor = RemoteRun::of(
            host,
            run_host.clone(),
            run.data_dir.clone(),
            &inst.id,
            pid,
            Some(started_at),
        );
        let found = find_remote_address(state, &successor).await;
        if found.is_some() || inst.port.is_some() {
            return Ok(Some((pid, Some(started_at), found)));
        }
        saw_dsh_without_address = true;
    }
    if saw_dsh_without_address {
        Err(format!(
            "「{}」上端口 {port} 有 DSH 进程，但没能确认它的启动地址",
            host.display_name
        ))
    } else {
        Ok(None)
    }
}

async fn stop_remote_replacements(
    state: &AppState,
    instance_id: &str,
    run: &RemoteRun,
    fixed_port: Option<u16>,
) -> Result<Vec<i32>, RemoteStopCheckError> {
    let run_host = &run.host;
    let Some(port) = fixed_port.or_else(|| run.remote_url.as_deref().and_then(port_of_url)) else {
        return Ok(Vec::new());
    };
    let transport = &*state.host_transport;
    let mut stopped = Vec::new();
    for _ in 0..REMOTE_STOP_REPLACEMENT_ROUNDS {
        let owner = crate::remote::port_owner(transport, run_host, port)
            .await
            .map_err(|e| {
                let reason = format!("在「{}」上查端口 {port} 的占用者失败：{e}", run_host.target);
                remote_stop_check_error(e, reason)
            })?;
        let Some(owner) = owner else { break };
        let Some(pid) = owner.pid else {
            return Err(RemoteStopCheckError::Unconfirmed(format!(
                "「{}」上端口 {port} 有监听进程，无法核对它的身份",
                run_host.target
            )));
        };
        if pid == run.pid || stopped.contains(&pid) || !looks_like_dsh(&owner.command, &owner.args)
        {
            break;
        }
        let started_at = crate::remote::process_start_time(transport, run_host, pid)
            .await
            .map_err(|e| {
                let reason = format!(
                    "在「{}」上无法读取 pid {pid} 的启动时间：{e}",
                    run_host.target
                );
                remote_stop_check_error(e, reason)
            })?;
        let Some(started_at) = started_at else {
            return Err(RemoteStopCheckError::Unconfirmed(format!(
                "「{}」上端口 {port} 现在是 pid {pid}，但读不到进程启动时间。请在那台机器上核对后自行停止：ssh {} 'kill -TERM -- -{pid}'",
                run_host.target, run.host.target
            )));
        };
        let replacement = RemoteRun {
            pid,
            started_at: Some(started_at),
            ..run.clone()
        };
        {
            let running = state.running.lock().await;
            if remote_owned_elsewhere(&running, instance_id, &replacement) {
                break;
            }
        }
        let records = read_remote_records(state, run_host, &run.data_dir)
            .await
            .map_err(RemoteStopCheckError::Unreachable)?;
        if recorded_remote_owner(&records, instance_id, pid, Some(started_at)).is_some() {
            break;
        }
        match stop_remote_run(state, &replacement).await {
            RemoteStop::Stopped => {
                crate::log_info!(
                    "实例 {instance_id} 停止期间 DSH 重启出的进程（pid {pid}）也停掉了"
                );
                stopped.push(pid);
            }
            RemoteStop::Unreachable(reason) => {
                return Err(RemoteStopCheckError::Unreachable(reason))
            }
            RemoteStop::NotSignalled(reason)
            | RemoteStop::StillRunning(reason)
            | RemoteStop::Reused(reason) => return Err(RemoteStopCheckError::Unconfirmed(reason)),
        }
    }
    Ok(stopped)
}

async fn reconcile_remote_exit<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    expected: &RemoteRun,
) -> bool {
    let Ok(Some((inst, host))) = current_instance(state, id) else {
        return false;
    };
    let Some(snapshot) = running_snapshot(state, id).await else {
        return false;
    };
    let Some(gone) = snapshot
        .remote
        .as_ref()
        .filter(|run| run.same_process(expected))
    else {
        return false;
    };
    let mut launch_binding = inst.clone();
    launch_binding.port = snapshot.fixed_port;
    let probe = await_remote_successor(state, &launch_binding, &host, gone).await;

    let Ok(commit) = lock_lifecycle(state).await else {
        return false;
    };
    let Some(current) = running_snapshot(state, id).await else {
        return false;
    };
    if !Arc::ptr_eq(&current.kill, &snapshot.kill) {
        return false;
    }
    if !same_remote_binding(state, &inst, &host)
        || current
            .remote
            .as_ref()
            .and_then(|run| run.remote_url.as_deref())
            != gone.remote_url.as_deref()
    {
        return true;
    }
    let profile = &snapshot.profile;
    match probe {
        Ok(Some((pid, started_at, remote_url))) => {
            let run = RemoteRun {
                pid,
                started_at,
                remote_url,
                ..gone.clone()
            };
            if register_remote_adoption(state, &launch_binding, profile, &run, Some(gone.pid)).await
            {
                drop(commit);
                if let Err(e) = remember_observed_remote_run(
                    state,
                    id,
                    profile,
                    &run,
                    run.remote_url.as_deref(),
                    gone,
                )
                .await
                {
                    crate::log_warn!("实例 {id} 的远端运行记录没写上（{e}）");
                }
                let discover_address = run.remote_url.is_none();
                finish_remote_adoption(app, state, id, profile, run.clone()).await;
                if discover_address {
                    repair_remote_address_and_emit(app, state, id, profile, &run).await;
                }
                return false;
            }
        }
        Ok(None) => {}
        Err(reason) => {
            state.set_host_status(&host.id, HostStatus::unreachable(reason));
            emit_status(
                app,
                &InstanceStatus {
                    id: id.to_string(),
                    state: InstanceState::Unreachable,
                    url: None,
                    remote_url: gone.remote_url.clone(),
                    profile: Some(profile.clone()),
                    exit_code: None,
                },
            );
            return true;
        }
    };

    let removed = state
        .running
        .lock()
        .await
        .remove(id)
        .and_then(|entry| entry.remote);
    forget_url(&state.data_dir, id);
    crate::log_info!(
        "实例 {id} 在「{}」上已退出（pid {}）",
        gone.host.target,
        gone.pid
    );
    emit_status(
        app,
        &InstanceStatus {
            id: id.to_string(),
            state: InstanceState::Exited,
            url: None,
            remote_url: None,
            profile: Some(profile.clone()),
            exit_code: None,
        },
    );
    drop(commit);
    crate::tray::rebuild_tray_menu(app).await;
    if let Some(run) = removed {
        clean_retired_remote_run(state, id, &run).await;
    }
    false
}

fn same_remote_binding(state: &AppState, before: &DshInstance, host: &Host) -> bool {
    current_instance(state, &before.id)
        .ok()
        .flatten()
        .is_some_and(|(inst, current_host)| {
            inst.host_id == before.host_id
                && inst.home_id == before.home_id
                && inst.version_id == before.version_id
                && inst.port == before.port
                && inst.last_profile == before.last_profile
                && inst.default_profile == before.default_profile
                && remote_parts(host, &state.data_dir).ok()
                    == remote_parts(&current_host, &state.data_dir).ok()
        })
}

async fn remote_entry_matches(state: &AppState, instance_id: &str, expected: &RemoteRun) -> bool {
    state
        .running
        .lock()
        .await
        .get(instance_id)
        .and_then(|entry| entry.remote.as_ref())
        .map(|run| run.same_process(expected))
        .unwrap_or(false)
}

pub(crate) async fn settle_remote_instance<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    inst: &DshInstance,
    host: &Host,
) -> InstanceState {
    let Ok(observe) = lock_lifecycle(state).await else {
        return InstanceState::Starting;
    };
    let Some((inst, host)) = current_instance(state, &inst.id)
        .ok()
        .flatten()
        .filter(|(_, current_host)| !current_host.builtin && current_host.id == host.id)
    else {
        return InstanceState::Stopped;
    };
    {
        let running = state.running.lock().await;
        if let Some(entry) = running.get(&inst.id) {
            if let Some(run) = entry.remote.as_ref().filter(|run| run.remote_url.is_none()) {
                let run = run.clone();
                let profile = entry.profile.clone();
                drop(running);
                drop(observe);
                repair_remote_address_and_emit(app, state, &inst.id, &profile, &run).await;
                return InstanceState::Running;
            }
            let status = running_instance_status(state, &inst.id, entry);
            emit_status(app, &status);
            return status.state;
        }
    }

    let observation = state.lifecycle.observe(&inst.id);
    drop(observe);
    let verdict = check_remote_instance(state, &inst, &host).await;
    let Ok(commit) = lock_lifecycle(state).await else {
        return InstanceState::Starting;
    };
    if state.running.lock().await.contains_key(&inst.id) {
        return InstanceState::Running;
    }
    if !state.lifecycle.still_observing(&inst.id, &observation)
        || !same_remote_binding(state, &inst, &host)
    {
        return InstanceState::Starting;
    }
    finish_remote_scan(state, &host.id);
    let (run_host, data_dir) = match remote_parts(&host, &state.data_dir) {
        Ok(parts) => parts,
        Err(reason) => return report_unreachable(app, state, &inst, &host, reason),
    };
    match verdict {
        RemoteVerdict::Running {
            pid,
            started_at,
            url,
            profile,
        } => {
            state.set_host_status(&host.id, HostStatus::reachable());
            let mut run = RemoteRun::of(&host, run_host, data_dir, &inst.id, pid, started_at);
            run.remote_url = url.clone();
            let adopted = register_remote_adoption(state, &inst, &profile, &run, None).await;
            if !adopted {
                let status = InstanceStatus {
                    id: inst.id.clone(),
                    state: InstanceState::Stopped,
                    url: None,
                    remote_url: None,
                    profile: profile_hint(&inst),
                    exit_code: None,
                };
                emit_status(app, &status);
                return status.state;
            }
            drop(commit);
            finish_remote_adoption(app, state, &inst.id, &profile, run.clone()).await;
            if url.is_none() {
                repair_remote_address_and_emit(app, state, &inst.id, &profile, &run).await;
            }
            InstanceState::Running
        }
        RemoteVerdict::Stopped
        | RemoteVerdict::Occupied { .. }
        | RemoteVerdict::OwnedElsewhere(_) => {
            state.set_host_status(&host.id, HostStatus::reachable());
            emit_status(
                app,
                &InstanceStatus {
                    id: inst.id.clone(),
                    state: InstanceState::Stopped,
                    url: None,
                    remote_url: None,
                    profile: inst
                        .last_profile
                        .clone()
                        .or_else(|| inst.default_profile.clone()),
                    exit_code: None,
                },
            );
            InstanceState::Stopped
        }
        RemoteVerdict::Unreachable(reason) => report_unreachable(app, state, &inst, &host, reason),
    }
}

fn report_unreachable<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    inst: &DshInstance,
    host: &Host,
    reason: String,
) -> InstanceState {
    state.set_host_status(&host.id, HostStatus::unreachable(reason));
    emit_status(
        app,
        &InstanceStatus {
            id: inst.id.clone(),
            state: InstanceState::Unreachable,
            url: None,
            remote_url: None,
            profile: profile_hint(inst),
            exit_code: None,
        },
    );
    InstanceState::Unreachable
}

pub fn begin_remote_scan(state: &AppState) {
    let ids: Vec<String> = {
        let cfg = state.config.lock().unwrap();
        cfg.hosts
            .iter()
            .filter(|host| !host.builtin)
            .map(|host| host.id.clone())
            .collect()
    };
    let mut pending = state.remote_scan.lock().unwrap();
    pending.clear();
    pending.extend(ids);
}

fn finish_remote_scan(state: &AppState, host_id: &str) {
    state.remote_scan.lock().unwrap().remove(host_id);
}

const REMOTE_RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

static REMOTE_SCAN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn adopt_surviving_remote_instances<R: tauri::Runtime>(app: &AppHandle<R>) {
    scan_remote_instances(app).await;
}

pub async fn watch_remote_instances<R: tauri::Runtime>(app: &AppHandle<R>) {
    loop {
        tokio::time::sleep(REMOTE_RECONCILE_INTERVAL).await;
        scan_remote_instances(app).await;
    }
}

async fn scan_remote_instances<R: tauri::Runtime>(app: &AppHandle<R>) {
    let _scan = REMOTE_SCAN_LOCK.lock().await;
    let state = app.state::<AppState>();
    let hosts = {
        let cfg = state.config.lock().unwrap();
        cfg.hosts.clone()
    };
    let mut tasks = Vec::new();
    for host in hosts.into_iter().filter(|host| !host.builtin) {
        let app = app.clone();
        tasks.push(tauri::async_runtime::spawn(async move {
            scan_remote_host(&app, &host.id).await;
        }));
    }
    for task in tasks {
        let _ = task.await;
    }
}

pub(crate) async fn scan_remote_host<R: tauri::Runtime>(app: &AppHandle<R>, id: &str) {
    let state = app.state::<AppState>();
    let Some(_checking) = state.monitor_host(id) else {
        finish_remote_scan(&state, id);
        return;
    };
    let (host, instances) = {
        let cfg = state.config.lock().unwrap();
        let Ok(host) = crate::config::resolve_host(&cfg, Some(id)) else {
            return;
        };
        (
            host.clone(),
            cfg.instances
                .iter()
                .filter(|inst| inst.host_id == id)
                .cloned()
                .collect::<Vec<_>>(),
        )
    };
    for inst in &instances {
        if state
            .running
            .lock()
            .await
            .get(&inst.id)
            .is_some_and(|entry| {
                entry
                    .remote
                    .as_ref()
                    .is_none_or(|run| run.remote_url.is_none())
            })
        {
            continue;
        }
        if settle_remote_instance(app, &state, inst, &host).await == InstanceState::Unreachable {
            break;
        }
    }
    finish_remote_scan(&state, id);
}

pub fn npm() -> &'static str {
    "npm"
}

pub fn node() -> &'static str {
    "node"
}

pub fn hide_console(cmd: &mut Command) -> &mut Command {
    cmd
}

pub use crate::launch::instance_env as build_env;
use crate::launch::{version_bin, version_bin_ready};
use crate::remote::StopOutcome;

fn is_web_profile(home_path: &Path, profile: &str) -> Result<bool, String> {
    let pkg = crate::profile::profile_dir(home_path, profile)?.join("package.json");
    match std::fs::read_to_string(pkg) {
        Ok(raw) => Ok(is_web_profile_from_manifest(profile, Some(&raw))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(is_web_profile_from_manifest(profile, None))
        }
        Err(e) => Err(format!("无法读取 Profile {profile} 的清单：{e}")),
    }
}

fn local_web_port(
    home_path: Option<&Path>,
    profile: &str,
    fixed_port: Option<u16>,
) -> Result<Option<u16>, String> {
    let is_web = match home_path {
        Some(path) => is_web_profile(path, profile)?,
        None => is_web_profile_from_manifest(profile, None),
    };
    Ok(is_web.then(|| fixed_port.unwrap_or(0)))
}

pub async fn start_instance_process<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    instance_id: &str,
    profile: &str,
) -> Result<(), String> {
    let _lifecycle = lock_lifecycle(state).await?;
    start_instance_locked(app, state, instance_id, profile).await
}

async fn start_instance_locked<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    instance_id: &str,
    profile: &str,
) -> Result<(), String> {
    state.lifecycle.invalidate_observation(instance_id);
    if state.running.lock().await.contains_key(instance_id) {
        return Err("实例已在运行".to_string());
    }
    let cfg = state.config.lock().unwrap().clone();
    let inst = cfg
        .instances
        .iter()
        .find(|i| i.id == instance_id)
        .cloned()
        .ok_or_else(|| "实例不存在".to_string())?;
    let version = cfg
        .versions
        .iter()
        .find(|v| v.id == inst.version_id)
        .ok_or_else(|| "实例引用的 DSH 版本未安装".to_string())?;

    let host = crate::config::resolve_host(&cfg, Some(&inst.host_id))?.clone();
    if host.builtin {
        start_local_instance(app, state, &cfg, &inst, version, profile).await?;
    } else {
        start_remote_instance(app, state, &cfg, &host, &inst, version, profile).await?;
    }
    let actual_profile = state
        .running
        .lock()
        .await
        .get(instance_id)
        .map(|entry| entry.profile.clone())
        .unwrap_or_else(|| profile.to_string());
    crate::commands::commit_config(state, |cfg| {
        if let Some(instance) = cfg
            .instances
            .iter_mut()
            .find(|instance| instance.id == instance_id)
        {
            instance.last_profile = Some(actual_profile);
        }
        Ok(())
    })
}

async fn start_local_instance<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    cfg: &crate::config::Config,
    inst: &DshInstance,
    version: &DshVersion,
    profile: &str,
) -> Result<(), String> {
    let instance_id = &inst.id;
    let bin = version_bin(&version.dir);
    if !version_bin_ready(&version.dir) {
        return Err(format!(
            "版本 {} 安装不完整（缺少 {}），请重新安装",
            version.version,
            bin.display()
        ));
    }

    let home_path = cfg
        .homes
        .iter()
        .find(|h| h.id == inst.home_id)
        .map(|h| h.path.clone());
    let web_port = local_web_port(home_path.as_deref(), profile, inst.port)?;
    let pinned_port = inst
        .port
        .filter(|_| web_port.is_some())
        .map(|port| local_web_address(home_path.as_deref(), profile, port))
        .transpose()?;
    if let Some(address) = pinned_port {
        let port = address.port();
        check_fixed_port(state, instance_id, None, port).await?;
        match local_port_state(address) {
            LocalPortState::Available => {}
            LocalPortState::Occupied => {
                return adopt_occupied_local_port(app, state, inst, profile, address).await
            }
            LocalPortState::Unknown(error) => {
                return Err(format!("无法确认端口状态（{address}）：{error}"))
            }
        }
    }

    if let (Some(path), Some(port)) = (home_path.as_deref(), web_port) {
        if let Err(error) = crate::profile::assert_profile_lan_bind_port(path, profile, port) {
            if let Some(address) = pinned_port {
                return Err(format!("无法确认端口状态（{address}）：{error}"));
            }
            crate::log_warn!("实例 {instance_id} 启动前同步 Profile 端口失败：{error}");
        }
    }

    if let Some(hp) = home_path.as_deref() {
        let launcher_store = crate::toolchain::store_dir(&state.data_dir);
        match crate::profile::profile_dir(hp, profile) {
            Ok(dir) => {
                let store = crate::plugins::profile_store_target(&dir, &launcher_store);
                if let Err(e) = crate::plugins::ensure_profile_store_pin(&dir, &store) {
                    crate::log_warn!("固定 profile pnpm store 失败（{}）: {e}", dir.display());
                }
                if let Err(e) = crate::plugins::ensure_profile_npmrc(&dir) {
                    crate::log_warn!("固定 profile peer 策略失败（{}）: {e}", dir.display());
                }
            }
            Err(e) => crate::log_warn!("解析 profile 目录失败，跳过 store 固定: {e}"),
        }
    }

    let node = crate::runtime::node_for_spawn_checked(state).await?;

    let mut cmd = crate::launch::instance_command(&node, &version.dir, profile, web_port)?;

    let env = build_env(cfg, instance_id)?;
    for (k, v) in env {
        cmd.env(k, v);
    }

    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    let log_file = Mutex::new(open_local_log(&state.data_dir, instance_id)?);

    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("启动进程失败: {e}"))?;
    let local_pid = child.id().map(|pid| pid as i32);
    let launched = local_pid
        .and_then(|pid| local_start_time(pid).map(|started| LocalLaunchProcess { pid, started }));
    crate::log_info!("实例 {instance_id} 进程已拉起（profile: {profile}）");

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let kill_switch = Arc::new(Notify::new());

    emit_status(
        app,
        &InstanceStatus {
            id: instance_id.to_string(),
            state: InstanceState::Starting,
            url: None,
            remote_url: None,
            profile: Some(profile.to_string()),
            exit_code: None,
        },
    );

    if let Err(e) = register_running(
        app,
        state,
        instance_id,
        RunningInstance {
            home_id: inst.home_id.clone(),
            local_pid,
            fixed_port: pinned_port.map(|address| address.port()),
            kill: kill_switch.clone(),
            profile: profile.to_string(),
            url: None,
            adopted: None,
            remote: None,
        },
    )
    .await
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
        emit_status(
            app,
            &InstanceStatus {
                id: instance_id.to_string(),
                state: InstanceState::Stopped,
                url: None,
                remote_url: None,
                profile: Some(profile.to_string()),
                exit_code: None,
            },
        );
        return Err(e);
    }

    {
        let waiter_app = app.clone();
        let waiter_id = instance_id.to_string();
        let waiter_profile = profile.to_string();
        let waiter_kill = kill_switch;
        let waiter_instance = inst.clone();
        tauri::async_runtime::spawn(async move {
            let state = waiter_app.state::<AppState>();
            let output = read_local_launch_output(
                &waiter_app,
                &state,
                &waiter_id,
                &waiter_kill,
                &waiter_profile,
                &log_file,
                stdout,
                stderr,
                pinned_port,
                launched,
            );
            tokio::pin!(output);
            let mut output_complete = false;
            let (code, stopped, conflict) = loop {
                tokio::select! {
                    biased;
                    _ = waiter_kill.notified() => {
                        let _ = child.start_kill();
                        break (child.wait().await.ok().and_then(|s| s.code()), true, None);
                    },
                    conflict = &mut output, if !output_complete => {
                        output_complete = true;
                        if conflict.is_some() {
                            let _ = child.start_kill();
                            break (child.wait().await.ok().and_then(|s| s.code()), false, conflict);
                        }
                    },
                    status = child.wait() => break (status.ok().and_then(|s| s.code()), false, None),
                }
            };
            let drained_conflict = if output_complete {
                None
            } else {
                tokio::time::timeout(std::time::Duration::from_millis(250), &mut output)
                    .await
                    .ok()
                    .flatten()
            };
            let conflict = conflict.or(drained_conflict).filter(|_| !stopped);
            if let Some(address) = conflict {
                let owner = conflicting_local_owner(address).await;
                let message = format!(
                    "DSH 监听失败。{}",
                    local_port_occupied(address, owner.as_ref())
                );
                report_local_port(&waiter_app, &state, &waiter_id, &message).await;
            }
            let successor_port = pinned_port.filter(|_| !stopped && conflict.is_none());
            let observation = unregister_local_entry(
                &waiter_app,
                &state,
                &waiter_id,
                &waiter_kill,
                InstanceStatus {
                    id: waiter_id.clone(),
                    state: if stopped {
                        InstanceState::Stopped
                    } else {
                        InstanceState::Exited
                    },
                    url: None,
                    remote_url: None,
                    profile: Some(waiter_profile.clone()),
                    exit_code: code,
                },
                successor_port.is_some(),
            )
            .await;
            if stopped {
                crate::log_info!("实例 {waiter_id} 已停止（exit code: {code:?}）");
            } else {
                crate::log_warn!("实例 {waiter_id} 意外退出（exit code: {code:?}）");
                if let (Some(address), Some(observation)) = (successor_port, observation) {
                    recover_local_successor(
                        &waiter_app,
                        &state,
                        &waiter_instance,
                        &waiter_profile,
                        address.port(),
                        observation,
                    )
                    .await;
                }
            }
        });
    }

    Ok(())
}

fn local_web_address(home: Option<&Path>, profile: &str, port: u16) -> Result<SocketAddr, String> {
    let address = match home {
        Some(path) => crate::profile::web_listen_ip(path, profile)
            .map_err(|error| format!("无法确认端口状态（端口 {port}）：{error}"))?,
        None => IpAddr::from([127, 0, 0, 1]),
    };
    Ok(SocketAddr::new(address, port))
}

#[allow(clippy::too_many_arguments)]
async fn read_local_launch_output<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    kill: &Arc<Notify>,
    profile: &str,
    log: &Mutex<std::fs::File>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    address: Option<SocketAddr>,
    launched: Option<LocalLaunchProcess>,
) -> Option<SocketAddr> {
    let mut stdout = stdout.map(|pipe| BufReader::new(pipe).lines());
    let mut stderr = stderr.map(|pipe| BufReader::new(pipe).lines());
    let mut ready = false;
    while stdout.is_some() || stderr.is_some() {
        let (is_stdout, line) = tokio::select! {
            line = async { stdout.as_mut().unwrap().next_line().await }, if stdout.is_some() => (true, line),
            line = async { stderr.as_mut().unwrap().next_line().await }, if stderr.is_some() => (false, line),
        };
        let Ok(Some(line)) = line else {
            if is_stdout {
                stdout = None;
            } else {
                stderr = None;
            }
            continue;
        };
        log_line(log, &line).await;
        if let Some(address) =
            address.filter(|address| !ready && local_listen_conflict(&line, *address))
        {
            return Some(address);
        }
        if let (true, Some(launched), Some(url)) = (is_stdout, launched, url_re().captures(&line)) {
            if let Some(url) = verified_local_ready_url(&url[1], address, launched).await {
                if !publish_local_ready(app, state, id, kill, profile, url).await {
                    return None;
                }
                ready = true;
            }
        }
    }
    None
}

async fn verified_local_ready_url(
    raw: &str,
    expected: Option<SocketAddr>,
    launched: LocalLaunchProcess,
) -> Option<String> {
    let candidate = LocalWebUrl::resolve(raw).await?;
    let port = candidate.url.port_or_known_default()?;
    if expected.is_some_and(|address| address.port() != port) {
        return None;
    }
    let listeners = local_listeners(port).await?;
    if let Some(address) = expected {
        let owners = endpoint_pids(&listeners, address);
        if owners.is_empty() || owners.into_iter().any(|pid| !launched.includes(pid)) {
            return None;
        }
    }
    candidate.verified_addresses(&listeners, |pid| launched.includes(pid))?;
    Some(candidate.url.to_string())
}

fn local_listen_conflict(line: &str, address: SocketAddr) -> bool {
    line.split_once("listen EADDRINUSE: address already in use ")
        .and_then(|(_, tail)| tail.split_whitespace().next())
        .is_some_and(|reported| {
            reported.parse::<SocketAddr>().ok() == Some(address)
                || reported == format!("{}:{}", address.ip(), address.port())
        })
}

async fn report_local_port<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    instance_id: &str,
    message: &str,
) {
    if let Ok(log) = open_local_log(&state.data_dir, instance_id) {
        log_line(&Mutex::new(log), message).await;
    }
    crate::log_warn!("实例 {instance_id}：{message}");
    if app
        .try_state::<crate::window_actions::WindowActions>()
        .is_some()
    {
        crate::window_actions::enqueue(
            app,
            crate::window_actions::WindowAction::LocalInstancePort {
                instance_id: instance_id.to_string(),
                message: message.to_string(),
            },
        );
    }
}

fn open_local_log(data_dir: &Path, instance_id: &str) -> Result<std::fs::File, String> {
    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir).map_err(|error| format!("创建实例日志失败: {error}"))?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join(format!("{instance_id}.log")))
        .map_err(|error| format!("创建实例日志失败: {error}"))
}

struct RunningSnapshot {
    kill: Arc<Notify>,
    adopted: Option<Adopted>,
    remote: Option<RemoteRun>,
    profile: String,
    fixed_port: Option<u16>,
    url: Option<String>,
}

async fn running_snapshot(state: &AppState, id: &str) -> Option<RunningSnapshot> {
    state
        .running
        .lock()
        .await
        .get(id)
        .map(|entry| RunningSnapshot {
            kill: entry.kill.clone(),
            adopted: entry.adopted.clone(),
            remote: entry.remote.clone(),
            profile: entry.profile.clone(),
            fixed_port: entry.fixed_port,
            url: entry.url.clone(),
        })
}

fn current_instance(state: &AppState, id: &str) -> Result<Option<(DshInstance, Host)>, String> {
    let cfg = state.config.lock().unwrap();
    let Some(inst) = cfg.instances.iter().find(|inst| inst.id == id) else {
        return Ok(None);
    };
    let host = crate::config::resolve_host(&cfg, Some(&inst.host_id))?;
    Ok(Some((inst.clone(), host.clone())))
}

pub async fn stop_instance_process<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    instance_id: &str,
) -> Result<(), String> {
    let _lifecycle = lock_lifecycle(state).await?;
    stop_instance_locked(app, state, instance_id).await
}

pub(crate) async fn stop_instance_for_removal<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    host_id: &str,
    instance_id: &str,
) -> Result<(), String> {
    let (inst, host) = current_instance(state, instance_id)?.ok_or("实例不存在")?;
    if host.id != host_id {
        return Err("实例不属于该主机".to_string());
    }
    let local_port = if host.builtin {
        running_snapshot(state, instance_id)
            .await
            .and_then(|entry| {
                entry
                    .fixed_port
                    .or_else(|| entry.url.as_deref().and_then(port_of_url))
                    .or_else(|| local_stop_port(state, &inst))
            })
    } else {
        None
    };
    stop_instance_locked(app, state, instance_id).await?;
    if let Some(port) = local_port {
        confirm_local_port_stopped(port).await?;
    }
    Ok(())
}

fn local_stop_port(state: &AppState, inst: &DshInstance) -> Option<u16> {
    inst.port.or_else(|| {
        recall_url(&state.data_dir, &inst.id)
            .as_deref()
            .and_then(port_of_url)
    })
}

async fn confirm_local_port_stopped(port: u16) -> Result<(), String> {
    let reason = || format!("无法确认本机端口 {port} 上的实例已停止，请先核对端口占用");
    if let Some(owner) = probe_port_owner(port).await {
        if looks_like_dsh(&owner.command, &owner.args)
            || (owner.command.is_empty() && owner.args.is_empty())
        {
            return Err(reason());
        }
    } else if std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
        return Err(reason());
    }
    Ok(())
}

#[derive(Debug)]
enum RemoteStopCheckError {
    Unreachable(String),
    Unconfirmed(String),
}

fn remote_stop_check_error(error: crate::ssh::HostError, reason: String) -> RemoteStopCheckError {
    if error.kind == crate::ssh::HostErrorKind::RemoteCommand {
        RemoteStopCheckError::Unconfirmed(reason)
    } else {
        RemoteStopCheckError::Unreachable(reason)
    }
}

async fn remote_stop_candidate(
    state: &AppState,
    inst: &DshInstance,
    host: &Host,
) -> Result<Option<(RemoteRun, String)>, RemoteStopCheckError> {
    match check_remote_instance_for(state, inst, host, true).await {
        RemoteVerdict::Running {
            pid,
            started_at,
            url,
            profile,
        } => {
            let (run_host, data_dir) =
                remote_parts(host, &state.data_dir).map_err(RemoteStopCheckError::Unreachable)?;
            let mut run = RemoteRun::of(host, run_host, data_dir, &inst.id, pid, started_at);
            run.remote_url = url;
            let running = state.running.lock().await;
            if remote_owned_elsewhere(&running, &inst.id, &run) {
                return Err(RemoteStopCheckError::Unconfirmed(format!(
                    "「{}」上的进程由另一个实例管理，请先核对实例端口",
                    host.display_name
                )));
            }
            Ok(Some((run, profile)))
        }
        RemoteVerdict::Occupied { pid: None, .. } => {
            Err(RemoteStopCheckError::Unconfirmed(format!(
                "「{}」上的端口 {} 被占用，无法确认所属实例",
                host.display_name,
                inst.port.unwrap_or(0)
            )))
        }
        RemoteVerdict::Stopped | RemoteVerdict::Occupied { .. } => Ok(None),
        RemoteVerdict::OwnedElsewhere(reason) => Err(RemoteStopCheckError::Unconfirmed(reason)),
        RemoteVerdict::Unreachable(reason) => Err(RemoteStopCheckError::Unreachable(reason)),
    }
}

async fn stop_instance_locked<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    instance_id: &str,
) -> Result<(), String> {
    state.lifecycle.invalidate_observation(instance_id);
    let entry = running_snapshot(state, instance_id).await;
    let Some(RunningSnapshot {
        kill,
        adopted,
        remote,
        profile,
        fixed_port,
        ..
    }) = entry
    else {
        if let Some((inst, host)) = current_instance(state, instance_id)? {
            if host.builtin {
                if let Some(port) = local_stop_port(state, &inst) {
                    confirm_local_port_stopped(port).await?;
                }
            } else {
                let candidate = match remote_stop_candidate(state, &inst, &host).await {
                    Ok(candidate) => candidate,
                    Err(RemoteStopCheckError::Unreachable(reason)) => {
                        finish_remote_scan(state, &host.id);
                        report_unreachable(app, state, &inst, &host, reason.clone());
                        return Err(reason);
                    }
                    Err(RemoteStopCheckError::Unconfirmed(reason)) => {
                        state.set_host_status(&host.id, HostStatus::reachable());
                        return Err(reason);
                    }
                };
                if let Some((run, profile)) = candidate {
                    return stop_remote_instance_locked(
                        app,
                        state,
                        instance_id,
                        &run,
                        profile,
                        inst.port,
                        false,
                    )
                    .await;
                }
                state.set_host_status(&host.id, HostStatus::reachable());
                finish_remote_scan(state, &host.id);
            }
        }
        emit_status(
            app,
            &InstanceStatus {
                id: instance_id.to_string(),
                state: InstanceState::Stopped,
                url: None,
                remote_url: None,
                profile: None,
                exit_code: None,
            },
        );
        return Ok(());
    };
    if let Some(run) = remote {
        return stop_remote_instance_locked(
            app,
            state,
            instance_id,
            &run,
            profile,
            fixed_port,
            true,
        )
        .await;
    }
    let status = InstanceStatus {
        id: instance_id.to_string(),
        state: InstanceState::Stopped,
        url: None,
        remote_url: None,
        profile: Some(profile),
        exit_code: None,
    };
    if let Some(adopted) = adopted {
        let Some(started_at) = signal_local_adoption(state, instance_id, adopted.pid)? else {
            let _ = unregister_local_entry(app, state, instance_id, &kill, status, false).await;
            return Ok(());
        };
        for _ in 0..100 {
            if local_process_gone(adopted.pid, started_at) {
                let _ = unregister_local_entry(app, state, instance_id, &kill, status, false).await;
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        return Err("停止实例超时（外部进程未响应终止信号）".to_string());
    }
    kill.notify_one();
    for _ in 0..100 {
        if !state.running.lock().await.contains_key(instance_id) {
            state.lifecycle.invalidate_observation(instance_id);
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Err("停止实例超时（进程未响应终止信号）".to_string())
}

async fn stop_remote_instance_locked<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    instance_id: &str,
    run: &RemoteRun,
    profile: String,
    fixed_port: Option<u16>,
    tracked: bool,
) -> Result<(), String> {
    if tracked {
        let records = match read_remote_records(state, &run.host, &run.data_dir).await {
            Ok(records) => records,
            Err(reason) => {
                return report_remote_stop_unreachable(
                    app,
                    state,
                    instance_id,
                    run,
                    profile,
                    reason,
                );
            }
        };
        if let Some(reason) = recorded_remote_owner(&records, instance_id, run.pid, run.started_at)
        {
            state.set_host_status(&run.host_id, HostStatus::reachable());
            return Err(reason);
        }
    }
    match stop_remote_run(state, run).await {
        RemoteStop::Stopped => {}
        RemoteStop::Reused(reason) => {
            crate::log_warn!("实例 {instance_id} 原进程已退出：{reason}");
        }
        RemoteStop::Unreachable(reason) => {
            return report_remote_stop_unreachable(app, state, instance_id, run, profile, reason);
        }
        RemoteStop::NotSignalled(reason) | RemoteStop::StillRunning(reason) => {
            state.set_host_status(&run.host_id, HostStatus::reachable());
            return Err(reason);
        }
    }
    let mut pids = vec![run.pid];
    match stop_remote_replacements(state, instance_id, run, fixed_port).await {
        Ok(replacements) => pids.extend(replacements),
        Err(RemoteStopCheckError::Unreachable(reason)) => {
            return report_remote_stop_unreachable(app, state, instance_id, run, profile, reason);
        }
        Err(RemoteStopCheckError::Unconfirmed(reason)) => {
            state.set_host_status(&run.host_id, HostStatus::reachable());
            return Err(reason);
        }
    }
    let status = InstanceStatus {
        id: instance_id.to_string(),
        state: InstanceState::Stopped,
        url: None,
        remote_url: None,
        profile: Some(profile),
        exit_code: None,
    };
    if tracked {
        if !unregister_remote_entry(app, state, instance_id, &pids, status).await
            && state.running.lock().await.contains_key(instance_id)
        {
            return Err(format!(
                "实例「{instance_id}」在停止过程中被 DSH 重启了，新的进程仍在运行；请再点一次「停止」"
            ));
        }
    } else {
        forget_remote_run(state, instance_id, run).await?;
        emit_status(app, &status);
    }
    state.set_host_status(&run.host_id, HostStatus::reachable());
    finish_remote_scan(state, &run.host_id);
    Ok(())
}

fn report_remote_stop_unreachable<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    instance_id: &str,
    run: &RemoteRun,
    profile: String,
    reason: String,
) -> Result<(), String> {
    state.set_host_status(&run.host_id, HostStatus::unreachable(reason.clone()));
    emit_status(
        app,
        &InstanceStatus {
            id: instance_id.to_string(),
            state: InstanceState::Unreachable,
            url: None,
            remote_url: run.remote_url.clone(),
            profile: Some(profile),
            exit_code: None,
        },
    );
    Err(reason)
}

pub(crate) async fn kill_all(state: &AppState) {
    let _lifecycle = state.lifecycle.gate.lock().await;
    let adopted: Vec<(i32, u64)> = {
        let running = state.running.lock().await;
        running
            .iter()
            .filter(|(_, entry)| entry.remote.is_none())
            .filter_map(|(id, entry)| {
                if let Some(adopted) = &entry.adopted {
                    match signal_local_adoption(state, id, adopted.pid) {
                        Ok(started_at) => started_at.map(|started_at| (adopted.pid, started_at)),
                        Err(reason) => {
                            crate::log_warn!("退出时无法停止实例 {id}：{reason}");
                            None
                        }
                    }
                } else {
                    entry.kill.notify_one();
                    None
                }
            })
            .collect()
    };
    if !wait_for_local_shutdown(state, &adopted).await {
        crate::log_warn!("退出前等待本机实例停止超时");
    }
    state
        .lifecycle
        .shutdown_finished
        .store(true, Ordering::Release);
}

async fn wait_for_local_shutdown(state: &AppState, adopted: &[(i32, u64)]) -> bool {
    let interval = std::time::Duration::from_millis(100);
    for _ in 0..100 {
        let has_children = state
            .running
            .lock()
            .await
            .values()
            .any(|entry| entry.remote.is_none() && entry.adopted.is_none());
        if !has_children
            && adopted
                .iter()
                .all(|&(pid, started_at)| local_process_gone(pid, started_at))
        {
            return true;
        }
        tokio::time::sleep(interval).await;
    }
    false
}

pub async fn restart_instance_process<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    instance_id: &str,
) -> Result<(), String> {
    let _lifecycle = lock_lifecycle(state).await?;
    let profile = state
        .running
        .lock()
        .await
        .get(instance_id)
        .map(|r| r.profile.clone());
    let Some(profile) = profile else {
        return Err("实例未在运行".to_string());
    };
    stop_instance_locked(app, state, instance_id).await?;
    start_instance_locked(app, state, instance_id, &profile).await
}

fn profile_hint(inst: &DshInstance) -> Option<String> {
    inst.last_profile
        .clone()
        .or_else(|| inst.default_profile.clone())
}

fn running_instance_status(state: &AppState, id: &str, entry: &RunningInstance) -> InstanceStatus {
    let host_unreachable = entry
        .remote
        .as_ref()
        .is_some_and(|run| state.host_unreachable_reason(&run.host_id).is_some());
    let instance_state = if host_unreachable {
        InstanceState::Unreachable
    } else if entry.remote.is_none() && entry.fixed_port.is_some() && entry.url.is_none() {
        InstanceState::Starting
    } else {
        InstanceState::Running
    };
    InstanceStatus {
        id: id.to_string(),
        state: instance_state,
        url: if host_unreachable {
            None
        } else {
            entry.url.clone()
        },
        remote_url: entry.remote.as_ref().and_then(|run| run.remote_url.clone()),
        profile: Some(entry.profile.clone()),
        exit_code: None,
    }
}

pub async fn list_statuses(state: &AppState) -> Vec<InstanceStatus> {
    let (instances, pending) = {
        let cfg = state.config.lock().unwrap();
        let pending = state.remote_scan.lock().unwrap().clone();
        (cfg.instances.clone(), pending)
    };
    let running = state.running.lock().await;
    let mut out: Vec<InstanceStatus> = running
        .iter()
        .filter(|(id, _)| instances.iter().any(|inst| &inst.id == *id))
        .map(|(id, entry)| running_instance_status(state, id, entry))
        .collect();
    for inst in instances {
        if inst.host_id == crate::config::LOCAL_HOST_ID
            || inst.host_id.trim().is_empty()
            || running.contains_key(&inst.id)
        {
            continue;
        }
        if pending.contains(&inst.host_id) {
            out.push(InstanceStatus {
                id: inst.id.clone(),
                state: InstanceState::Starting,
                url: None,
                remote_url: None,
                profile: profile_hint(&inst),
                exit_code: None,
            });
            continue;
        }
        if state.host_unreachable_reason(&inst.host_id).is_some() {
            out.push(InstanceStatus {
                id: inst.id.clone(),
                state: InstanceState::Unreachable,
                url: None,
                remote_url: None,
                profile: profile_hint(&inst),
                exit_code: None,
            });
        }
    }
    out
}

pub struct RunningEntry {
    pub id: String,
    pub url: Option<String>,
    pub remote_url: Option<String>,
    pub adopted: bool,
    identity: Arc<Notify>,
}

const PLUGIN_RUN_CHANGED: &str = "处理插件请求的实例已更换或地址已更新，请刷新插件页后重试。";

impl RunningEntry {
    pub(crate) async fn reachable_url(&self, state: &AppState) -> Result<String, String> {
        resolve_running_url(state, &self.id, Some(&self.identity)).await
    }

    pub(crate) async fn check_url(&self, state: &AppState, url: &str) -> Result<(), String> {
        let running = state.running.lock().await;
        if running.get(&self.id).is_some_and(|entry| {
            Arc::ptr_eq(&entry.kill, &self.identity) && entry.url.as_deref() == Some(url)
        }) {
            Ok(())
        } else {
            Err(PLUGIN_RUN_CHANGED.to_string())
        }
    }
}

pub(crate) async fn ensure_instance_rebindable(state: &AppState, id: &str) -> Result<(), String> {
    let Some((instance, host)) = current_instance(state, id)? else {
        return Err("实例不存在".into());
    };
    let must_stop = || Err("请先停止实例，再更改 DSH_HOME。".to_string());
    if state.running.lock().await.contains_key(id) {
        return must_stop();
    }
    if !host.builtin {
        return match remote_stop_candidate(state, &instance, &host).await {
            Ok(Some(_)) => must_stop(),
            Ok(None) => Ok(()),
            Err(
                RemoteStopCheckError::Unreachable(reason)
                | RemoteStopCheckError::Unconfirmed(reason),
            ) => Err(reason),
        };
    }
    let remembered = recall_url(&state.data_dir, id);
    let port = instance
        .port
        .or_else(|| remembered.as_deref().and_then(port_of_url));
    if let Some(port) = port {
        if let Some(owner) = probe_port_owner(port).await {
            if looks_like_dsh(&owner.command, &owner.args) {
                return must_stop();
            }
        }
    }
    Ok(())
}

pub(crate) async fn ensure_profile_not_running(
    state: &AppState,
    home_id: &str,
    profile: &str,
) -> Result<(), String> {
    let (host, local_home, candidates) = {
        let cfg = state.config.lock().unwrap();
        let home = cfg
            .homes
            .iter()
            .find(|home| home.id == home_id)
            .ok_or("DSH_HOME 不存在")?;
        let host = crate::config::resolve_host(&cfg, Some(&home.host_id))?;
        let candidates = cfg
            .instances
            .iter()
            .filter(|instance| instance.home_id == home.id && instance.host_id == host.id)
            .cloned()
            .collect::<Vec<_>>();
        (
            host.clone(),
            host.builtin.then(|| home.path.clone()),
            candidates,
        )
    };
    let local_profile = local_home
        .as_deref()
        .map(|home| crate::profile::profile_dir(home, profile))
        .transpose()?;
    let running = state.running.lock().await;
    let in_use = || format!("Profile「{profile}」正在使用，请先停止实例");
    if running
        .values()
        .filter(|entry| entry.home_id == home_id)
        .any(|entry| {
            entry.profile == profile
                || local_home
                    .as_deref()
                    .zip(local_profile.as_deref())
                    .is_some_and(|(home, selected)| {
                        crate::profile::profile_dir(home, &entry.profile)
                            .is_ok_and(|active| crate::config::paths_equal(selected, &active))
                    })
        })
    {
        return Err(in_use());
    }
    let unconfirmed: Vec<_> = candidates
        .into_iter()
        .filter(|instance| {
            !running.get(&instance.id).is_some_and(|entry| {
                entry.home_id == home_id && entry.remote.is_some() && !entry.profile.is_empty()
            })
        })
        .collect();
    drop(running);
    if host.builtin || unconfirmed.is_empty() {
        return Ok(());
    }
    let (target, data_dir) = remote_parts(&host, &state.data_dir)?;
    for instance in unconfirmed {
        let active_profile = untracked_remote_profile(state, &target, &data_dir, &instance)
            .await
            .map_err(|reason| {
                format!(
                    "无法确认「{}」上实例「{}」使用的 Profile，请稍后重试：{reason}",
                    host.display_name, instance.name
                )
            })?;
        if active_profile.as_deref() == Some(profile) {
            return Err(in_use());
        }
    }
    Ok(())
}

async fn untracked_remote_profile(
    state: &AppState,
    target: &crate::ssh::RemoteHost,
    data_dir: &Path,
    instance: &DshInstance,
) -> Result<Option<String>, String> {
    let transport = &*state.host_transport;
    let records = read_remote_records(state, target, data_dir).await?;
    let record = recall_remote_run(&records, &instance.id)?;
    let port = if let Some(record) = record {
        let current = crate::remote::observe_process_start(transport, target, record.pid)
            .await
            .map_err(|e| e.to_string())?;
        match (record.started_at, current.started_at) {
            (Some(expected), Some(actual)) if expected == actual && !record.profile.is_empty() => {
                return Ok(Some(record.profile));
            }
            (Some(expected), Some(actual)) if expected != actual => (),
            (_, None) if current.gone => (),
            _ => {
                return Err(format!(
                    "无法核对远端进程（pid {}）或它的 Profile",
                    record.pid
                ))
            }
        }
        instance
            .port
            .or_else(|| record.url.as_deref().and_then(port_of_url))
    } else {
        instance.port
    };
    if let Some(port) = port {
        if let Some(owner) = crate::remote::port_owner(transport, target, port)
            .await
            .map_err(|e| e.to_string())?
        {
            if owner.pid.is_none()
                || (owner.command.is_empty() && owner.args.is_empty())
                || looks_like_dsh(&owner.command, &owner.args)
            {
                return Err(format!(
                    "端口 {port} 有进程占用，无法确认它使用的 DSH_HOME 和 Profile"
                ));
            }
        }
    }
    Ok(None)
}

pub async fn running_for_profile(
    state: &AppState,
    home_id: &str,
    profile: &str,
    prefer: Option<&str>,
) -> Result<Option<RunningEntry>, String> {
    let instance_ids: Vec<String> = {
        let cfg = state.config.lock().unwrap();
        if !cfg.homes.iter().any(|h| h.id == home_id) {
            return Err("DSH_HOME 不存在".to_string());
        }
        cfg.instances
            .iter()
            .filter(|i| i.home_id == home_id)
            .map(|i| i.id.clone())
            .collect()
    };
    let running = state.running.lock().await;
    let order = match prefer {
        Some(preferred) if instance_ids.iter().any(|id| id == preferred) => {
            let mut order = vec![preferred.to_string()];
            order.extend(
                instance_ids
                    .iter()
                    .filter(|id| id.as_str() != preferred)
                    .cloned(),
            );
            order
        }
        _ => instance_ids,
    };
    for id in order {
        if let Some(entry) = running.get(&id) {
            if entry.home_id == home_id && entry.profile == profile {
                return Ok(Some(RunningEntry {
                    id,
                    url: entry.url.clone(),
                    remote_url: entry.remote.as_ref().and_then(|run| run.remote_url.clone()),
                    adopted: entry.adopted.is_some(),
                    identity: entry.kill.clone(),
                }));
            }
        }
    }
    Ok(None)
}

async fn log_line(log: &Mutex<std::fs::File>, line: &str) {
    let mut f = log.lock().await;
    let _ = writeln!(f, "{}", crate::applog::redact_urls(line));
    let _ = f.flush();
}

fn emit_status<R: tauri::Runtime>(app: &AppHandle<R>, status: &InstanceStatus) {
    let _ = app.emit(STATUS_EVENT, status);
}

async fn register_running<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    id: &str,
    entry: RunningInstance,
) -> Result<(), String> {
    {
        let mut running = state.running.lock().await;
        if running.contains_key(id) {
            return Err("实例已在运行".to_string());
        }
        if entry
            .remote
            .as_ref()
            .is_some_and(|run| remote_owned_elsewhere(&running, id, run))
        {
            return Err("该远端进程已由另一个实例管理".to_string());
        }
        running.insert(id.to_string(), entry);
    }
    crate::tray::rebuild_tray_menu(app).await;
    Ok(())
}

async fn withdraw_forward(state: &AppState, run: &RemoteRun) {
    if let Some(remote_url) = run.remote_url.as_deref() {
        crate::tunnel::withdraw(state, &run.host_id, remote_url).await;
    }
}

async fn unregister_remote_entry<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    pids: &[i32],
    status: InstanceStatus,
) -> bool {
    let remote = {
        let mut running = state.running.lock().await;
        let ours = running
            .get(id)
            .and_then(|entry| entry.remote.as_ref())
            .map(|run| pids.contains(&run.pid))
            .unwrap_or(false);
        if !ours {
            return false;
        }
        running.remove(id).and_then(|entry| entry.remote)
    };
    forget_url(&state.data_dir, id);
    if let Some(run) = remote {
        withdraw_forward(state, &run).await;
        if let Err(e) = forget_remote_run(state, id, &run).await {
            crate::log_warn!("实例 {id} 的远端运行记录没能清掉：{e}");
        }
    }
    emit_status(app, &status);
    crate::tray::rebuild_tray_menu(app).await;
    true
}

async fn forget_running_entry(state: &AppState, instance_id: &str, pid: i32) {
    let run = {
        let mut running = state.running.lock().await;
        let ours = running
            .get(instance_id)
            .and_then(|entry| entry.remote.as_ref())
            .map(|run| run.pid == pid)
            .unwrap_or(false);
        if !ours {
            return;
        }
        running.remove(instance_id).and_then(|entry| entry.remote)
    };
    forget_url(&state.data_dir, instance_id);
    if let Some(run) = run {
        withdraw_forward(state, &run).await;
        if let Err(e) = forget_remote_run(state, instance_id, &run).await {
            crate::log_warn!("实例 {instance_id} 的远端运行记录没能清掉：{e}");
        }
    }
}

pub(crate) async fn release_host_runs(state: &AppState, host_id: &str) -> Vec<String> {
    let entries: Vec<(String, i32)> = {
        let running = state.running.lock().await;
        running
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .remote
                    .as_ref()
                    .filter(|run| run.host_id == host_id)
                    .map(|run| (id.clone(), run.pid))
            })
            .collect()
    };
    for (id, pid) in &entries {
        forget_running_entry(state, id, *pid).await;
    }
    entries.into_iter().map(|(id, _)| id).collect()
}

async fn publish_local_ready<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    identity: &Arc<Notify>,
    profile: &str,
    url: String,
) -> bool {
    let mut running = state.running.lock().await;
    let Some(entry) = local_entry_mut(&mut running, id, identity) else {
        return false;
    };
    entry.url = Some(url.clone());
    remember_url(&state.data_dir, id, &url, profile);
    crate::log_info!("实例 {id} 已就绪");
    emit_status(
        app,
        &InstanceStatus {
            id: id.to_string(),
            state: InstanceState::Running,
            url: Some(url),
            remote_url: None,
            profile: Some(profile.to_string()),
            exit_code: None,
        },
    );
    true
}

fn local_entry_mut<'a>(
    running: &'a mut std::collections::HashMap<String, RunningInstance>,
    id: &str,
    identity: &Arc<Notify>,
) -> Option<&'a mut RunningInstance> {
    running
        .get_mut(id)
        .filter(|entry| entry.remote.is_none() && Arc::ptr_eq(&entry.kill, identity))
}

async fn unregister_local_entry<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    id: &str,
    identity: &Arc<Notify>,
    status: InstanceStatus,
    watch_successor: bool,
) -> Option<Arc<()>> {
    let observation = {
        let mut running = state.running.lock().await;
        let entry = local_entry_mut(&mut running, id, identity)?;
        let forget =
            status.state == InstanceState::Stopped || (entry.adopted.is_some() && !watch_successor);
        let observation = watch_successor.then(|| state.lifecycle.observe(id));
        running.remove(id);
        state.lifecycle.local_adoptions.lock().unwrap().remove(id);
        if forget {
            forget_url(&state.data_dir, id);
        }
        emit_status(app, &status);
        observation
    };
    crate::tray::rebuild_tray_menu(app).await;
    observation
}

fn recover_local_successor<'a, R: tauri::Runtime>(
    app: &'a AppHandle<R>,
    state: &'a State<'_, AppState>,
    previous: &'a DshInstance,
    profile: &'a str,
    port: u16,
    observation: Arc<()>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + std::time::Duration::from_millis(500)),
            )
            .await;
            let Ok(_lifecycle) = lock_lifecycle(state).await else {
                return;
            };
            let address = {
                let cfg = state.config.lock().unwrap();
                let same_binding = cfg.instances.iter().any(|instance| {
                    instance.id == previous.id
                        && instance.host_id == previous.host_id
                        && instance.home_id == previous.home_id
                        && instance.version_id == previous.version_id
                        && instance.port == previous.port
                });
                if !same_binding {
                    return;
                }
                let home = cfg.homes.iter().find(|home| home.id == previous.home_id);
                local_web_address(home.map(|home| home.path.as_path()), profile, port)
            };
            if !state.lifecycle.still_observing(&previous.id, &observation)
                || state.running.lock().await.contains_key(&previous.id)
            {
                return;
            }
            let outcome = match address {
                Ok(address) => match local_port_state(address) {
                    LocalPortState::Available => {
                        format!("本机端口 {address} 当前空闲，可手动启动实例")
                    }
                    LocalPortState::Occupied => {
                        match adopt_occupied_local_port(app, state, previous, profile, address)
                            .await
                        {
                            Ok(()) => return,
                            Err(message) => message,
                        }
                    }
                    LocalPortState::Unknown(error) => {
                        format!("无法确认端口状态（{address}）：{error}")
                    }
                },
                Err(error) => error,
            };
            if tokio::time::Instant::now() >= deadline {
                forget_url(&state.data_dir, &previous.id);
                report_local_port(
                    app,
                    state,
                    &previous.id,
                    &format!("原进程已退出，{outcome}"),
                )
                .await;
                return;
            }
        }
    })
}

async fn check_fixed_port(
    state: &AppState,
    id: &str,
    remote_target: Option<&str>,
    port: u16,
) -> Result<(), String> {
    let running = state.running.lock().await;
    if let Some((other, _)) = running.iter().find(|(other, entry)| {
        other.as_str() != id
            && entry.fixed_port == Some(port)
            && entry.remote.as_ref().map(|run| run.host.target.as_str()) == remote_target
    }) {
        return Err(format!(
            "端口 {port} 已由实例「{other}」使用，请修改实例端口"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_like_dsh_matches_dsh_processes_only() {
        assert!(!looks_like_dsh("node", ""));
        assert!(!looks_like_dsh("Node.js", ""));
        assert!(!looks_like_dsh("node", "/opt/foo/bin.js"));
        assert!(!looks_like_dsh("node", "/opt/bar --profile web"));
        assert!(looks_like_dsh("dsh", ""));
        assert!(looks_like_dsh("/path/to/dsh-bin", ""));
        assert!(!looks_like_dsh("Python", ""));
        assert!(!looks_like_dsh("Google Chrome", ""));
        assert!(!looks_like_dsh("", ""));
    }

    #[test]
    fn looks_like_dsh_reads_the_command_line_too() {
        let args = "/home/demo/.local/share/dsh-launcher/versions/0.2.1-rc.2/\
                    node_modules/@deepseek-ai/dsh/lib/bin.js --profile web --port 3099 --no-open";
        assert!(looks_like_dsh("MainThread", args));
        assert!(
            !looks_like_dsh("MainThread", "/usr/bin/python3 -m http.server 3099"),
            "命令行里没有 DSH 的证据就不算"
        );
    }

    #[tokio::test]
    async fn probe_port_owner_finds_and_releases_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let owner = probe_port_owner(port).await;
        assert!(owner.is_some(), "probe must find the listener we hold");
        let owner = owner.unwrap();
        assert_eq!(owner.pid, std::process::id() as i32);
        drop(listener);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            probe_port_owner(port).await.is_none(),
            "probe must report a freed port"
        );
    }

    #[test]
    fn is_web_profile_detects_web_app_bundle() {
        let dir = std::env::temp_dir().join(format!("dsh-proc-test-{}", uuid::Uuid::new_v4()));
        let profile_dir = dir.join("profiles").join("test");
        std::fs::create_dir_all(&profile_dir).unwrap();
        assert!(!is_web_profile(&dir, "test").unwrap());
        assert!(!is_web_profile(&dir, "headless").unwrap());
        assert!(is_web_profile(&dir, "web").unwrap());
        std::fs::write(
            profile_dir.join("package.json"),
            r#"{"name":"dsh-profile-test","private":true,"dependencies":{},"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","@deepseek-ai/dsh-web-app"]}}}"#,
        )
        .unwrap();
        assert!(is_web_profile(&dir, "test").unwrap());
        let other = dir.join("profiles").join("bot");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join("package.json"),
            r#"{"name":"dsh-profile-bot","private":true,"dependencies":{},"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base"]}}}"#,
        )
        .unwrap();
        assert!(!is_web_profile(&dir, "bot").unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn app_state(
        homes: Vec<crate::config::DshHome>,
        instances: Vec<crate::config::DshInstance>,
    ) -> AppState {
        AppState {
            config_path: std::path::PathBuf::new(),
            data_dir: std::path::PathBuf::new(),
            config: std::sync::Mutex::new(crate::config::Config {
                paused_host_checks: Default::default(),
                homes,
                versions: Vec::new(),
                instances,
                pending_icon_cleanup: Vec::new(),
                settings: Default::default(),
                hosts: vec![crate::config::Host::local()],
            }),
            running: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            lifecycle: Default::default(),
            tasks: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            host_transport: crate::remote::testing::idle(),
            connections: Default::default(),
            remote_scan: std::sync::Mutex::new(std::collections::HashSet::new()),
            forwards: Default::default(),
        }
    }

    use crate::remote::testing::{marked, FakeAnswer, FakeCall, FakeTransport};

    fn base64_of(text: &str) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
    }

    const REMOTE_DATA: &str = "/home/demo/.local/share/dsh-launcher";
    const REMOTE_HOME: &str = "/home/demo/.dsh";

    fn remote_host(id: &str) -> crate::config::Host {
        crate::config::Host {
            id: id.to_string(),
            display_name: "阿里云服务器".into(),
            ssh_target: "zjq_aliyun".into(),
            registry: None,
            extra_env: [(
                "HTTPS_PROXY".to_string(),
                "http://10.0.0.9:3128".to_string(),
            )]
            .into_iter()
            .collect(),
            data_dir: Some(PathBuf::from(REMOTE_DATA)),
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        }
    }

    fn remote_home(host_id: &str) -> crate::config::DshHome {
        crate::config::DshHome {
            id: "h-remote".into(),
            name: "服务器默认".into(),
            path: PathBuf::from(REMOTE_HOME),
            host_id: host_id.to_string(),
        }
    }

    fn remote_version(host_id: &str) -> crate::config::DshVersion {
        crate::config::DshVersion {
            id: "v-remote".into(),
            version: "0.1.0-rc.6".into(),
            dir: PathBuf::from(REMOTE_DATA)
                .join("versions")
                .join("0.1.0-rc.6"),
            host_id: host_id.to_string(),
        }
    }

    fn remote_instance(host_id: &str, port: Option<u16>) -> crate::config::DshInstance {
        crate::config::DshInstance {
            id: "i-remote".into(),
            name: "服务器实例".into(),
            version_id: "v-remote".into(),
            home_id: "h-remote".into(),
            host_id: host_id.to_string(),
            env_overrides: [("DSH_TELEMETRY_DISABLED".to_string(), "1".to_string())]
                .into_iter()
                .collect(),
            default_profile: Some("web".into()),
            last_profile: None,
            icon: None,
            port,
        }
    }

    fn remote_app_state(
        fake: std::sync::Arc<FakeTransport>,
        host: crate::config::Host,
        instance: crate::config::DshInstance,
    ) -> AppState {
        AppState {
            config_path: std::env::temp_dir()
                .join(format!("dsh-proc-test-{}", uuid::Uuid::new_v4()))
                .join("config.json"),
            data_dir: PathBuf::from("/launcher"),
            config: std::sync::Mutex::new(crate::config::Config {
                paused_host_checks: Default::default(),
                homes: vec![remote_home(&host.id)],
                versions: vec![remote_version(&host.id)],
                instances: vec![instance],
                pending_icon_cleanup: Vec::new(),
                settings: crate::config::LauncherSettings {
                    proxy_enabled: true,
                    proxy_apply_dsh: true,
                    proxy_url: "http://127.0.0.1".into(),
                    proxy_port: 7890,
                    ..Default::default()
                },
                hosts: vec![crate::config::Host::local(), host],
            }),
            running: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            lifecycle: Default::default(),
            tasks: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            host_transport: fake,
            connections: Default::default(),
            remote_scan: std::sync::Mutex::new(std::collections::HashSet::new()),
            forwards: Default::default(),
        }
    }

    fn web_profile_document_fixture() -> Vec<u8> {
        br#"{"name":"dsh-profile-web","private":true,"dependencies":{},"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","@deepseek-ai/dsh-web-app"]}}}"#.to_vec()
    }

    fn remote_start_answers(
        node: &str,
        pnpm: Option<&str>,
        profile_doc: Option<&[u8]>,
    ) -> Vec<FakeAnswer> {
        const STARTUP: &[u8] = b"const p = new Command().option('--no-open', 'x')";
        vec![
            FakeAnswer::stdout(marked(r#"{"checkout":false,"ready":true}"#)),
            FakeAnswer::stdout(crate::remote::testing::files_stdout(&[
                profile_doc,
                Some(STARTUP),
                None,
                None,
                None,
                None,
            ])),
            FakeAnswer::Done,
            FakeAnswer::Done,
            FakeAnswer::stdout(crate::remote::testing::environment_stdout(
                crate::remote::testing::remote_tool(node, "v26.0.0", "system"),
                match pnpm {
                    Some(path) => crate::remote::testing::remote_tool(path, "10.0.0", "system"),
                    None => crate::remote::testing::remote_tool_missing(vec![]),
                },
                &[],
            )),
            FakeAnswer::stdout(marked(r#"{"offset":0}"#)),
            FakeAnswer::Pid(4242),
            FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)),
            FakeAnswer::failed(2, "远端没有这个文件：running.json"),
            FakeAnswer::Done,
        ]
    }

    fn last_write_of(fake: &FakeTransport, path: &str) -> Vec<u8> {
        fake.calls()
            .into_iter()
            .rev()
            .find_map(|call| match call {
                FakeCall::WriteFile(written, bytes) if written == path => Some(bytes),
                _ => None,
            })
            .unwrap_or_else(|| panic!("没有写下 {path}"))
    }

    const READY_URL: &str =
        "http://127.0.0.1:3080/?token=JRFSsyvQL-n4ZNCC0i1GHUcAuQrlIntDazoDHwMhKsQ";
    const READY_TOKEN: &str = "JRFSsyvQL-n4ZNCC0i1GHUcAuQrlIntDazoDHwMhKsQ";

    fn remote_run() -> RemoteRun {
        RemoteRun {
            host_id: "host-server".into(),
            host: crate::ssh::RemoteHost {
                id: "host-server".into(),
                target: "zjq_aliyun".into(),
                socket: PathBuf::from("/launcher/ssh/abc.sock"),
            },
            remote_url: None,
            pid: 4242,
            started_at: Some(117384720),
            data_dir: PathBuf::from(REMOTE_DATA),
            log_path: format!("{REMOTE_DATA}/logs/i-remote.log"),
        }
    }

    fn remote_prime_answers() -> Vec<FakeAnswer> {
        crate::remote::testing::prime_home_answers(READY_URL)
    }

    #[tokio::test]
    async fn a_brand_new_remote_home_gets_its_web_profile_made_there() {
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let fake = FakeTransport::new();
        for answer in remote_prime_answers() {
            fake.answering(answer);
        }
        let state = remote_app_state(
            fake.clone(),
            remote_host(&host_id),
            remote_instance(&host_id, None),
        );
        let cfg = state.config.lock().unwrap().clone();
        let host = cfg.hosts.iter().find(|h| h.id == host_id).unwrap().clone();
        let version = cfg.versions[0].clone();

        ensure_remote_web_profile_template(&state, &host, &version, Path::new(REMOTE_HOME))
            .await
            .unwrap();

        let calls = fake.calls();
        let spawn = calls
            .iter()
            .find_map(|call| match call {
                FakeCall::Spawn(script) => Some(script.clone()),
                _ => None,
            })
            .expect("那台机器上要先跑一次 DSH，`profiles/web` 才会出现");
        assert!(
            spawn.contains("nohup setsid"),
            "那次启动也要脱离会话：{spawn}"
        );
        assert!(spawn.contains("'--profile' 'web'"), "{spawn}");
        assert!(spawn.contains("/apps/cli/lib/bin.js'"), "{spawn}");
        assert!(
            spawn.contains(&format!("'DSH_HOME={REMOTE_HOME}'")),
            "跑在那个 HOME 上才有模板：{spawn}"
        );
        assert!(
            spawn.contains("'--port' '0'"),
            "端口由那台机器自己挑，这一次启动不能去抢实例要用的端口：{spawn}"
        );

        let copied = calls.iter().any(|call| match call {
            FakeCall::Run(script) => {
                script.contains(&format!("dsh_from='{REMOTE_HOME}/profiles/web'"))
                    && script.contains(&format!("dsh_to='{REMOTE_HOME}/profiles/__temp__'"))
            }
            _ => false,
        });
        assert!(copied, "模板要在那台机器上复制出来：{calls:?}");

        let written = last_write_of(
            &fake,
            &format!("{REMOTE_HOME}/profiles/__temp__/cordis.patch.yml"),
        );
        let document = String::from_utf8_lossy(&written);
        assert!(document.contains("port: 0"), "{document}");
        assert!(
            !document.contains(crate::remote::testing::PRIME_PINNED_PORT),
            "{document}"
        );
    }

    #[tokio::test]
    async fn a_remote_home_that_already_has_profiles_is_left_alone() {
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let fake =
            FakeTransport::new().answering(FakeAnswer::stdout(marked(r#"{"profiles":["web"]}"#)));
        let state = remote_app_state(
            fake.clone(),
            remote_host(&host_id),
            remote_instance(&host_id, None),
        );
        let cfg = state.config.lock().unwrap().clone();
        let host = cfg.hosts.iter().find(|h| h.id == host_id).unwrap().clone();
        let version = cfg.versions[0].clone();

        ensure_remote_web_profile_template(&state, &host, &version, Path::new(REMOTE_HOME))
            .await
            .unwrap();

        assert_eq!(
            fake.calls().len(),
            1,
            "只问了一句「有什么 Profile」就够了：{:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn a_remote_prime_still_stops_its_process_when_following_the_log_fails() {
        let host_id = "host-prime-read-failed";
        let fake = FakeTransport::new();
        for answer in remote_prime_answers().into_iter().take(6) {
            fake.answering(answer);
        }
        fake.answering(FakeAnswer::failed(
            3,
            "synthetic log read error for http://127.0.0.1:3080/?token=fixture-error-secret",
        ))
        .answering(FakeAnswer::fail(
            crate::ssh::HostErrorKind::Unreachable,
            "synthetic stop error",
        ));
        let state = remote_app_state(
            fake.clone(),
            remote_host(host_id),
            remote_instance(host_id, None),
        );
        let cfg = state.config.lock().unwrap().clone();
        let error = ensure_remote_web_profile_template(
            &state,
            &cfg.hosts[1],
            &cfg.versions[0],
            Path::new(REMOTE_HOME),
        )
        .await
        .unwrap_err();
        assert!(error.contains("synthetic log read error"), "{error}");
        assert!(error.contains("synthetic stop error"), "{error}");
        assert!(!error.contains("fixture-error-secret"), "{error}");
        assert!(fake
            .last_script()
            .contains(&format!("dsh_pid={}", crate::remote::testing::PRIME_PID)));
        assert_eq!(fake.calls().len(), 8);
    }

    #[tokio::test]
    async fn a_start_on_a_profile_that_is_not_materialized_yet_still_carries_the_port() {
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let node = "/usr/bin/node";
        let fake = FakeTransport::new();
        let mut answers = remote_start_answers(node, None, None);
        answers[0] = FakeAnswer::stdout(marked(r#"{"checkout":true,"ready":true}"#));
        for answer in answers {
            fake.answering(answer);
        }
        let state = remote_app_state(
            fake.clone(),
            remote_host(&host_id),
            remote_instance(&host_id, None),
        );
        let cfg = state.config.lock().unwrap().clone();
        let host = cfg.hosts.iter().find(|h| h.id == host_id).unwrap().clone();
        let inst = cfg.instances[0].clone();
        let version = cfg.versions[0].clone();

        spawn_remote_instance(&state, &cfg, &host, &inst, &version, "web")
            .await
            .unwrap();

        let script = fake
            .calls()
            .into_iter()
            .find_map(|call| match call {
                FakeCall::Spawn(script) => Some(script),
                _ => None,
            })
            .expect("启动要起一个脱离会话的进程");
        assert!(
            script.contains("'--port' '0'"),
            "不能让它落到 DSH 自己的 3080 上：{script}"
        );
        assert!(script.contains("/apps/cli/lib/bin.js'"), "{script}");
        assert!(script.contains("'--no-open'"), "{script}");
        assert!(matches!(&fake.calls()[1], FakeCall::Run(script)
            if script.contains("/packages/bundle/web-app/lib/startup.js")));
    }

    #[tokio::test]
    async fn remote_boot_passes_a_port_only_for_a_web_template_or_manifest() {
        let manifest = web_profile_document_fixture();
        for (profile, document, uses_port) in [
            ("web", None, true),
            ("headless", None, false),
            ("sdk", None, false),
            ("sdk-minimal", None, false),
            ("acp", None, false),
            ("custom", None, false),
            ("custom", Some(manifest.as_slice()), true),
            (
                "web",
                Some(
                    br#"{"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-headless"]}}}"#.as_slice(),
                ),
                false,
            ),
        ] {
            let fake = FakeTransport::new();
            for answer in remote_start_answers("/usr/bin/node", None, document) {
                fake.answering(answer);
            }
            let host_id = format!("host-{}", uuid::Uuid::new_v4());
            let (state, instance, host) = remote_case(&fake, &host_id, Some(3080));
            let cfg = state.config.lock().unwrap().clone();
            spawn_remote_instance(&state, &cfg, &host, &instance, &cfg.versions[0], profile)
                .await
                .unwrap();
            let command = fake
                .calls()
                .into_iter()
                .find_map(|call| match call {
                    FakeCall::Spawn(command) => Some(command),
                    _ => None,
                })
                .unwrap();
            assert_eq!(command.contains("'--port' '3080'"), uses_port, "{profile}");
        }
    }

    #[tokio::test]
    async fn a_remote_start_spawns_detached_with_that_hosts_toolchain_and_environment() {
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let node = "/home/linuxbrew/.linuxbrew/bin/node";
        let fake = FakeTransport::new();
        for answer in remote_start_answers(
            node,
            Some("/home/demo/.local/share/pnpm/pnpm"),
            Some(&web_profile_document_fixture()),
        ) {
            fake.answering(answer);
        }
        let state = remote_app_state(
            fake.clone(),
            remote_host(&host_id),
            remote_instance(&host_id, Some(3080)),
        );
        let cfg = state.config.lock().unwrap().clone();
        let host = cfg.hosts.iter().find(|h| h.id == host_id).unwrap().clone();
        let inst = cfg.instances[0].clone();
        let version = cfg.versions[0].clone();

        let start = spawn_remote_instance(&state, &cfg, &host, &inst, &version, "web")
            .await
            .unwrap();

        let script = fake
            .calls()
            .into_iter()
            .find_map(|call| match call {
                FakeCall::Spawn(script) => Some(script),
                _ => None,
            })
            .expect("远端启动要起一个脱离会话的进程");
        assert!(script.contains("nohup setsid"), "{script}");
        assert!(script.contains("< /dev/null"), "{script}");
        assert!(
            script.contains(&format!("dsh_log='{REMOTE_DATA}/logs/i-remote.log'"))
                && script.contains("9>> \"$dsh_log\"")
                && script.contains("2>&1 9>&- < /dev/null"),
            "输出追加到那台机器上的日志：{script}"
        );
        assert!(script.contains(&format!("'{node}'")), "{script}");
        assert!(
            script.contains(&format!(
                "'{REMOTE_DATA}/versions/0.1.0-rc.6/node_modules/@deepseek-ai/dsh/lib/bin.js'"
            )),
            "{script}"
        );
        assert!(script.contains("'--profile' 'web'"), "{script}");
        assert!(script.contains("'--port' '3080'"), "{script}");
        assert!(
            script.contains("'--no-open'"),
            "那台机器的 bundle 认这个 flag：{script}"
        );
        assert!(
            !script.contains("--host"),
            "绑定地址归 profile 层：{script}"
        );
        assert!(
            script.contains(
                "export PATH='/home/linuxbrew/.linuxbrew/bin':'/home/demo/.local/share/pnpm':\"$PATH\""
            ),
            "让那台机器上起的 DSH 能找到 pnpm：{script}"
        );
        assert!(
            script.contains(&format!("'DSH_HOME={REMOTE_HOME}'")),
            "{script}"
        );
        assert!(
            script.contains("'DSH_LAUNCHER_INSTANCE=服务器实例'"),
            "{script}"
        );
        assert!(script.contains("'DSH_TELEMETRY_DISABLED=1'"), "{script}");
        assert!(
            script.contains("'HTTPS_PROXY=http://10.0.0.9:3128'"),
            "远端的出口由主机记录决定：{script}"
        );
        assert!(
            !script.contains("127.0.0.1:7890"),
            "本机代理只作用于本机实例：{script}"
        );

        assert_eq!(start.run.pid, 4242);
        assert_eq!(start.run.host_id, host_id);
        assert_eq!(start.run.data_dir, PathBuf::from(REMOTE_DATA));
        assert_eq!(start.run.started_at, Some(117384720));
        assert_eq!(start.offset, 0, "这次运行的输出从启动那一刻的日志末尾开始");
    }

    #[tokio::test]
    async fn the_remote_run_record_names_the_pid_its_start_time_and_the_profile() {
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let fake = FakeTransport::new();
        for answer in
            remote_start_answers("/usr/bin/node", None, Some(&web_profile_document_fixture()))
        {
            fake.answering(answer);
        }
        let state = remote_app_state(
            fake.clone(),
            remote_host(&host_id),
            remote_instance(&host_id, Some(3080)),
        );
        let cfg = state.config.lock().unwrap().clone();
        let host = cfg.hosts.iter().find(|h| h.id == host_id).unwrap().clone();
        let inst = cfg.instances[0].clone();
        let version = cfg.versions[0].clone();

        spawn_remote_instance(&state, &cfg, &host, &inst, &version, "web")
            .await
            .unwrap();

        let path = format!("{REMOTE_DATA}/running.json");
        let written = last_write_of(&fake, &path);
        let doc: serde_json::Value = serde_json::from_slice(&written).unwrap();
        let entry = &doc["i-remote"];
        assert_eq!(entry["pid"], 4242, "{doc}");
        assert_eq!(entry["started_at"], 117384720, "{doc}");
        assert_eq!(entry["profile"], "web", "{doc}");
        assert_eq!(entry["url"], serde_json::Value::Null, "{doc}");
    }

    #[tokio::test]
    async fn the_remote_readiness_token_reaches_the_record_with_a_redacted_log() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"offset":999,"data":"{}","alive":true,"ready":"{}"}}"#,
                base64_of("dsh web: http://127.0.0.1:3080/[已隐藏]\n"),
                base64_of(READY_URL),
            ))))
            .answering(record_answer(None))
            .answering(FakeAnswer::Done);
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let run = remote_run();
        let mut pending = String::new();

        let read = read_remote_log(&state, "i-remote", &run, 0, &mut pending)
            .await
            .unwrap();

        assert_eq!(read.url.as_deref(), Some(READY_URL));
        assert_eq!(read.offset, 999);
        assert!(read.alive);

        remember_remote_ready(
            &state,
            "i-remote",
            "web",
            &run,
            read.url.as_deref().unwrap(),
        )
        .await
        .unwrap();
        let written = last_write_of(&fake, &format!("{REMOTE_DATA}/running.json"));
        let entry = &serde_json::from_slice::<serde_json::Value>(&written).unwrap()["i-remote"];
        assert_eq!(entry["url"], READY_URL, "{entry}");
        assert_eq!(entry["token"], READY_TOKEN, "token 必须落到记录里：{entry}");
        assert_eq!(entry["pid"], 4242, "{entry}");
        assert_eq!(entry["started_at"], 117384720, "{entry}");
        assert_eq!(entry["profile"], "web", "{entry}");
    }

    #[tokio::test]
    async fn a_url_split_across_two_reads_is_read_once_the_line_is_complete() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(crate::remote::testing::tail_stdout(
                "dsh web: http://127.0.0.1:30",
                40,
            )))
            .answering(FakeAnswer::stdout(crate::remote::testing::tail_stdout(
                "80/?token=abc123\n",
                60,
            )));
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let run = remote_run();
        let mut pending = String::new();

        let first = read_remote_log(&state, "i-remote", &run, 0, &mut pending)
            .await
            .unwrap();
        assert_eq!(first.url, None, "半行 URL 不算数");

        let second = read_remote_log(&state, "i-remote", &run, first.offset, &mut pending)
            .await
            .unwrap();
        assert_eq!(
            second.url.as_deref(),
            Some("http://127.0.0.1:3080/?token=abc123")
        );
    }

    #[tokio::test]
    async fn a_read_of_a_log_whose_process_is_gone_says_so() {
        let fake = FakeTransport::new().answering(FakeAnswer::stdout(
            crate::remote::testing::tail_stdout_after_exit("Cannot find module 'x'\n", 25),
        ));
        let state = AppState {
            host_transport: fake,
            ..app_state(Vec::new(), Vec::new())
        };
        let run = remote_run();
        let mut pending = String::new();

        let read = read_remote_log(&state, "i-remote", &run, 0, &mut pending)
            .await
            .unwrap();

        assert!(!read.alive);
        assert_eq!(read.url, None);
    }

    #[tokio::test]
    async fn forgetting_a_remote_run_removes_only_that_entry() {
        let existing = serde_json::json!({
            "i-other": {"url": "http://127.0.0.1:1/?token=keep", "profile": "web", "pid": 7},
            "i-remote": {"url": null, "profile": "web", "pid": 4242, "started_at": 1},
        })
        .to_string();
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(crate::remote::testing::file_stdout(
                existing.as_bytes(),
            )))
            .answering(FakeAnswer::Done);
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };

        forget_remote_run(&state, "i-remote", &remote_run())
            .await
            .unwrap();

        let written = last_write_of(&fake, &format!("{REMOTE_DATA}/running.json"));
        let doc: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert!(doc.get("i-remote").is_none(), "{doc}");
        assert_eq!(
            doc["i-other"]["url"], "http://127.0.0.1:1/?token=keep",
            "{doc}"
        );
    }

    #[tokio::test]
    async fn a_conflicting_remote_record_write_reloads_and_keeps_the_other_launchers_entry() {
        let fresh = br#"{"other":{"pid":7,"from":"another launcher"}}"#;
        let fake = FakeTransport::new()
            .answering(FakeAnswer::failed(2, "no record yet"))
            .answering(FakeAnswer::stdout(marked(r#"{"replaced":false}"#)))
            .answering(FakeAnswer::stdout(crate::remote::testing::file_stdout(
                fresh,
            )))
            .answering(FakeAnswer::Done);
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let run = remote_run();
        let record = RemoteRunRecord {
            url: None,
            token: None,
            profile: "web".into(),
            pid: run.pid,
            started_at: run.started_at,
        };
        remember_remote_run(&state, "i-remote", &record, &run)
            .await
            .unwrap();
        let written = last_write_of(&fake, &remote_record_path(&run.data_dir));
        let doc: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(doc["other"]["from"], "another launcher");
        assert_eq!(doc["i-remote"]["pid"], run.pid);
    }

    #[tokio::test]
    async fn a_remote_record_read_failure_does_not_attempt_to_replace_it() {
        let fake =
            FakeTransport::new().answering(FakeAnswer::failed(3, "synthetic permission denied"));
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let error = forget_remote_run(&state, "i-remote", &remote_run())
            .await
            .unwrap_err();
        assert!(error.contains("synthetic permission denied"), "{error}");
        assert_eq!(fake.calls().len(), 1);
    }

    #[tokio::test]
    async fn stale_remote_record_refresh_cannot_overwrite_a_replacement_seen_during_cas() {
        let run = remote_run();
        let fresh = serde_json::json!({"i-remote": {"pid": run.pid, "started_at": 1}});
        let prior = serde_json::json!({"i-remote": {"pid": run.pid, "started_at": run.started_at}});
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(crate::remote::testing::file_stdout(
                prior.to_string().as_bytes(),
            )))
            .answering(FakeAnswer::stdout(marked(r#"{"replaced":false}"#)))
            .answering(FakeAnswer::stdout(crate::remote::testing::file_stdout(
                fresh.to_string().as_bytes(),
            )));
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let record = RemoteRunRecord {
            url: Some(READY_URL.into()),
            token: Some(READY_TOKEN.into()),
            profile: "web".into(),
            pid: run.pid,
            started_at: run.started_at,
        };
        refresh_remote_run_record(&state, "i-remote", &record, &run)
            .await
            .unwrap();
        assert_eq!(fake.calls().len(), 3, "{:?}", fake.calls());
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    fn forwarded(fake: &FakeTransport) -> Vec<(String, u16)> {
        fake.calls()
            .into_iter()
            .filter_map(|call| match call {
                FakeCall::OpenForward { forward, .. } => {
                    Some((forward.remote_host, forward.remote_port))
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_remote_instances_open_hands_over_the_address_on_this_mac() {
        use tauri::Listener;

        let fake = FakeTransport::new().answering(FakeAnswer::Done);
        let port = free_port();
        let remote_url = format!("http://127.0.0.1:{port}/?token={READY_TOKEN}");
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(
                vec![remote_home("host-server")],
                vec![remote_instance("host-server", None)],
            )
        };
        let mut run = remote_run();
        run.remote_url = Some(remote_url.clone());
        state.running.lock().await.insert(
            "i-remote".into(),
            RunningInstance {
                home_id: "h1".into(),
                local_pid: None,
                fixed_port: None,
                kill: Arc::new(Notify::new()),
                profile: "web".into(),
                url: Some("http://127.0.0.1:1/?token=old".into()),
                adopted: None,
                remote: Some(run),
            },
        );

        let app = tauri::test::mock_app();
        let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            send.send(status).unwrap();
        });
        let opened = reachable_url_and_emit(app.handle(), &state, "i-remote")
            .await
            .unwrap();

        assert_eq!(opened, remote_url, "换掉的是本机地址，token 与路径原样");
        assert_eq!(
            state.running.lock().await["i-remote"].url.as_deref(),
            Some(opened.as_str())
        );
        assert_eq!(
            events.try_recv().unwrap().url.as_deref(),
            Some(opened.as_str())
        );
        assert_eq!(
            forwarded(&fake),
            vec![("127.0.0.1".to_string(), port)],
            "转发目标就是运行记录里的地址"
        );
    }

    #[tokio::test]
    async fn a_recorded_remote_address_is_forwarded_for_this_mac() {
        let fake = FakeTransport::new().answering(FakeAnswer::Done);
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let port = free_port();
        let remote_url = format!("http://127.0.0.1:{port}/?token={READY_TOKEN}");

        let local = local_address_for(&state, "i-remote", &remote_run().host, &remote_url)
            .await
            .expect("转发建起来了就该给出本机地址");

        assert_eq!(local, remote_url, "换掉的是地址的主人，token 与路径原样");
        assert_eq!(
            forwarded(&fake),
            vec![("127.0.0.1".to_string(), port)],
            "转发目标就是运行记录里的地址"
        );
    }

    #[tokio::test]
    async fn local_instance_log_redacts_a_ready_url_while_readiness_keeps_the_token() {
        let dir = std::env::temp_dir().join(format!("dsh-ready-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fixture.log");
        let file = Arc::new(Mutex::new(std::fs::File::create(&path).unwrap()));
        let line = format!("dsh web: {READY_URL}");
        log_line(&file, &line).await;
        assert_eq!(url_in(&line).as_deref(), Some(READY_URL));
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(stored.contains("dsh web: http://127.0.0.1:3080/"));
        assert!(!stored.contains(READY_TOKEN));
        drop(file);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_forward_that_will_not_come_up_costs_only_the_address() {
        let fake = FakeTransport::new().answering(FakeAnswer::fail(
            crate::ssh::HostErrorKind::Unreachable,
            "ssh: connect to host zjq_aliyun port 22: Connection refused",
        ));
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let remote_url = format!("http://127.0.0.1:{}/?token={READY_TOKEN}", free_port());

        assert!(
            local_address_for(&state, "i-remote", &remote_run().host, &remote_url)
                .await
                .is_none(),
        );
    }

    #[tokio::test]
    async fn a_local_instance_opens_at_its_own_address_without_a_forward() {
        let fake = FakeTransport::new();
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let url = format!("http://127.0.0.1:{}/?token={READY_TOKEN}", free_port());
        state.running.lock().await.insert(
            "i-local".into(),
            RunningInstance {
                home_id: "h1".into(),
                local_pid: None,
                fixed_port: None,
                kill: Arc::new(Notify::new()),
                profile: "web".into(),
                url: Some(url.clone()),
                adopted: None,
                remote: None,
            },
        );

        assert_eq!(reachable_url_for(&state, "i-local").await.unwrap(), url);
        assert!(
            forwarded(&fake).is_empty(),
            "本机不需要转发：{:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn the_status_of_a_remote_instance_carries_both_addresses() {
        let remote_url = format!("http://127.0.0.1:{}/?token={READY_TOKEN}", free_port());
        let local_url = format!("http://127.0.0.1:41000/?token={READY_TOKEN}");
        let state = app_state(
            vec![remote_home("host-server")],
            vec![remote_instance("host-server", None)],
        );
        let mut run = remote_run();
        run.remote_url = Some(remote_url.clone());
        state.running.lock().await.insert(
            "i-remote".into(),
            RunningInstance {
                home_id: "h1".into(),
                local_pid: None,
                fixed_port: None,
                kill: Arc::new(Notify::new()),
                profile: "web".into(),
                url: Some(local_url.clone()),
                adopted: None,
                remote: Some(run),
            },
        );

        let statuses = list_statuses(&state).await;

        let status = statuses.iter().find(|s| s.id == "i-remote").unwrap();
        assert_eq!(status.url.as_deref(), Some(local_url.as_str()));
        assert_eq!(status.remote_url.as_deref(), Some(remote_url.as_str()));
    }

    #[tokio::test]
    async fn an_open_instance_without_an_address_finds_it_in_the_process_own_output() {
        let printed = format!("dsh web: {READY_URL}\n");
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"path":"/tmp/dsh-market-restart.out.log","data":"{}"}}"#,
                base64_of(&printed)
            ))))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"exists":false,"data":"{}"}}"#,
                base64_of("")
            ))))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"status":303,"cookie":"{REMOTE_COOKIE}"}}"#
            ))))
            .answering(FakeAnswer::failed(2, "远端没有这个文件：running.json"))
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::Done);
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        state.running.lock().await.insert(
            "i-remote".into(),
            RunningInstance {
                home_id: "h1".into(),
                local_pid: None,
                fixed_port: None,
                kill: Arc::new(Notify::new()),
                profile: "web".into(),
                url: None,
                adopted: None,
                remote: Some(remote_run()),
            },
        );

        let opened = reachable_url_for(&state, "i-remote").await.unwrap();

        assert_eq!(
            opened.split('/').nth(3),
            READY_URL.split('/').nth(3),
            "打开的是那台机器上真正在听的那个地址"
        );
        assert!(opened.contains(&format!("token={READY_TOKEN}")), "{opened}");
        let targets = forwarded(&fake);
        assert!(!targets.is_empty(), "打开之前要建转发");
        assert!(
            targets
                .iter()
                .all(|target| target == &("127.0.0.1".to_string(), 3080)),
            "转发目标就是找回的地址：{targets:?}"
        );
        let written = fake
            .calls()
            .into_iter()
            .find_map(|call| match call {
                FakeCall::WriteFile(path, bytes) => Some((path, bytes)),
                _ => None,
            })
            .expect("找回的地址要写进那台机器的运行记录");
        assert_eq!(written.0, format!("{REMOTE_DATA}/running.json"));
        let record = String::from_utf8(written.1).unwrap();
        assert!(
            record.contains(READY_TOKEN),
            "记录里要带上启动 token：{record}"
        );
        assert!(
            record.contains("\"pid\": 4242"),
            "记录要指向这个进程：{record}"
        );
    }

    #[tokio::test]
    async fn a_surviving_instance_recovers_its_private_readiness_address() {
        let fake = remote_address_recovery_answers(READY_URL).answering(FakeAnswer::Done);
        let (state, run) = remote_address_recovery_state(&fake);

        let found = reachable_url_for(&state, "i-remote").await.unwrap();

        assert!(found.contains(READY_TOKEN));
        assert_eq!(forwarded(&fake).len(), 1);
        let written = last_write_of(&fake, &format!("{REMOTE_DATA}/running.json"));
        let records: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(records["i-remote"]["pid"], run.pid);
        assert_eq!(records["i-remote"]["token"], READY_TOKEN);
        let entry = state.running.lock().await;
        let entry = entry.get("i-remote").unwrap();
        assert_eq!(
            entry.remote.as_ref().unwrap().remote_url.as_deref(),
            Some(READY_URL)
        );
        assert_eq!(entry.url.as_deref(), Some(found.as_str()));
    }

    fn remote_address_recovery_answers(ready_url: &str) -> Arc<FakeTransport> {
        use base64::Engine as _;
        use sha2::{Digest, Sha256};

        let parsed = reqwest::Url::parse(ready_url).unwrap();
        let digest = Sha256::digest(parsed.authority());
        let name = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"path":null,"data":"","ready":"{}"}}"#,
                base64_of(ready_url)
            ))))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"exists":true,"data":"{}"}}"#,
                base64_of("dsh web: http://127.0.0.1:3080/[已隐藏]\n")
            ))))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"status":303,"cookie":"dsh-auth-{name}=v1.payload.sig"}}"#
            ))))
            .answering(FakeAnswer::failed(2, "远端没有这个文件：running.json"))
            .answering(FakeAnswer::Done)
    }

    fn remote_address_recovery_state(fake: &Arc<FakeTransport>) -> (AppState, RemoteRun) {
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        let run = remote_run();
        state.running.try_lock().unwrap().insert(
            "i-remote".into(),
            RunningInstance {
                home_id: "h1".into(),
                local_pid: None,
                fixed_port: None,
                kill: Arc::new(Notify::new()),
                profile: "web".into(),
                url: None,
                adopted: None,
                remote: Some(run.clone()),
            },
        );
        (state, run)
    }

    #[tokio::test]
    async fn opening_a_recovered_remote_address_reports_the_first_forward_failure() {
        for (answer, clue) in [
            (
                FakeAnswer::fail(crate::ssh::HostErrorKind::Auth, "Permission denied"),
                "Permission denied",
            ),
            (
                FakeAnswer::failed(
                    255,
                    "mux_client_read_packet: read header failed: Operation timed out",
                ),
                "timed out",
            ),
            (
                FakeAnswer::failed(
                    255,
                    "mux_client_read_packet: read header failed: Broken pipe",
                ),
                "Broken pipe",
            ),
        ] {
            let fake = remote_address_recovery_answers(READY_URL)
                .answering(answer)
                .answering(FakeAnswer::Done);
            let (state, _) = remote_address_recovery_state(&fake);

            let error = reachable_url_for(&state, "i-remote").await.unwrap_err();

            assert!(error.contains(clue), "{error}");
            assert_eq!(forwarded(&fake).len(), 1);
            let running = state.running.lock().await;
            let entry = &running["i-remote"];
            assert_eq!(
                entry.remote.as_ref().unwrap().remote_url.as_deref(),
                Some(READY_URL)
            );
            assert_eq!(entry.url, None);
        }
    }

    #[tokio::test]
    async fn opening_a_recovered_remote_address_stops_after_three_bind_conflicts() {
        let ready_url = format!("http://127.0.0.1:{}/?token={READY_TOKEN}", free_port());
        let fake = remote_address_recovery_answers(&ready_url);
        let pauses: Vec<_> = (0..3)
            .map(|_| {
                let entered = Arc::new(Notify::new());
                let release = Arc::new(Notify::new());
                fake.answering(FakeAnswer::Paused {
                    entered: entered.clone(),
                    release: release.clone(),
                    answer: Box::new(FakeAnswer::failed(
                        255,
                        "mux_client_forward: forwarding request failed: Port forwarding failed",
                    )),
                });
                (entered, release)
            })
            .collect();
        fake.answering(FakeAnswer::Done);
        let (state, _) = remote_address_recovery_state(&fake);

        let (result, _listeners) = tokio::join!(reachable_url_for(&state, "i-remote"), async {
            let mut listeners = Vec::new();
            for (index, (entered, release)) in pauses.into_iter().enumerate() {
                tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
                    .await
                    .unwrap();
                let port = fake
                    .calls()
                    .into_iter()
                    .filter_map(|call| match call {
                        FakeCall::OpenForward { forward, .. } => Some(forward.local_port),
                        _ => None,
                    })
                    .nth(index)
                    .unwrap();
                listeners.push(TcpListener::bind(("127.0.0.1", port)).unwrap());
                release.notify_one();
            }
            listeners
        });

        let error = result.unwrap_err();
        assert!(error.contains("已尝试 3 次"), "{error}");
        assert_eq!(forwarded(&fake).len(), 3);
    }

    #[tokio::test]
    async fn an_instance_whose_address_cannot_be_found_says_so_instead_of_not_running() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(r#"{"path":null,"data":""}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"exists":false,"data":""}"#)));
        let state = AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        };
        state.running.lock().await.insert(
            "i-remote".into(),
            RunningInstance {
                home_id: "h1".into(),
                local_pid: None,
                fixed_port: None,
                kill: Arc::new(Notify::new()),
                profile: "web".into(),
                url: None,
                adopted: None,
                remote: Some(remote_run()),
            },
        );

        let err = reachable_url_for(&state, "i-remote").await.unwrap_err();

        assert!(err.contains("不知道它的地址"), "{err}");
        assert!(!err.contains("未在运行"), "它明明在跑：{err}");
        assert!(
            forwarded(&fake).is_empty(),
            "没有地址就没有转发：{:?}",
            fake.calls()
        );
    }

    #[test]
    fn installing_a_remote_entry_respects_the_pid_it_replaces() {
        let entry_for = |pid: i32, profile: &str| {
            let mut run = remote_run();
            run.pid = pid;
            RunningInstance {
                home_id: "h1".into(),
                local_pid: None,
                fixed_port: None,
                kill: Arc::new(Notify::new()),
                profile: profile.to_string(),
                url: None,
                adopted: None,
                remote: Some(run),
            }
        };

        let mut running = std::collections::HashMap::new();
        assert!(
            install_remote_entry(&mut running, "i-remote", entry_for(4343, "web"), None),
            "空槽位上的认领要装进去"
        );
        assert!(
            !install_remote_entry(&mut running, "i-remote", entry_for(4444, "bot"), None),
            "已经有条目时不能再装一条"
        );
        assert!(
            install_remote_entry(&mut running, "i-remote", entry_for(4444, "web"), Some(4343)),
            "后继进程替换的是那个已经消失的 pid"
        );
        assert_eq!(
            running["i-remote"].remote.as_ref().map(|run| run.pid),
            Some(4444)
        );
        assert!(
            !install_remote_entry(&mut running, "i-remote", entry_for(5555, "web"), Some(4343)),
            "pid 对不上说明这条已经被别人接管，不能再改"
        );
    }

    #[test]
    fn a_remote_successor_replaces_only_the_entry_whose_pid_is_gone() {
        let mut run = remote_run();
        run.pid = 4242;
        let entry = RunningInstance {
            home_id: "h1".into(),
            local_pid: None,
            fixed_port: None,
            kill: Arc::new(Notify::new()),
            profile: "web".into(),
            url: None,
            adopted: None,
            remote: Some(run),
        };
        assert!(can_adopt_remote_entry(Some(&entry), Some(4242)));
        assert!(!can_adopt_remote_entry(Some(&entry), Some(999)));
        assert!(!can_adopt_remote_entry(Some(&entry), None));
        assert!(can_adopt_remote_entry(None, None));
        assert!(
            !can_adopt_remote_entry(None, Some(4242)),
            "用户已经停止之后不要再把它拉回运行中"
        );
    }

    #[tokio::test]
    async fn launcher_exit_waits_for_local_cleanup_and_leaves_remote_running() {
        let state = app_state(Vec::new(), Vec::new());
        let local_kill = Arc::new(Notify::new());
        let remote_kill = Arc::new(Notify::new());
        let mut local = running_entry("h1", "web", None);
        local.kill = local_kill.clone();
        let mut remote = running_entry("h2", "web", None);
        remote.kill = remote_kill.clone();
        remote.remote = Some(remote_run());
        {
            let mut running = state.running.lock().await;
            running.insert("i-local".into(), local);
            running.insert("i-remote".into(), remote);
        }

        assert!(state.lifecycle.begin_shutdown());
        let shutdown = kill_all(&state);
        tokio::pin!(shutdown);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut shutdown)
                .await
                .is_err()
        );
        assert!(!state.lifecycle.shutdown_finished());
        tokio::time::timeout(std::time::Duration::from_millis(300), local_kill.notified())
            .await
            .expect("本机进程应收到停止通知");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), remote_kill.notified())
                .await
                .is_err()
        );
        state.running.lock().await.remove("i-local");
        tokio::time::timeout(std::time::Duration::from_secs(1), shutdown)
            .await
            .expect("本机进程确认消失后可以退出");
        assert!(state.lifecycle.shutdown_finished());
        assert!(state.running.lock().await.contains_key("i-remote"));
        assert!(lock_lifecycle(&state).await.is_err());
    }

    #[tokio::test]
    async fn a_start_waiting_for_deletion_reads_the_committed_config() {
        let app = tauri::test::mock_app();
        app.manage(app_state(vec![home("h1")], vec![instance("i1", "h1")]));
        let state = app.state::<AppState>();
        let guard = lock_lifecycle(&state).await.unwrap();
        let start = start_instance_process(app.handle(), &state, "i1", "web");
        tokio::pin!(start);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut start)
                .await
                .is_err()
        );
        stop_instance_for_removal(app.handle(), &state, crate::config::LOCAL_HOST_ID, "i1")
            .await
            .unwrap();
        state.config.lock().unwrap().instances.clear();
        drop(guard);
        assert_eq!(start.await.unwrap_err(), "实例不存在");
        assert!(state.running.lock().await.is_empty());
    }

    #[test]
    fn local_launch_passes_the_pinned_port_before_profile_materialization() {
        let dir = LifecycleFixture::new();
        let home_path = dir.0.join("home");
        std::fs::create_dir(&home_path).unwrap();
        let version = dir.local_version();
        let node = dir.0.join("node");
        let port = local_web_port(Some(&home_path), "web", Some(3080)).unwrap();
        let command = crate::launch::instance_command(&node, &version.dir, "web", port).unwrap();
        let command = command.as_std();
        let bin = version_bin(&version.dir);
        assert_eq!(command.get_program(), node.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                bin.as_os_str(),
                "--profile".as_ref(),
                "web".as_ref(),
                "--port".as_ref(),
                "3080".as_ref()
            ]
        );
        assert!(!home_path.join("profiles/web/package.json").exists());
    }

    #[tokio::test]
    async fn local_start_rejects_a_fixed_port_reserved_by_another_running_instance() {
        let dir = LifecycleFixture::new();
        let mut owner = instance("i-local-owner", "h1");
        owner.port = Some(free_port());
        let second = DshInstance {
            id: "i-local-second".into(),
            ..owner.clone()
        };
        let home = crate::config::DshHome {
            path: dir.0.join("home"),
            ..home("h1")
        };
        let mut state = app_state(vec![home], vec![owner.clone(), second.clone()]);
        state.data_dir = dir.0.clone();
        state.config_path = dir.0.join("config.json");
        state
            .config
            .lock()
            .unwrap()
            .versions
            .push(dir.local_version());
        let mut running_owner = running_entry("h1", "web", None);
        running_owner.fixed_port = owner.port;
        state
            .running
            .lock()
            .await
            .insert(owner.id.clone(), running_owner);
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let conflict = start_instance_process(app.handle(), &state, &second.id, "web")
            .await
            .unwrap_err();
        assert!(conflict.contains(&owner.id), "{conflict}");
        assert_eq!(state.running.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn local_fixed_port_with_an_unbindable_listen_address_refuses_to_start() {
        let dir = LifecycleFixture::new();
        let (state, inst) = dir.fixed_port_state(
            free_port(),
            Some("192.0.2.1"),
            "#!/bin/sh\ntouch \"$DSH_HOME/started\"\n",
        );
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();

        let error = start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .expect_err("地址无法绑定时应停止启动");

        assert!(error.contains("无法确认端口状态"), "{error}");
        assert!(error.contains("192.0.2.1"), "{error}");
        assert!(
            error.contains(&std::io::Error::from_raw_os_error(libc::EADDRNOTAVAIL).to_string()),
            "{error}"
        );
        assert!(state.running.lock().await.is_empty());
        assert!(!dir.0.join("home/started").exists());
    }

    #[tokio::test]
    async fn local_fixed_port_refuses_to_start_if_the_managed_port_cannot_be_updated() {
        use std::os::unix::fs::PermissionsExt;

        let dir = LifecycleFixture::new();
        let old_port = free_port();
        let (mut state, mut inst) = dir.fixed_port_state(
            old_port,
            Some("127.0.0.1"),
            "#!/bin/sh\ntouch \"$DSH_HOME/started\"\n",
        );
        inst.port = Some(free_port());
        state.config.get_mut().unwrap().instances[0].port = inst.port;
        let patch = dir.0.join("home/profiles/web/cordis.patch.yml");
        std::fs::set_permissions(&patch, std::fs::Permissions::from_mode(0o400)).unwrap();
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();

        let error = start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap_err();

        assert!(error.contains("无法确认端口状态"), "{error}");
        assert!(
            error.contains(&format!("监听端口 {}", inst.port.unwrap())),
            "{error}"
        );
        assert!(error.contains("cordis.patch.yml"), "{error}");
        assert!(state.running.lock().await.is_empty());
        assert!(!dir.0.join("home/started").exists());
    }

    #[tokio::test]
    async fn local_fixed_port_reports_a_listen_conflict_after_successful_precheck() {
        use tauri::Listener;

        let dir = LifecycleFixture::new();
        let port = free_port();
        let (state, inst) = dir.fixed_port_state(
            port,
            None,
            &format!(
                "#!/bin/sh\nwhile [ ! -f \"$DSH_HOME/continue\" ]; do sleep 0.05; done\n\
                 echo 'Error: listen EADDRINUSE: address already in use 127.0.0.1:{port}' >&2\n\
                 exec /bin/sleep 20\n"
            ),
        );
        let app = tauri::test::mock_app();
        app.manage(state);
        let closed = Arc::new(Notify::new());
        let observed = closed.clone();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            if status.state == InstanceState::Exited {
                observed.notify_one();
            }
        });
        let state = app.state::<AppState>();
        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();
        let _conflict = TcpListener::bind(("127.0.0.1", port)).unwrap();
        std::fs::write(dir.0.join("home/continue"), "").unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), closed.notified())
            .await
            .expect("DSH 的监听冲突应使这次启动失败，即使子进程还活着");
        assert!(state.running.lock().await.is_empty());
        let log = std::fs::read_to_string(dir.0.join("logs/local-fixed.log")).unwrap();
        assert!(
            log.contains(&format!("本机端口 127.0.0.1:{port} 已被占用")),
            "{log}"
        );
    }

    #[tokio::test]
    async fn local_fixed_port_never_adopts_the_launcher_as_its_own_instance() {
        let dir = LifecycleFixture::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (state, inst) =
            dir.fixed_port_state(port, None, "#!/bin/sh\ntouch \"$DSH_HOME/started\"\n");
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();

        let error = start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap_err();

        assert!(
            error.contains(&format!("本机端口 127.0.0.1:{port} 已被占用")),
            "{error}"
        );
        assert!(state.running.lock().await.is_empty());
        assert!(!dir.0.join("home/started").exists());
    }

    #[tokio::test]
    async fn local_fixed_wildcard_reports_a_specific_listener_after_a_bind_conflict() {
        let dir = LifecycleFixture::new();
        let port = free_port();
        let (state, inst) = dir.fixed_port_state(
            port,
            Some("0.0.0.0"),
            &format!(
                "#!/bin/sh\nwhile [ ! -f \"$DSH_HOME/continue\" ]; do sleep 0.05; done\n\
                 echo 'Error: listen EADDRINUSE: address already in use 0.0.0.0:{port}' >&2\n\
                 exec /bin/sleep 20\n"
            ),
        );
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();

        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();
        let listener = listen_as_dsh(format!("127.0.0.1:{port}").parse().unwrap()).await;
        std::fs::write(dir.0.join("home/continue"), "").unwrap();

        dir.wait_for_log(&format!(
            "本机端口 0.0.0.0:{port} 已被占用（pid {}",
            listener.id().unwrap()
        ))
        .await;
        let log = std::fs::read_to_string(dir.0.join("logs/local-fixed.log")).unwrap();
        assert!(
            log.contains("node") || log.contains("dsh-test-listener"),
            "{log}"
        );
    }

    #[tokio::test]
    async fn local_fixed_port_reports_available_after_exit_without_restarting() {
        let dir = LifecycleFixture::new();
        let port = free_port();
        let (state, inst) = dir.fixed_port_state(
            port,
            None,
            "#!/bin/sh\nprintf 'start\\n' >> \"$DSH_HOME/starts\"\nexit 17\n",
        );
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();

        dir.wait_for_log(&format!("本机端口 127.0.0.1:{port} 当前空闲"))
            .await;

        assert_eq!(
            std::fs::read_to_string(dir.0.join("home/starts")).unwrap(),
            "start\n"
        );
        assert!(state.running.lock().await.is_empty());
    }

    #[tokio::test]
    async fn local_fixed_port_start_waits_for_the_default_address_to_listen() {
        use tauri::Listener;

        let dir = LifecycleFixture::new();
        let other_address = TcpListener::bind("[::1]:0").unwrap();
        let port = other_address.local_addr().unwrap().port();
        let (state, inst) = dir.fixed_port_state(port, None, "#!/bin/sh\nnode \"$@\"\n");
        let bin = version_bin(&state.config.lock().unwrap().versions[0].dir);
        std::fs::write(&bin, format!(r#"
const fs = require('node:fs');
const net = require('node:net');
console.log('dsh web: http://[::1]:{port}/?token=foreign-listener');
const wrong = net.createServer().listen(0, '127.0.0.1', () => {{
  console.log(`dsh web: http://127.0.0.1:${{wrong.address().port}}/?token=wrong-port`);
  fs.writeFileSync(process.env.DSH_HOME + '/early-addresses', '');
}});
const poll = setInterval(() => {{
  if (process.ppid === 1 || fs.existsSync(process.env.DSH_HOME + '/exit')) process.exit(0);
  if (!fs.existsSync(process.env.DSH_HOME + '/continue')) return;
  fs.unlinkSync(process.env.DSH_HOME + '/continue');
  net.createServer().listen({port}, '127.0.0.1', () => console.log('dsh web: http://127.0.0.1:{port}/'));
}}, 10);
"#)).unwrap();
        let app = tauri::test::mock_app();
        app.manage(state);
        let ready = Arc::new(Notify::new());
        let observed = ready.clone();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            if status.state == InstanceState::Running {
                observed.notify_one();
            }
        });
        let state = app.state::<AppState>();
        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();
        dir.wait_for_log("dsh web: http://[::1]:").await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !dir.0.join("home/early-addresses").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), ready.notified())
                .await
                .is_err()
        );
        assert_eq!(
            list_statuses(&state).await[0].state,
            InstanceState::Starting
        );
        std::fs::write(dir.0.join("home/continue"), "").unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(3), ready.notified())
            .await
            .unwrap();

        assert_eq!(list_statuses(&state).await[0].state, InstanceState::Running);
        assert_eq!(
            list_statuses(&state).await[0].url.as_deref(),
            Some(format!("http://127.0.0.1:{port}/").as_str())
        );
        assert!(TcpListener::bind(("127.0.0.1", port)).is_err());
        std::fs::write(dir.0.join("home/exit"), "").unwrap();
        stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn local_fixed_port_adopts_the_verified_dsh_at_the_profile_address() {
        let dir = LifecycleFixture::new();
        let other_address = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = other_address.local_addr().unwrap().port();
        let (state, inst) = dir.fixed_port_state(
            port,
            Some("::1"),
            "#!/bin/sh\ntouch \"$DSH_HOME/started\"\n",
        );
        let mut external = listen_as_dsh(format!("[::1]:{port}").parse().unwrap()).await;
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();

        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();

        let running = state.running.lock().await;
        let adopted = running[&inst.id].adopted.as_ref().unwrap();
        assert_eq!(adopted.pid, external.id().unwrap() as i32);
        assert_eq!(
            running[&inst.id].url.as_deref(),
            Some(format!("http://[::1]:{port}").as_str())
        );
        assert!(!dir.0.join("home/started").exists());
        drop(running);
        external.kill().await.unwrap();
        stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn local_fixed_port_adopts_a_verified_successor_after_exit() {
        use tauri::Listener;

        let dir = LifecycleFixture::new();
        let (state, inst) = dir.before_local_replacement();
        let port = inst.port.unwrap();
        let app = tauri::test::mock_app();
        app.manage(state);
        let adopted = Arc::new(Notify::new());
        let observed = adopted.clone();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            if status.state == InstanceState::Running {
                observed.notify_one();
            }
        });
        let state = app.state::<AppState>();
        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();
        let mut successor = listen_as_dsh(format!("127.0.0.1:{port}").parse().unwrap()).await;
        std::fs::write(dir.0.join("home/continue"), "").unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(4), adopted.notified())
            .await
            .unwrap();

        assert_eq!(
            state.running.lock().await[&inst.id]
                .adopted
                .as_ref()
                .unwrap()
                .pid,
            successor.id().unwrap() as i32
        );
        successor.kill().await.unwrap();
        stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn local_fixed_port_after_exit_refuses_a_successor_owned_by_another_instance() {
        let dir = LifecycleFixture::new();
        let (state, inst) = dir.before_local_replacement();
        let port = inst.port.unwrap();
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();
        let external = listen_as_dsh(format!("127.0.0.1:{port}").parse().unwrap()).await;
        let mut owner = running_entry("h1", "web", None);
        owner.local_pid = external.id().map(|pid| pid as i32);
        state.running.lock().await.insert("other".into(), owner);
        std::fs::write(dir.0.join("home/continue"), "").unwrap();

        dir.wait_for_log(&format!("端口 {port} 已由实例「other」使用"))
            .await;

        assert!(!state.running.lock().await.contains_key(&inst.id));
    }

    #[tokio::test]
    async fn local_fixed_port_after_exit_reports_an_unknown_bind_state() {
        let dir = LifecycleFixture::new();
        let (state, inst) = dir.before_local_replacement();
        let port = inst.port.unwrap();
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();
        let address = format!("192.0.2.1:{port}");
        std::fs::write(
            dir.0.join("home/profiles/web/cordis.patch.yml"),
            "- id: webserver\n  config:\n    host: '192.0.2.1'\n",
        )
        .unwrap();
        std::fs::write(dir.0.join("home/continue"), "").unwrap();

        dir.wait_for_log(&format!(
            "无法确认端口状态（{address}）：{}",
            std::io::Error::from_raw_os_error(libc::EADDRNOTAVAIL)
        ))
        .await;
        assert!(state.running.lock().await.is_empty());
    }

    #[tokio::test]
    async fn local_fixed_takeover_does_not_send_a_stored_token_to_another_address() {
        let dir = LifecycleFixture::new();
        let foreign = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = foreign.local_addr().unwrap().port();
        let mut external = listen_as_dsh(format!("[::1]:{port}").parse().unwrap()).await;
        let (state, inst) = dir.fixed_port_state(port, Some("::1"), "#!/bin/sh\nexit 1\n");
        remember_url(
            &state.data_dir,
            &inst.id,
            &format!("http://127.0.0.1:{port}/?token=old-token"),
            "web",
        );
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();

        let (adopted, request) = tokio::join!(
            start_instance_process(app.handle(), &state, &inst.id, "web"),
            async {
                tokio::time::timeout(std::time::Duration::from_secs(1), foreign.accept()).await
            },
        );

        adopted.unwrap();
        assert!(
            request.is_err(),
            "the stored URL pointed at the other listener"
        );
        assert_eq!(
            reachable_url_for(&state, &inst.id).await.unwrap(),
            format!("http://[::1]:{port}")
        );
        external.kill().await.unwrap();
        stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_surviving_local_random_port_authenticates_once_at_its_recorded_endpoint() {
        let dir = LifecycleFixture::new();
        let (mut state, inst) =
            dir.fixed_port_state(free_port(), Some("localhost"), "#!/bin/sh\nexit 1\n");
        state.config.get_mut().unwrap().instances[0].port = None;
        let requests = dir.0.join("requests");
        let mut dsh = Command::new("node")
            .args([
                "-e",
                r#"
process.title = 'dsh-test-listener';
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const server = require('node:http').createServer((request, response) => {
  fs.appendFileSync(process.argv[1], request.url + '\n');
  const digest = createHash('sha256').update(request.headers.host).digest('base64url');
  response.writeHead(303, { 'Set-Cookie': `dsh-auth-${digest}=valid`, Location: '/' });
  response.end();
});
server.listen(0, '127.0.0.1', () => console.log(server.address().port));
"#,
            ])
            .arg(&requests)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(dsh.stdout.take().unwrap()).lines();
        let port = tokio::time::timeout(std::time::Duration::from_secs(3), output.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let url = format!("http://localhost:{port}/?token=remembered-token");
        remember_url(&state.data_dir, &inst.id, &url, "web");
        let app = tauri::test::mock_app();
        app.manage(state);

        adopt_surviving_instances(app.handle()).await;

        let state = app.state::<AppState>();
        assert_eq!(reachable_url_for(&state, &inst.id).await.unwrap(), url);
        assert_eq!(
            std::fs::read_to_string(requests).unwrap(),
            "/?token=remembered-token\n"
        );
        dsh.kill().await.unwrap();
        stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .unwrap();
    }

    async fn listen_as_dsh(address: SocketAddr) -> tokio::process::Child {
        let script = r#"
process.title = 'dsh-test-listener';
require('node:net').createServer().listen(Number(process.argv[1]), process.argv[2], () => console.log('listening'));
"#;
        let mut child = Command::new("node")
            .args([
                "-e",
                script,
                &address.port().to_string(),
                &address.ip().to_string(),
            ])
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = tokio::time::timeout(std::time::Duration::from_secs(3), lines.next_line())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.as_deref(), Some("listening"));
        child
    }

    #[tokio::test]
    async fn launcher_exit_reaps_the_child_from_its_explicit_node_binding() {
        use std::os::unix::fs::PermissionsExt;

        let dir = LifecycleFixture::new();
        let node = dir.0.join("node");
        std::fs::write(&node, "#!/bin/sh\nexec /bin/sleep 20\n").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = crate::config::DshHome {
            path: dir.0.join("home"),
            ..home("h1")
        };
        std::fs::create_dir(&home.path).unwrap();
        let inst = instance("i-local-shutdown", "h1");
        let mut state = app_state(vec![home], vec![inst.clone()]);
        state.data_dir = dir.0.clone();
        state.config_path = dir.0.join("config.json");
        {
            let mut cfg = state.config.lock().unwrap();
            cfg.versions.push(dir.local_version());
            let host = &mut cfg.hosts[0];
            host.toolchain_overrides.node = Some(node.clone());
            host.toolchain.node = Some(crate::config::BoundTool {
                path: node.clone(),
                version: "22.0.0".into(),
            });
        }
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        assert_eq!(
            crate::runtime::node_for_spawn_checked(&state)
                .await
                .unwrap(),
            node
        );
        start_instance_process(app.handle(), &state, &inst.id, "web")
            .await
            .unwrap();

        let pid = state.running.lock().await[&inst.id].local_pid.unwrap();
        assert!(state.lifecycle.begin_shutdown());
        kill_all(&state).await;
        assert!(!pid_alive(pid), "退出前应确认测试子进程已收回");
    }

    #[tokio::test]
    async fn local_adoption_cannot_share_a_pid_even_on_another_port() {
        let first = instance("owner", "h1");
        let second = instance("candidate", "h1");
        let state = app_state(vec![home("h1")], vec![first.clone(), second.clone()]);
        let pid = 4242;
        let mut existing = running_entry(&first.home_id, "web", None);
        existing.local_pid = Some(pid);
        existing.fixed_port = Some(3080);
        state
            .running
            .lock()
            .await
            .insert(first.id.clone(), existing);
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let _lifecycle = lock_lifecycle(&state).await.unwrap();
        let owner = PortOwner {
            pid,
            command: "dsh".into(),
            args: String::new(),
            started_at: Some(12),
        };
        let error = adopt_external_process(
            app.handle(),
            &state,
            &second,
            "web",
            "127.0.0.1:3081".parse().unwrap(),
            owner,
        )
        .await
        .unwrap_err();
        assert!(error.contains(&first.id), "{error}");
        let running = state.running.lock().await;
        assert_eq!(running.len(), 1);
        assert!(running.contains_key(&first.id));
    }

    #[tokio::test]
    async fn late_stdout_cannot_overwrite_the_new_run_or_publish_running() {
        use tauri::Listener;

        let dir = LifecycleFixture::new();
        let mut state = app_state(Vec::new(), Vec::new());
        state.data_dir = dir.0.clone();
        let new_entry = running_entry("h1", "web", None);
        let new_identity = new_entry.kill.clone();
        let stale_identity = Arc::new(Notify::new());
        state
            .running
            .lock()
            .await
            .insert("fixture".into(), new_entry);
        let app = tauri::test::mock_app();
        app.manage(state);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = events.clone();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            captured.lock().unwrap().push(status.url);
        });
        let state = app.state::<AppState>();
        let url = "http://127.0.0.1:10001/?token=new";
        assert!(
            publish_local_ready(
                app.handle(),
                &state,
                "fixture",
                &new_identity,
                "web",
                url.into()
            )
            .await
        );
        assert!(
            !publish_local_ready(
                app.handle(),
                &state,
                "fixture",
                &stale_identity,
                "web",
                "http://127.0.0.1:10002/?token=old".into()
            )
            .await
        );
        assert_eq!(
            state.running.lock().await["fixture"].url.as_deref(),
            Some(url)
        );
        assert_eq!(recall_url(&dir.0, "fixture").as_deref(), Some(url));
        assert_eq!(*events.lock().unwrap(), [Some(url.into())]);
    }

    struct LifecycleFixture(PathBuf);

    impl LifecycleFixture {
        fn new() -> Self {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../tmp")
                .join(format!("lifecycle-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn local_version(&self) -> DshVersion {
            let dir = self.0.join("version");
            let bin = version_bin(&dir);
            std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
            std::fs::write(bin, "// fixture\n").unwrap();
            DshVersion {
                id: "v1".into(),
                version: "1.0.0".into(),
                dir,
                host_id: crate::config::LOCAL_HOST_ID.into(),
            }
        }

        fn fixed_port_state(
            &self,
            port: u16,
            listen_host: Option<&str>,
            node_script: &str,
        ) -> (AppState, DshInstance) {
            use std::os::unix::fs::PermissionsExt;

            let node = self.0.join("node");
            std::fs::write(&node, node_script).unwrap();
            std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o700)).unwrap();
            let home = crate::config::DshHome {
                path: self.0.join("home"),
                ..home("h1")
            };
            let profile = home.path.join("profiles/web");
            std::fs::create_dir_all(&profile).unwrap();
            if let Some(listen_host) = listen_host {
                std::fs::write(
                    profile.join("cordis.patch.yml"),
                    format!("# --- remote-web-ui lan-bind block (managed - do not edit) ---\n- id: webserver\n  config:\n    host: '{listen_host}'\n    port: {port}\n# --- end remote-web-ui lan-bind block ---\n"),
                )
                .unwrap();
            }
            let inst = DshInstance {
                port: Some(port),
                ..instance("local-fixed", "h1")
            };
            let mut state = app_state(vec![home], vec![inst.clone()]);
            state.data_dir = self.0.clone();
            state.config_path = self.0.join("config.json");
            {
                let mut cfg = state.config.lock().unwrap();
                cfg.versions.push(self.local_version());
                let host = &mut cfg.hosts[0];
                host.toolchain_overrides.node = Some(node.clone());
                host.toolchain.node = Some(crate::config::BoundTool {
                    path: node,
                    version: "22.0.0".into(),
                });
            }
            (state, inst)
        }

        fn before_local_replacement(&self) -> (AppState, DshInstance) {
            self.fixed_port_state(
                free_port(),
                None,
                "#!/bin/sh\nwhile [ ! -f \"$DSH_HOME/continue\" ]; do sleep 0.05; done\nexit 17\n",
            )
        }

        async fn wait_for_log(&self, message: &str) {
            let log = self.0.join("logs/local-fixed.log");
            tokio::time::timeout(std::time::Duration::from_secs(9), async {
                loop {
                    if std::fs::read_to_string(&log).is_ok_and(|text| text.contains(message)) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "没有报告 {message:?}，日志是 {:?}",
                    std::fs::read_to_string(&log)
                )
            });
        }
    }

    impl Drop for LifecycleFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const REMOTE_COOKIE: &str =
        "dsh-auth-VPhEEcLKeqRDBoBalzN2Nm7CnfxKhLE00pKIDWxt1sw=v1.payload.sig";

    fn transport_state(fake: &std::sync::Arc<FakeTransport>) -> AppState {
        AppState {
            host_transport: fake.clone(),
            ..app_state(Vec::new(), Vec::new())
        }
    }

    fn record_doc(url: Option<&str>) -> String {
        serde_json::json!({
            "i-remote": {
                "url": url,
                "token": READY_TOKEN,
                "profile": "web",
                "pid": 4242,
                "started_at": 117384720,
            }
        })
        .to_string()
    }

    fn record_answer(url: Option<&str>) -> FakeAnswer {
        FakeAnswer::stdout(crate::remote::testing::file_stdout(
            record_doc(url).as_bytes(),
        ))
    }

    fn occupied_answer(pid: u32, command: &str) -> FakeAnswer {
        FakeAnswer::stdout(marked(&format!(
            r#"{{"occupied":true,"pid":{pid},"command":"{command}","args":""}}"#
        )))
    }

    fn occupied_answer_with_args(pid: u32, command: &str, args: &str) -> FakeAnswer {
        FakeAnswer::stdout(marked(&format!(
            r#"{{"occupied":true,"pid":{pid},"command":"{command}","args":"{args}"}}"#
        )))
    }

    fn npm_dsh_args() -> &'static str {
        "/home/demo/.local/share/dsh-launcher/versions/0.2.1-rc.2/node_modules/@deepseek-ai/dsh/lib/bin.js --profile web --port 3099 --no-open"
    }

    fn remote_case(
        fake: &std::sync::Arc<FakeTransport>,
        host_id: &str,
        port: Option<u16>,
    ) -> (AppState, DshInstance, Host) {
        let state = remote_app_state(
            fake.clone(),
            remote_host(host_id),
            remote_instance(host_id, port),
        );
        let cfg = state.config.lock().unwrap().clone();
        let inst = cfg.instances[0].clone();
        let host = cfg.hosts.iter().find(|h| h.id == host_id).unwrap().clone();
        (state, inst, host)
    }

    #[tokio::test]
    async fn a_blocked_remote_successor_probe_leaves_local_stop_available() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(
                crate::remote::testing::tail_stdout_after_exit("", 0),
            ))
            .answering(FakeAnswer::Paused {
                entered: entered.clone(),
                release: release.clone(),
                answer: Box::new(FakeAnswer::fail(
                    crate::ssh::HostErrorKind::Unreachable,
                    "fixture offline",
                )),
            });
        let (state, remote, host) = remote_case(&fake, "host-blocked-successor", Some(3080));
        state
            .config
            .lock()
            .unwrap()
            .instances
            .push(instance("local", "local-home"));
        let (target, data_dir) = remote_parts(&host, &state.data_dir).unwrap();
        let run = RemoteRun::of(&host, target, data_dir, &remote.id, 4242, Some(117384720));
        let mut entry = running_entry(&remote.home_id, "web", None);
        entry.fixed_port = remote.port;
        entry.remote = Some(run.clone());
        state.running.lock().await.insert(remote.id.clone(), entry);
        use tauri::Listener;
        let app = tauri::test::mock_app();
        let unreachable = Arc::new(Notify::new());
        let signal = unreachable.clone();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            if status.state == InstanceState::Unreachable {
                signal.notify_one();
            }
        });
        app.manage(state);
        let state = app.state::<AppState>();
        follow_remote_instance(app.handle(), &remote.id, "web", run, 0);
        let timeout = std::time::Duration::from_secs(1);
        tokio::time::timeout(timeout, entered.notified())
            .await
            .unwrap();
        let local_stop = tokio::time::timeout(
            timeout,
            stop_instance_process(app.handle(), &state, "local"),
        )
        .await;
        release.notify_one();
        local_stop.expect("本机停止不应等待远端探测返回").unwrap();
        tokio::time::timeout(timeout, unreachable.notified())
            .await
            .unwrap();
        tokio::time::timeout(
            timeout,
            stop_instance_process(app.handle(), &state, "local"),
        )
        .await
        .expect("远端重试等待也不应阻塞本机")
        .unwrap();
    }

    #[tokio::test]
    async fn remote_initial_scan_drops_its_result_when_the_binding_changes() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let fake = FakeTransport::new()
            .answering(FakeAnswer::Paused {
                entered: entered.clone(),
                release: release.clone(),
                answer: Box::new(FakeAnswer::failed(2, "没有夹具运行记录")),
            })
            .answering(occupied_answer_with_args(4242, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)));
        let (state, remote, host) = remote_case(&fake, "host-blocked-scan", Some(3080));
        state
            .config
            .lock()
            .unwrap()
            .instances
            .push(instance("local", "local-home"));
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let mutate = async {
            let timeout = std::time::Duration::from_secs(1);
            tokio::time::timeout(timeout, entered.notified())
                .await
                .unwrap();
            tokio::time::timeout(
                timeout,
                stop_instance_process(app.handle(), &state, "local"),
            )
            .await
            .expect("远端初扫不应阻塞本机")
            .unwrap();
            let _lifecycle = lock_lifecycle(&state).await.unwrap();
            state.config.lock().unwrap().instances[0].port = Some(3081);
            release.notify_one();
        };
        tokio::join!(
            settle_remote_instance(app.handle(), &state, &remote, &host),
            mutate
        );
        assert!(state.running.lock().await.is_empty());
        assert_eq!(fake.calls().len(), 3);
    }

    #[tokio::test]
    async fn a_late_successor_probe_cannot_report_on_a_replacement_run() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let fake = FakeTransport::new().answering(FakeAnswer::Paused {
            entered: entered.clone(),
            release: release.clone(),
            answer: Box::new(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "fixture offline",
            )),
        });
        let (state, remote, host) = remote_case(&fake, "host-replaced-during-probe", Some(3080));
        let (target, data_dir) = remote_parts(&host, &state.data_dir).unwrap();
        let run = RemoteRun::of(&host, target, data_dir, &remote.id, 4242, Some(117384720));
        let mut old = running_entry(&remote.home_id, "web", None);
        old.fixed_port = remote.port;
        old.remote = Some(run.clone());
        state.running.lock().await.insert(remote.id.clone(), old);
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let replace = async {
            tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
                .await
                .unwrap();
            let _lifecycle = lock_lifecycle(&state).await.unwrap();
            let mut new = running_entry(&remote.home_id, "web", None);
            new.remote = Some(RemoteRun {
                pid: 4343,
                started_at: Some(117384721),
                ..run.clone()
            });
            state.running.lock().await.insert(remote.id.clone(), new);
            release.notify_one();
        };
        let (retry, _) = tokio::join!(
            reconcile_remote_exit(app.handle(), &state, &remote.id, &run),
            replace
        );
        assert!(!retry);
        assert!(state.host_unreachable_reason(&host.id).is_none());
        assert_eq!(
            state.running.lock().await[&remote.id]
                .remote
                .as_ref()
                .unwrap()
                .pid,
            4343
        );
    }

    #[tokio::test]
    async fn explicit_stop_and_removal_propagate_an_unreachable_initial_scan() {
        let fake = FakeTransport::new();
        for _ in 0..2 {
            fake.answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "模拟连接失败",
            ));
        }
        let (state, inst, host) = remote_case(&fake, "host-stop-unreachable", None);
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        begin_remote_scan(&state);
        let reason = stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .unwrap_err();
        assert!(reason.contains("模拟连接失败"), "{reason}");
        let _lifecycle = lock_lifecycle(&state).await.unwrap();
        let reason = stop_instance_for_removal(app.handle(), &state, &host.id, &inst.id)
            .await
            .unwrap_err();
        assert!(reason.contains("模拟连接失败"), "{reason}");
        assert!(current_instance(&state, &inst.id).unwrap().is_some());
        assert_eq!(
            list_statuses(&state).await[0].state,
            InstanceState::Unreachable
        );
        assert_eq!(fake.calls().len(), 2);
    }

    #[tokio::test]
    async fn a_random_port_process_before_readiness_is_checked_by_its_recorded_start_time() {
        let fake = FakeTransport::new()
            .answering(record_answer(None))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)))
            .answering(record_answer(None))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":null}"#)));
        let (state, inst, host) = remote_case(&fake, "host-pending-ready", None);
        assert!(matches!(
            check_remote_instance(&state, &inst, &host).await,
            RemoteVerdict::Running {
                pid: 4242,
                started_at: Some(117384720),
                url: None,
                ..
            }
        ));
        assert!(matches!(
            check_remote_instance(&state, &inst, &host).await,
            RemoteVerdict::Unreachable(_)
        ));
    }

    #[tokio::test]
    async fn a_gone_remote_process_without_a_url_is_stopped() {
        let fake = FakeTransport::new()
            .answering(record_answer(None))
            .answering(FakeAnswer::stdout(marked(
                r#"{"started_at":null,"gone":true}"#,
            )));
        let (state, inst, host) = remote_case(&fake, "host-gone-before-ready", None);

        assert_eq!(
            check_remote_instance(&state, &inst, &host).await,
            RemoteVerdict::Stopped
        );
    }

    #[tokio::test]
    async fn a_remote_log_failure_before_readiness_reports_the_verified_exit() {
        use tauri::Listener;

        let fake = FakeTransport::new()
            .answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::RemoteCommand,
                "fixture log unreadable",
            ))
            .answering(FakeAnswer::stdout(marked(
                r#"{"started_at":null,"gone":true}"#,
            )))
            .answering(record_answer(None))
            .answering(FakeAnswer::Done);
        let (state, inst, host) = remote_case(&fake, "host-log-gone", None);
        let run = RemoteRun::of(
            &host,
            crate::ssh::RemoteHost::of(&host, &state.data_dir).unwrap(),
            PathBuf::from(REMOTE_DATA),
            &inst.id,
            4242,
            Some(117384720),
        );
        let mut entry = running_entry(&inst.home_id, "web", None);
        entry.remote = Some(run.clone());
        state.running.lock().await.insert(inst.id.clone(), entry);
        let app = tauri::test::mock_app();
        app.manage(state);
        let exited = Arc::new(Notify::new());
        let received = exited.clone();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            if status.state == InstanceState::Exited {
                received.notify_one();
            }
        });

        follow_remote_instance(app.handle(), &inst.id, "web", run, 0);

        tokio::time::timeout(std::time::Duration::from_secs(2), exited.notified())
            .await
            .expect("an unreadable log must not conceal a verified exit");
        let state = app.state::<AppState>();
        assert!(!state.running.lock().await.contains_key(&inst.id));
        assert!(state.host_unreachable_reason(&host.id).is_none());
    }

    #[tokio::test]
    async fn a_remote_auth_probe_error_hides_credentials_from_both_urls() {
        let url = "http://fixture-user:fixture-password@127.0.0.1:3080/?token=fixture-token";
        let fake = FakeTransport::new()
            .answering(record_answer(Some(url)))
            .answering(occupied_answer(4242, "dsh"))
            .answering(FakeAnswer::fail(crate::ssh::HostErrorKind::Timeout, url));
        let (state, inst, host) = remote_case(&fake, "host-auth-redaction", None);

        let RemoteVerdict::Unreachable(reason) = check_remote_instance(&state, &inst, &host).await
        else {
            panic!("the auth probe should fail");
        };
        assert!(reason.contains("127.0.0.1:3080"));
        for secret in [
            "fixture-user",
            "fixture-password",
            "fixture-token",
            "?token=",
        ] {
            assert!(!reason.contains(secret));
        }
    }

    #[tokio::test]
    async fn a_remote_alias_cannot_adopt_or_stop_a_process_claimed_on_disk() {
        let fake = FakeTransport::new();
        for _ in 0..3 {
            fake.answering(record_answer(None))
                .answering(occupied_answer(4242, "dsh"))
                .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)));
        }
        let (state, mut inst, host) = remote_case(&fake, "host-persisted-owner", Some(3080));
        inst.id = "alias".into();
        state.config.lock().unwrap().instances.push(inst.clone());
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();

        assert_eq!(
            settle_remote_instance(app.handle(), &state, &inst, &host).await,
            InstanceState::Stopped
        );
        assert!(state.running.lock().await.is_empty());
        assert!(stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .is_err());
        let _lifecycle = lock_lifecycle(&state).await.unwrap();
        assert!(
            stop_instance_for_removal(app.handle(), &state, &host.id, &inst.id)
                .await
                .is_err()
        );
        assert_eq!(fake.calls().len(), 9);
    }

    #[tokio::test]
    async fn removal_refuses_an_unclaimed_local_dsh_listener() {
        let dir = LifecycleFixture::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut inst = instance("unclaimed", "h1");
        inst.port = Some(listener.local_addr().unwrap().port());
        let state = AppState {
            data_dir: dir.0.clone(),
            ..app_state(vec![home("h1")], vec![inst.clone()])
        };
        assert!(looks_like_dsh(
            &process_field(std::process::id() as i32, "comm")
                .await
                .unwrap(),
            &process_field(std::process::id() as i32, "args")
                .await
                .unwrap(),
        ));
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let _lifecycle = lock_lifecycle(&state).await.unwrap();

        let error = stop_instance_for_removal(app.handle(), &state, &inst.host_id, &inst.id)
            .await
            .unwrap_err();
        assert!(error.contains("无法确认"), "{error}");
        assert!(
            tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn stop_confirms_a_recorded_process_even_before_it_prints_a_random_port() {
        let fake = FakeTransport::new()
            .answering(record_answer(None))
            .answering(FakeAnswer::stdout(marked(
                r#"{"outcome":"stopped","started_at":117384720}"#,
            )))
            .answering(record_answer(None))
            .answering(FakeAnswer::Done);
        let (state, inst, host) = remote_case(&fake, "host-stop-before-ready", None);
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let _lifecycle = lock_lifecycle(&state).await.unwrap();
        stop_instance_for_removal(app.handle(), &state, &host.id, &inst.id)
            .await
            .unwrap();
        assert!(
            matches!(&fake.calls()[1], FakeCall::Run(script) if script.contains("dsh_started=117384720"))
        );
        assert!(list_statuses(&state).await.is_empty());
        assert_eq!(
            state.host_status(&host.id).unwrap().state,
            crate::config::HostState::Reachable
        );
    }

    #[tokio::test]
    async fn a_remote_start_finishes_its_starting_status_after_preflight_errors() {
        use tauri::Listener;

        let fake = FakeTransport::new()
            .answering(FakeAnswer::failed(2, "无运行记录"))
            .answering(occupied_answer(731, "fixture"))
            .answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "模拟连接失败",
            ));
        let (mut state, _, _) = remote_case(&fake, "host-start-fail", Some(3080));
        state.config.get_mut().unwrap().instances[0].id = format!("test-{}", uuid::Uuid::new_v4());
        let id = state.config.get_mut().unwrap().instances[0].id.clone();
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = events.clone();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            captured.lock().unwrap().push(status.state);
        });
        assert!(start_instance_process(app.handle(), &state, &id, "web")
            .await
            .is_err());
        assert!(start_instance_process(app.handle(), &state, &id, "web")
            .await
            .is_err());
        assert_eq!(
            *events.lock().unwrap(),
            [
                InstanceState::Starting,
                InstanceState::Stopped,
                InstanceState::Starting,
                InstanceState::Unreachable,
            ]
        );
        assert!(state.running.lock().await.is_empty());
        assert!(state.lifecycle.gate.try_lock().is_ok());
    }

    #[tokio::test]
    async fn remote_stop_checks_the_original_target_after_the_recorded_process_is_gone() {
        let no_record = || FakeAnswer::failed(2, "无运行记录");
        let fake = FakeTransport::new()
            .answering(no_record())
            .answering(FakeAnswer::stdout(marked(r#"{"outcome":"gone"}"#)))
            .answering(occupied_answer_with_args(4343, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384721}"#)))
            .answering(no_record())
            .answering(FakeAnswer::stdout(marked(r#"{"outcome":"stopped"}"#)))
            .answering(FakeAnswer::stdout(marked(
                r#"{"occupied":false,"pid":null,"command":"","args":""}"#,
            )))
            .answering(no_record());
        let (state, inst, host) = remote_case(&fake, "host-stop-target", Some(3080));
        let mut entry = running_entry(&inst.home_id, "web", None);
        entry.fixed_port = Some(3080);
        let original = crate::ssh::RemoteHost {
            id: host.id.clone(),
            target: "fixture-original".into(),
            socket: PathBuf::from("/fixture/original"),
        };
        entry.remote = Some(RemoteRun::of(
            &host,
            original.clone(),
            PathBuf::from(REMOTE_DATA),
            &inst.id,
            4242,
            Some(117384720),
        ));
        state.running.lock().await.insert(inst.id.clone(), entry);
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .unwrap();
        assert_ne!(host.ssh_target, original.target);
        assert_eq!(fake.run_targets(), vec![original.target; 8]);
        assert!(matches!(
            &fake.calls()[5],
            FakeCall::Run(script)
                if script.contains("dsh_pid=4343") && script.contains("dsh_started=117384721")
        ));
        assert!(!state.running.lock().await.contains_key(&inst.id));
    }

    #[tokio::test]
    async fn a_replacement_listener_with_no_pid_does_not_mark_the_host_unreachable() {
        let fake = FakeTransport::new()
            .answering(record_answer(None))
            .answering(FakeAnswer::stdout(marked(r#"{"outcome":"stopped"}"#)))
            .answering(FakeAnswer::stdout(marked(
                r#"{"occupied":true,"pid":null,"command":"","args":""}"#,
            )));
        let (state, inst, host) = remote_case(&fake, "host-stop-hidden-pid", Some(3080));
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let _lifecycle = lock_lifecycle(&state).await.unwrap();

        let error = stop_instance_for_removal(app.handle(), &state, &host.id, &inst.id)
            .await
            .unwrap_err();
        assert!(error.contains("有监听进程，无法核对"), "{error}");
        assert_eq!(fake.calls().len(), 3);
        assert_eq!(
            state.host_status(&host.id).unwrap().state,
            crate::config::HostState::Reachable
        );
    }

    #[tokio::test]
    async fn stopping_an_unclaimed_alias_never_signals_the_instances_current_owner() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::failed(2, "无运行记录"))
            .answering(occupied_answer_with_args(4242, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)));
        let (state, inst, host) = remote_case(&fake, "host-stop-owner", Some(3080));
        let mut owner = running_entry(&inst.home_id, "web", None);
        owner.remote = Some(RemoteRun::of(
            &host,
            crate::ssh::RemoteHost::of(&host, &state.data_dir).unwrap(),
            PathBuf::from(REMOTE_DATA),
            "owner",
            4242,
            Some(117384720),
        ));
        state.running.lock().await.insert("owner".into(), owner);
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let error = stop_instance_process(app.handle(), &state, &inst.id)
            .await
            .unwrap_err();
        assert!(error.contains("另一个实例"), "{error}");
        assert_eq!(fake.calls().len(), 3);
        assert!(state.running.lock().await.contains_key("owner"));
        assert!(state.host_unreachable_reason(&host.id).is_none());
    }

    #[test]
    fn remote_process_ownership_is_unique_for_the_same_target_and_start_time() {
        let mut running = std::collections::HashMap::new();
        let entry_for = |run| {
            let mut entry = running_entry("h1", "web", None);
            entry.remote = Some(run);
            entry
        };
        let run = remote_run();
        assert!(install_remote_entry(
            &mut running,
            "first",
            entry_for(run.clone()),
            None
        ));
        let mut alias = run.clone();
        alias.host_id = "alias".into();
        alias.host.id = "alias".into();
        assert!(!install_remote_entry(
            &mut running,
            "second",
            entry_for(alias),
            None
        ));

        let mut reused = run.clone();
        reused.started_at = Some(run.started_at.unwrap() + 1);
        assert!(install_remote_entry(
            &mut running,
            "reused-pid",
            entry_for(reused),
            None
        ));
        let mut other = run;
        other.host.target = "fixture-other".into();
        assert!(install_remote_entry(
            &mut running,
            "other-machine",
            entry_for(other),
            None
        ));
    }

    #[tokio::test]
    async fn remote_restart_cannot_stop_a_replacement_owned_by_another_instance() {
        let fake = FakeTransport::new()
            .answering(occupied_answer_with_args(4343, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384721}"#)));
        let state = transport_state(&fake);
        let run = remote_run();
        let mut entry = running_entry("h1", "web", None);
        entry.remote = Some(RemoteRun {
            pid: 4343,
            started_at: Some(117384721),
            ..run.clone()
        });
        state.running.lock().await.insert("other".into(), entry);

        assert!(stop_remote_replacements(&state, "first", &run, Some(3080))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(fake.calls().len(), 2);
    }

    #[tokio::test]
    async fn a_remote_replacement_claimed_only_on_disk_is_never_signalled() {
        let fake = FakeTransport::new()
            .answering(occupied_answer_with_args(4242, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)))
            .answering(record_answer(None));
        let state = transport_state(&fake);
        let run = RemoteRun {
            pid: 4100,
            ..remote_run()
        };

        assert!(stop_remote_replacements(&state, "first", &run, Some(3080))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(fake.calls().len(), 3);
    }

    #[tokio::test]
    async fn a_local_adoption_with_a_reused_pid_never_signals_the_new_process() {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap() as i32;
        let actual = local_start_time(pid).unwrap();
        let state = app_state(Vec::new(), Vec::new());
        state
            .lifecycle
            .local_adoptions
            .lock()
            .unwrap()
            .insert("old".into(), actual - 1);

        assert_eq!(signal_local_adoption(&state, "old", pid).unwrap(), None);
        assert!(child.try_wait().unwrap().is_none());
        child.kill().await.unwrap();
    }

    #[tokio::test]
    async fn a_remote_stop_signals_the_group_and_confirms_before_reporting_stopped() {
        let fake = FakeTransport::new().answering(FakeAnswer::stdout(marked(
            r#"{"outcome":"stopped","started_at":117384720}"#,
        )));
        let state = transport_state(&fake);

        let outcome = stop_remote_run(&state, &remote_run()).await;

        assert_eq!(outcome, RemoteStop::Stopped);
        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "核对、发信号、等它走是同一趟：{calls:?}");
        match &calls[0] {
            FakeCall::Run(script) => {
                assert!(script.contains("kill -TERM -- \"-$dsh_pid\""), "{script}");
                assert!(script.contains("dsh_started=117384720"), "{script}");
            }
            other => panic!("停止要发的是那一段脚本：{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_pid_whose_start_time_does_not_match_is_never_signalled() {
        let fake = FakeTransport::new().answering(FakeAnswer::stdout(marked(
            r#"{"outcome":"reused","started_at":999}"#,
        )));
        let state = transport_state(&fake);

        let outcome = stop_remote_run(&state, &remote_run()).await;

        match outcome {
            RemoteStop::Reused(reason) => assert!(reason.contains("复用"), "{reason}"),
            other => panic!("一个被复用的 pid 不能当成我们的进程：{other:?}"),
        }
        let script = match &fake.calls()[0] {
            FakeCall::Run(script) => script.clone(),
            other => panic!("{other:?}"),
        };
        let check = script.find("dsh_current\" != \"$dsh_started\"").unwrap();
        let signal = script.find("kill -TERM").unwrap();
        assert!(check < signal, "核对要在发信号之前：{script}");
    }

    #[tokio::test]
    async fn a_machine_that_does_not_answer_makes_the_stop_unreachable_not_stopped() {
        let fake = FakeTransport::new().answering(FakeAnswer::fail(
            crate::ssh::HostErrorKind::Unreachable,
            "ssh 连不上",
        ));
        let state = transport_state(&fake);

        let outcome = stop_remote_run(&state, &remote_run()).await;

        assert!(matches!(outcome, RemoteStop::Unreachable(_)), "{outcome:?}");
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| matches!(call, FakeCall::StopGroup(_))),
            "问不到那台机器时不能盲发信号：{:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn a_pinned_port_with_a_dsh_like_listener_is_adopted() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::failed(2, "远端没有这个文件：running.json"))
            .answering(occupied_answer_with_args(4242, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)));
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, host) = remote_case(&fake, &host_id, Some(3080));

        let verdict = check_remote_instance(&state, &inst, &host).await;

        match verdict {
            RemoteVerdict::Running {
                pid,
                started_at,
                url,
                ..
            } => {
                assert_eq!(pid, 4242, "认领的 pid 来自那台机器的端口占用者");
                assert_eq!(started_at, Some(117384720), "顺手记下它的启动时间");
                assert_eq!(url, None, "钉死端口不要求有 token");
            }
            other => panic!("钉死的端口上有 DSH 样的进程就该认领：{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_pinned_port_with_a_single_file_dsh_is_adopted_too() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::failed(2, "远端没有这个文件：running.json"))
            .answering(occupied_answer_with_args(
                4242,
                "MainThread",
                "/home/demo/.local/share/dsh-launcher/versions/0.2.1-rc.2/\
                 node_modules/@deepseek-ai/dsh/lib/bin.js --profile web --port 3099 --no-open",
            ))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)));
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, host) = remote_case(&fake, &host_id, Some(3080));

        let verdict = check_remote_instance(&state, &inst, &host).await;

        match verdict {
            RemoteVerdict::Running { pid, .. } => assert_eq!(pid, 4242),
            other => panic!("命令行说明它是 DSH 就该认领：{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_restarted_remote_instance_is_found_on_its_pinned_port() {
        let printed = format!("dsh web: {READY_URL}\n");
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(
                r#"{"occupied":false,"pid":null,"command":"","args":""}"#,
            )))
            .answering(occupied_answer_with_args(4343, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384999}"#)))
            .answering(FakeAnswer::failed(2, "无运行记录"))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"path":"/tmp/dsh-market-restart.out.log","data":"{}"}}"#,
                base64_of(&printed)
            ))))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"exists":false,"data":"{}"}}"#,
                base64_of("")
            ))))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"status":303,"cookie":"{REMOTE_COOKIE}"}}"#
            ))));
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, host) = remote_case(&fake, &host_id, Some(3080));
        let mut gone = remote_run();
        gone.host_id = host.id.clone();
        gone.pid = 4242;
        gone.remote_url = Some(READY_URL.to_string());

        let found = await_remote_successor(&state, &inst, &host, &gone)
            .await
            .expect("那台机器要回答");

        let (pid, started_at, url) = found.expect("重生的进程要被找到");
        assert_eq!(pid, 4343, "认领的是新 pid，不是已经消失的那个");
        assert_eq!(started_at, Some(117384999));
        assert_eq!(url.as_deref(), Some(READY_URL), "新进程打印的地址要带回来");
    }

    #[tokio::test]
    async fn a_successor_probe_that_cannot_ask_the_machine_says_unknown() {
        let fake = FakeTransport::new().answering(FakeAnswer::fail(
            crate::ssh::HostErrorKind::Unreachable,
            "ssh 连不上",
        ));
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, host) = remote_case(&fake, &host_id, Some(3080));
        let mut gone = remote_run();
        gone.host_id = host.id.clone();
        gone.pid = 4242;

        let result = await_remote_successor(&state, &inst, &host, &gone).await;

        assert!(
            result.is_err(),
            "问不到那台机器时不能把「没有后继」当成结论：{result:?}"
        );
    }

    #[tokio::test]
    async fn a_pinned_port_held_by_something_else_names_the_occupant() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::failed(2, "远端没有这个文件：running.json"))
            .answering(occupied_answer(731, "nginx"));
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, host) = remote_case(&fake, &host_id, Some(3080));

        let verdict = check_remote_instance(&state, &inst, &host).await;

        assert_eq!(
            verdict,
            RemoteVerdict::Occupied {
                pid: Some(731),
                command: "nginx".to_string()
            }
        );
    }

    #[tokio::test]
    async fn a_random_port_is_adopted_when_the_recorded_token_is_accepted_there() {
        let fake = FakeTransport::new()
            .answering(record_answer(Some(READY_URL)))
            .answering(occupied_answer_with_args(4242, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"status":303,"cookie":"{REMOTE_COOKIE}"}}"#
            ))))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)));
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, host) = remote_case(&fake, &host_id, None);

        let verdict = check_remote_instance(&state, &inst, &host).await;

        match verdict {
            RemoteVerdict::Running { pid, url, .. } => {
                assert_eq!(pid, 4242);
                assert_eq!(url.as_deref(), Some(READY_URL), "token 活着，接口就能管它");
            }
            other => panic!("token 被接受就该认领：{other:?}"),
        }
        let scripts: Vec<String> = fake
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                FakeCall::Run(script) => Some(script),
                _ => None,
            })
            .collect();
        assert!(
            scripts
                .iter()
                .any(|script| script.contains("curl") && script.contains(READY_TOKEN)),
            "认证必须在跑着它的那台机器上做：{scripts:?}"
        );
    }

    #[tokio::test]
    async fn a_random_port_whose_token_is_refused_is_not_adopted() {
        let fake = FakeTransport::new()
            .answering(record_answer(Some(READY_URL)))
            .answering(occupied_answer_with_args(4242, "node", npm_dsh_args()))
            .answering(FakeAnswer::stdout(marked(
                r#"{"status":401,"cookie":null}"#,
            )));
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, host) = remote_case(&fake, &host_id, None);

        let verdict = check_remote_instance(&state, &inst, &host).await;

        assert_eq!(verdict, RemoteVerdict::Stopped);
    }

    #[tokio::test]
    async fn an_instance_on_a_machine_that_cannot_be_asked_is_unreachable() {
        let fake = FakeTransport::new().answering(FakeAnswer::fail(
            crate::ssh::HostErrorKind::Timeout,
            "ssh 在 30 秒内没有返回",
        ));
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, host) = remote_case(&fake, &host_id, Some(3080));

        let verdict = check_remote_instance(&state, &inst, &host).await;

        assert!(
            matches!(verdict, RemoteVerdict::Unreachable(_)),
            "{verdict:?}"
        );
    }

    #[tokio::test]
    async fn a_machine_whose_data_directory_is_not_settled_says_how_to_settle_it() {
        let fake = FakeTransport::new();
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let (state, inst, mut host) = remote_case(&fake, &host_id, Some(3080));
        host.data_dir = Some(PathBuf::from("~/dsh"));

        let verdict = check_remote_instance(&state, &inst, &host).await;

        match verdict {
            RemoteVerdict::Unreachable(reason) => {
                assert!(
                    reason.contains("~/dsh"),
                    "理由要说出现在记的是什么：{reason}"
                );
                assert!(reason.contains("测试连接"), "理由还要说怎么办：{reason}");
            }
            other => panic!("远端启动器数据目录没 settle 就没法问那台机器：{other:?}"),
        }
        assert!(
            fake.calls().is_empty(),
            "literal 波浪号不能拿去问那台机器：{:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn an_instance_whose_machine_has_not_been_asked_yet_is_not_stopped() {
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let state = remote_app_state(
            FakeTransport::new(),
            remote_host(&host_id),
            remote_instance(&host_id, Some(3080)),
        );
        begin_remote_scan(&state);

        let statuses = list_statuses(&state).await;

        assert_eq!(statuses.len(), 1, "{statuses:?}");
        assert_eq!(statuses[0].id, "i-remote");
        assert_eq!(
            statuses[0].state,
            InstanceState::Starting,
            "还没查不等于已停止"
        );
    }

    #[tokio::test]
    async fn instances_of_an_unreachable_host_read_as_unreachable() {
        let host_id = format!("host-{}", uuid::Uuid::new_v4());
        let state = remote_app_state(
            FakeTransport::new(),
            remote_host(&host_id),
            remote_instance(&host_id, Some(3080)),
        );

        finish_remote_scan(&state, &host_id);
        state.set_host_status(&host_id, HostStatus::unreachable("ssh 连不上"));
        let statuses = list_statuses(&state).await;
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        assert_eq!(statuses[0].state, InstanceState::Unreachable);

        let mut run = remote_run();
        run.host_id = host_id.clone();
        state.running.lock().await.insert(
            "i-remote".to_string(),
            RunningInstance {
                home_id: "h1".into(),
                local_pid: None,
                fixed_port: None,
                kill: Arc::new(Notify::new()),
                profile: "web".into(),
                url: Some(READY_URL.into()),
                adopted: None,
                remote: Some(run),
            },
        );
        let statuses = list_statuses(&state).await;
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        assert_eq!(
            statuses[0].state,
            InstanceState::Unreachable,
            "{statuses:?}"
        );

        state.set_host_status(&host_id, HostStatus::reachable());
        let statuses = list_statuses(&state).await;
        assert_eq!(statuses[0].state, InstanceState::Running, "{statuses:?}");
        assert_eq!(statuses[0].url.as_deref(), Some(READY_URL));
    }

    #[tokio::test]
    async fn a_ready_remote_instance_republishes_its_status_after_reconnection() {
        use tauri::Listener;

        let fake = FakeTransport::new();
        let (state, inst, host) = remote_case(&fake, "host-server", Some(3080));
        let mut entry = running_entry(&inst.home_id, "web", Some(READY_URL));
        entry.remote = Some(RemoteRun {
            remote_url: Some(READY_URL.into()),
            ..remote_run()
        });
        state.running.lock().await.insert(inst.id.clone(), entry);
        state.set_host_status(&host.id, HostStatus::unreachable("SSH timed out"));
        assert_eq!(
            list_statuses(&state).await[0].state,
            InstanceState::Unreachable
        );

        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<AppState>();
        let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.listen(STATUS_EVENT, move |event| {
            let status: InstanceStatus = serde_json::from_str(event.payload()).unwrap();
            send.send(status).unwrap();
        });

        state.set_host_status(&host.id, HostStatus::reachable());
        scan_remote_host(app.handle(), &host.id).await;
        let after_scan = events.try_recv();
        settle_remote_instance(app.handle(), &state, &inst, &host).await;
        let after_retry = events.try_recv();

        for (path, event) in [("自动恢复", after_scan), ("手动重试", after_retry)] {
            let status = event.expect(path);
            assert_eq!(status.id, inst.id);
            assert_eq!(status.state, InstanceState::Running);
            assert_eq!(status.url.as_deref(), Some(READY_URL));
            assert_eq!(status.remote_url.as_deref(), Some(READY_URL));
        }
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn local_instances_keep_their_own_states() {
        let state = app_state(vec![home("h1")], vec![instance("i1", "h1")]);
        assert!(
            list_statuses(&state).await.is_empty(),
            "本机没有进程 = 已停止，这一档一直是「什么都不报」"
        );

        let state = app_state(vec![home("h1")], vec![instance("i1", "h1")]);
        state.running.lock().await.insert(
            "i1".to_string(),
            running_entry("h1", "web", Some("http://127.0.0.1:3088/?token=abc")),
        );
        let statuses = list_statuses(&state).await;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, InstanceState::Running);
    }

    fn instance(id: &str, home_id: &str) -> crate::config::DshInstance {
        crate::config::DshInstance {
            id: id.to_string(),
            name: id.to_string(),
            version_id: "v1".to_string(),
            home_id: home_id.to_string(),
            host_id: crate::config::LOCAL_HOST_ID.to_string(),
            env_overrides: Default::default(),
            default_profile: None,
            last_profile: None,
            icon: None,
            port: None,
        }
    }

    fn home(id: &str) -> crate::config::DshHome {
        crate::config::DshHome {
            id: id.to_string(),
            name: id.to_string(),
            path: std::path::PathBuf::from("/tmp/home"),
            host_id: crate::config::LOCAL_HOST_ID.to_string(),
        }
    }

    fn running_entry(home_id: &str, profile: &str, url: Option<&str>) -> RunningInstance {
        RunningInstance {
            home_id: home_id.into(),
            local_pid: None,
            fixed_port: None,
            kill: Arc::new(Notify::new()),
            profile: profile.to_string(),
            url: url.map(str::to_string),
            adopted: None,
            remote: None,
        }
    }

    #[test]
    fn remembered_urls_round_trip_and_forget() {
        let dir = std::env::temp_dir().join(format!("dsh-remembered-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(remembered_path(&dir));

        assert_eq!(recall_url(&dir, "i1"), None);
        remember_url(&dir, "i1", "http://127.0.0.1:3088/?token=abc", "web");
        remember_url(&dir, "i2", "http://127.0.0.1:3089/?token=def", "web");
        assert_eq!(
            recall_url(&dir, "i1").as_deref(),
            Some("http://127.0.0.1:3088/?token=abc")
        );
        assert_eq!(
            recall_url(&dir, "i2").as_deref(),
            Some("http://127.0.0.1:3089/?token=def")
        );

        forget_url(&dir, "i1");
        assert_eq!(recall_url(&dir, "i1"), None);
        assert!(
            recall_url(&dir, "i2").is_some(),
            "forget must be per instance"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manageable_url_requires_a_token() {
        let spawned = RunningEntry {
            id: "i1".to_string(),
            url: Some("http://127.0.0.1:1/?token=a".to_string()),
            remote_url: None,
            adopted: false,
            identity: Arc::default(),
        };
        assert!(manageable_url(&spawned).is_some());

        let adopted_with_token = RunningEntry {
            id: "i1".to_string(),
            url: Some("http://127.0.0.1:1/?token=a".to_string()),
            remote_url: None,
            adopted: true,
            identity: Arc::default(),
        };
        assert!(manageable_url(&adopted_with_token).is_some());

        let adopted_bare = RunningEntry {
            id: "i1".to_string(),
            url: Some("http://127.0.0.1:1".to_string()),
            remote_url: None,
            adopted: true,
            identity: Arc::default(),
        };
        assert!(manageable_url(&adopted_bare).is_none());

        let unknown = RunningEntry {
            id: "i2".to_string(),
            url: None,
            remote_url: None,
            adopted: false,
            identity: Arc::default(),
        };
        assert!(manageable_url(&unknown).is_none());
    }

    #[tokio::test]
    async fn running_for_profile_matches_home_and_profile() {
        let state = app_state(
            vec![home("h1"), home("h2")],
            vec![
                instance("i1", "h1"),
                instance("i2", "h1"),
                instance("i3", "h2"),
            ],
        );
        {
            let mut running = state.running.lock().await;
            running.insert(
                "i1".to_string(),
                running_entry("h1", "bot", Some("http://127.0.0.1:1/?token=a")),
            );
            running.insert(
                "i2".to_string(),
                running_entry("h1", "web", Some("http://127.0.0.1:2/?token=b")),
            );
            running.insert(
                "i3".to_string(),
                running_entry("h2", "web", Some("http://127.0.0.1:3/?token=c")),
            );
        }

        let hit = running_for_profile(&state, "h1", "web", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hit.url.as_deref(), Some("http://127.0.0.1:2/?token=b"));
        assert!(!hit.adopted);

        let other = running_for_profile(&state, "h2", "web", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(other.url.as_deref(), Some("http://127.0.0.1:3/?token=c"));

        assert!(running_for_profile(&state, "h1", "demo", None)
            .await
            .unwrap()
            .is_none());
        assert!(running_for_profile(&state, "nope", "web", None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn plugin_lookup_refuses_a_running_profile_from_the_previous_home() {
        let state = app_state(vec![home("h1"), home("h2")], vec![instance("i1", "h2")]);
        let entry = running_entry("h1", "web", Some("http://127.0.0.1:1/?token=fixture"));
        state.running.lock().await.insert("i1".into(), entry);
        assert!(running_for_profile(&state, "h2", "web", Some("i1"))
            .await
            .unwrap()
            .is_none());
        assert!(ensure_profile_not_running(&state, "h1", "web")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn the_running_profile_guard_checks_local_directory_spelling() {
        let dir = LifecycleFixture::new();
        let registered = crate::config::DshHome {
            path: dir.0.clone(),
            ..home("h1")
        };
        let active = dir.0.join("profiles").join("Web");
        std::fs::create_dir_all(&active).unwrap();
        let state = app_state(vec![registered], vec![instance("i1", "h1")]);
        state
            .running
            .lock()
            .await
            .insert("i1".into(), running_entry("h1", "Web", None));
        assert!(ensure_profile_not_running(&state, "h1", "Web")
            .await
            .is_err());
        let variant = dir.0.join("profiles").join("WEB");
        assert_eq!(
            ensure_profile_not_running(&state, "h1", "WEB")
                .await
                .is_err(),
            cfg!(target_os = "macos") && variant.is_dir()
        );
    }

    #[tokio::test]
    async fn running_for_profile_prefers_the_instance_the_user_came_from() {
        let state = app_state(
            vec![home("h1"), home("h2")],
            vec![
                instance("i1", "h1"),
                instance("i2", "h1"),
                instance("i9", "h2"),
            ],
        );
        {
            let mut running = state.running.lock().await;
            running.insert(
                "i1".to_string(),
                running_entry("h1", "web", Some("http://127.0.0.1:1/?token=a")),
            );
            running.insert(
                "i2".to_string(),
                running_entry("h1", "web", Some("http://127.0.0.1:2/?token=b")),
            );
            running.insert(
                "i9".to_string(),
                running_entry("h2", "web", Some("http://127.0.0.1:3/?token=c")),
            );
        }

        let first = running_for_profile(&state, "h1", "web", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.id, "i1");

        let preferred = running_for_profile(&state, "h1", "web", Some("i2"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(preferred.id, "i2");
        assert_eq!(
            preferred.url.as_deref(),
            Some("http://127.0.0.1:2/?token=b")
        );

        for ignored in ["nope", "i9"] {
            let hit = running_for_profile(&state, "h1", "web", Some(ignored))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(hit.id, "i1", "{ignored} must not change the answer");
        }
    }

    #[tokio::test]
    async fn running_for_profile_reports_adopted_instances() {
        let state = app_state(vec![home("h1")], vec![instance("i1", "h1")]);
        {
            let mut running = state.running.lock().await;
            running.insert(
                "i1".to_string(),
                running_entry("h1", "web", Some("http://127.0.0.1:3089")),
            );
            if let Some(entry) = running.get_mut("i1") {
                entry.adopted = Some(Adopted {
                    pid: 42,
                    port: 3089,
                    host: "127.0.0.1".to_string(),
                });
            }
        }
        let hit = running_for_profile(&state, "h1", "web", None)
            .await
            .unwrap()
            .unwrap();
        assert!(hit.adopted);
        assert_eq!(hit.url.as_deref(), Some("http://127.0.0.1:3089"));
    }
}
