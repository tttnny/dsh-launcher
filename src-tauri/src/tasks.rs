use crate::config::{new_id, Config, DshHome, DshInstance, DshVersion, Host};
use crate::AppState;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;

pub const TASK_PROGRESS_EVENT: &str = "task://progress";
pub const TASK_LOG_EVENT: &str = "task://log";

const MAX_LOG_LINES: usize = 1000;

const TERMINAL_LOG_LINES: usize = 50;

const MAX_FINISHED_TASKS: usize = 20;

const REMOTE_TAIL_WAIT_SECS: u64 = 10;

const REMOTE_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const REMOTE_STOP_TICK: std::time::Duration = std::time::Duration::from_millis(200);

const MAX_FOLLOW_TIMEOUTS: u32 = 2;
const FOLLOW_TIMEOUT_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Running,
    Done,
    Error,
    Cancelled,
}

#[derive(Clone, Debug, Serialize)]
pub struct TaskInfo {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub version: String,
    pub host_id: String,
    pub state: TaskState,
    pub percent: u32,
    pub created_at: i64,
    pub message: Option<String>,
    pub instance_id: Option<String>,
    pub instance_name: Option<String>,
    #[serde(skip)]
    pub reserved_home_path: Option<std::path::PathBuf>,
    #[serde(skip)]
    install_worker_active: bool,
    #[serde(skip)]
    instance_setup: Arc<Mutex<()>>,
    pub logs: Vec<String>,
    #[serde(skip)]
    pub child: Option<Arc<Mutex<Option<tokio::process::Child>>>>,
    #[serde(skip)]
    pub remote: Option<RemoteRun>,
}

impl TaskInfo {
    pub(crate) fn holds_install_slot(&self) -> bool {
        self.kind == "install-version" && self.install_worker_active
    }
}

#[derive(Clone, Debug)]
pub struct RemoteRun {
    pub host: crate::ssh::RemoteHost,
    pub pid: i32,
}

#[derive(Clone, Debug, Serialize)]
pub struct TaskProgress {
    pub id: String,
    pub state: TaskState,
    pub percent: u32,
    pub message: Option<String>,
    pub instance_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TaskLog {
    pub id: String,
    pub line: String,
}

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn valid_version_string(v: &str) -> bool {
    !v.is_empty()
        && v != "."
        && v != ".."
        && v.len() <= 64
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
}

pub(crate) async fn task_is_running(state: &State<'_, AppState>, task_id: &str) -> bool {
    let tasks = state.tasks.lock().await;
    tasks
        .get(task_id)
        .map(|t| t.state == TaskState::Running)
        .unwrap_or(false)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn start_install_version_task(
    app: AppHandle,
    state: State<'_, AppState>,
    version: String,
    host_id: Option<String>,
) -> Result<String, String> {
    let v = version.trim().to_string();
    start_create_instance_task(app, state, v.clone(), v, host_id).await
}

async fn start_create_instance_task<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    name: String,
    version: String,
    host_id: Option<String>,
) -> Result<String, String> {
    let name = name.trim().to_string();
    let version = version.trim().to_string();
    if name.is_empty() {
        return Err("实例名称不能为空".to_string());
    }
    if version.is_empty() {
        return Err("版本号不能为空".to_string());
    }
    if !valid_version_string(&version) {
        return Err(format!("版本号格式不合法: {version}"));
    }
    let _lifecycle = crate::process::lock_lifecycle(&state).await?;
    let (host, reserved_home_path) = {
        let cfg = state.config.lock().unwrap();
        let host = crate::config::resolve_host(&cfg, host_id.as_deref())?.clone();
        if cfg
            .instances
            .iter()
            .any(|i| i.name == name && i.host_id == host.id)
        {
            return Err("同名实例已存在".to_string());
        }
        let home_path = host.dedicated_home_path(&state.data_dir, &name)?;
        (host, home_path)
    };
    let task_label = if name == version {
        format!("下载 DSH {version} 并创建实例")
    } else {
        format!("下载 DSH {version} 并创建实例「{name}」")
    };

    let task_id = {
        let mut tasks = state.tasks.lock().await;
        let mut instance_setup = None;
        for task in tasks
            .values()
            .filter(|task| task.holds_install_slot() && task.host_id == host.id)
        {
            if task.version == version {
                return Err(format!(
                    "版本 {version} 的安装任务还在运行或收尾，请稍后重试"
                ));
            }
            if task.instance_name.as_deref() == Some(name.as_str()) {
                return Err("同名实例的下载任务已在进行中".to_string());
            }
            if task
                .reserved_home_path
                .as_ref()
                .is_some_and(|path| host.paths_equal(path, &reserved_home_path))
            {
                return Err("该 DSH_HOME 已被其他安装任务占用".to_string());
            }
            instance_setup.get_or_insert_with(|| task.instance_setup.clone());
        }
        let task = TaskInfo {
            id: new_id("t"),
            kind: "install-version".to_string(),
            label: task_label,
            version: version.clone(),
            host_id: host.id.clone(),
            state: TaskState::Running,
            percent: 0,
            created_at: now_millis(),
            message: None,
            instance_id: None,
            instance_name: Some(name.clone()),
            reserved_home_path: Some(reserved_home_path),
            install_worker_active: true,
            instance_setup: instance_setup.unwrap_or_default(),
            logs: Vec::new(),
            child: None,
            remote: None,
        };
        let id = task.id.clone();
        tasks.insert(id.clone(), task);
        id
    };
    emit_progress(&app, &task_id, TaskState::Running, 0, None, None);

    let worker_app = app.clone();
    let worker_task_id = task_id.clone();
    let worker_host = host.clone();
    let worker_name = name.clone();
    let worker_version = version.clone();
    tauri::async_runtime::spawn(async move {
        let state = worker_app.state::<AppState>();
        run_create_instance_task(
            &worker_app,
            &state,
            InstallRequest {
                task_id: &worker_task_id,
                name: &worker_name,
                version: &worker_version,
                reserved_home_path: None,
                host: &worker_host,
            },
            github_tag_exists,
        )
        .await;
    });

    Ok(task_id)
}

pub(crate) async fn finish_task<R: tauri::Runtime, T>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    result: Result<T, String>,
    on_done: impl FnOnce(&mut TaskInfo, T),
) {
    let mut tasks = state.tasks.lock().await;
    let terminal = {
        let Some(task) = tasks.get_mut(task_id) else {
            return;
        };
        task.install_worker_active = false;
        task.reserved_home_path = None;
        task.child = None;
        task.remote = None;
        if task.state == TaskState::Cancelled {
            if let Err(message) = &result {
                if message != "任务已取消" {
                    push_log_locked(task, message);
                    task.message = Some(crate::applog::redact_urls(message).into_owned());
                }
            }
            trim_terminal_log(task);
            prune_finished_tasks(&mut tasks);
            return;
        }
        let terminal = match result {
            Ok(payload) => {
                task.state = TaskState::Done;
                task.percent = 100;
                on_done(task, payload);
                (TaskState::Done, 100, None, task.instance_id.clone())
            }
            Err(msg) => {
                let msg = crate::applog::redact_urls(&msg).into_owned();
                task.state = TaskState::Error;
                task.message = Some(msg.clone());
                push_log_locked(task, &format!("error: {msg}"));
                (TaskState::Error, task.percent, Some(msg), None)
            }
        };
        trim_terminal_log(task);
        terminal
    };
    prune_finished_tasks(&mut tasks);
    drop(tasks);
    emit_progress(app, task_id, terminal.0, terminal.1, terminal.2, terminal.3);
}

fn trim_terminal_log(task: &mut TaskInfo) {
    if task.logs.len() > TERMINAL_LOG_LINES {
        let cut = task.logs.len() - TERMINAL_LOG_LINES;
        task.logs.drain(..cut);
    }
}

fn prune_finished_tasks(tasks: &mut HashMap<String, TaskInfo>) {
    let mut finished: Vec<(i64, String)> = tasks
        .values()
        .filter(|task| task.state != TaskState::Running && !task.holds_install_slot())
        .map(|task| (task.created_at, task.id.clone()))
        .collect();
    if finished.len() <= MAX_FINISHED_TASKS {
        return;
    }
    finished.sort_by_key(|(created_at, _)| *created_at);
    let excess = finished.len() - MAX_FINISHED_TASKS;
    for (_, id) in finished.into_iter().take(excess) {
        tasks.remove(&id);
    }
}

#[tauri::command]
pub async fn list_tasks(state: State<'_, AppState>) -> Result<Vec<TaskInfo>, String> {
    let tasks = state.tasks.lock().await;
    let mut out: Vec<TaskInfo> = tasks.values().cloned().collect();
    for task in &mut out {
        match task.state {
            TaskState::Done => task.logs.clear(),
            TaskState::Error | TaskState::Cancelled => trim_terminal_log(task),
            TaskState::Running => {}
        }
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.created_at));
    Ok(out)
}

#[tauri::command]
pub async fn remove_task(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let mut tasks = state.tasks.lock().await;
    let Some(task) = tasks.get(&id) else {
        return Err("任务不存在".to_string());
    };
    if task.state == TaskState::Running || task.holds_install_slot() {
        return Err("任务仍在运行或收尾，请稍后清除".to_string());
    }
    tasks.remove(&id);
    Ok(())
}

#[tauri::command]
pub async fn cancel_task(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    cancel_install(app, &state, &id).await
}

async fn cancel_install<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: &State<'_, AppState>,
    id: &str,
) -> Result<(), String> {
    let remote = {
        let tasks = state.tasks.lock().await;
        let Some(task) = tasks.get(id) else {
            return Err("任务不存在".to_string());
        };
        if task.state != TaskState::Running || task.instance_id.is_some() {
            return Ok(());
        }
        task.remote.clone()
    };

    if let Some(run) = &remote {
        stop_remote_run(state, run).await?;
    }

    let child = {
        let mut tasks = state.tasks.lock().await;
        let Some(task) = tasks.get_mut(id) else {
            return Ok(());
        };
        if task.state != TaskState::Running || task.instance_id.is_some() {
            return Ok(());
        }
        task.state = TaskState::Cancelled;
        task.message = Some("已取消".to_string());
        trim_terminal_log(task);
        let child = task.child.clone();
        prune_finished_tasks(&mut tasks);
        emit_progress(
            &app,
            id,
            TaskState::Cancelled,
            0,
            Some("已取消".to_string()),
            None,
        );
        child
    };
    if let Some(child) = child {
        let mut child = child.lock().await;
        if let Some(mut c) = child.take() {
            #[cfg(unix)]
            if let Some(pid) = c.id() {
                unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
            }
            let _ = c.kill().await;
        }
    }
    Ok(())
}

struct InstallRequest<'a> {
    task_id: &'a str,
    name: &'a str,
    version: &'a str,
    reserved_home_path: Option<&'a Path>,
    host: &'a Host,
}

async fn run_create_instance_task<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    request: InstallRequest<'_>,
    source_tag_exists: impl AsyncFn(&str) -> Result<bool, String>,
) {
    let reserved = {
        let tasks = state.tasks.lock().await;
        tasks
            .get(request.task_id)
            .and_then(|t| t.reserved_home_path.clone())
    };
    let request = InstallRequest {
        reserved_home_path: reserved.as_deref(),
        ..request
    };
    let task_id = request.task_id;
    let result = do_create_instance(app, state, &request, source_tag_exists).await;

    if let Ok(instance_id) = &result {
        crate::log_info!("任务 {task_id} 完成，实例 {instance_id} 已创建");
    }
    if let Err(msg) = &result {
        crate::log_error!("任务 {task_id} 失败：{msg}");
    }
    finish_task(app, state, task_id, result, |task, instance_id| {
        task.instance_id = Some(instance_id);
        task.reserved_home_path = None;
    })
    .await;
}

async fn do_create_instance<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    request: &InstallRequest<'_>,
    source_tag_exists: impl AsyncFn(&str) -> Result<bool, String>,
) -> Result<String, String> {
    let InstallRequest {
        task_id,
        name,
        version,
        reserved_home_path,
        host,
    } = *request;
    let version_record = {
        let cfg = state.config.lock().unwrap();
        cfg.versions
            .iter()
            .find(|v| v.version == version && v.host_id == host.id)
            .cloned()
    };
    let version_record_was_registered = version_record.is_some();
    let version_record = match version_record {
        Some(v) => v,
        None => {
            if !task_is_running(state, task_id).await {
                return Err("任务已取消".to_string());
            }
            install_version_streamed(app, state, task_id, host, version, source_tag_exists).await?
        }
    };

    let instance_setup = state
        .tasks
        .lock()
        .await
        .get(task_id)
        .filter(|task| task.state == TaskState::Running)
        .map(|task| task.instance_setup.clone())
        .ok_or_else(|| "任务已取消".to_string())?;
    let _setup = instance_setup.lock().await;
    if let Some(id) = commit_installed_instance(
        state,
        request,
        &version_record,
        version_record_was_registered,
        None,
    )
    .await?
    {
        return Ok(id);
    }

    let path = reserved_home_path
        .ok_or_else(|| "缺少专属数据目录路径".to_string())?
        .to_string_lossy();
    let path = if host.builtin {
        let path = crate::config::normalize_dir_path(&path)?;
        std::fs::create_dir_all(&path).map_err(|e| format!("创建目录失败: {e}"))?;
        path
    } else {
        let target = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
        let resolved = crate::remote::ensure_home_path(&*state.host_transport, &target, &path)
            .await
            .map_err(|e| e.to_string())?;
        PathBuf::from(resolved)
    };

    if !task_is_running(state, task_id).await {
        return Err("任务已取消".to_string());
    }
    if host.builtin {
        ensure_web_profile_template(app, state, task_id, &path, &version_record).await?;
    } else {
        push_task_log(
            app,
            state,
            task_id,
            &format!("正在「{}」上生成 web profile 模板…", host.display_name),
        )
        .await;
        crate::process::ensure_remote_web_profile_template(state, host, &version_record, &path)
            .await?;
    }

    let home = DshHome {
        id: new_id("h"),
        name: name.to_string(),
        path,
        host_id: host.id.clone(),
    };
    commit_installed_instance(
        state,
        request,
        &version_record,
        version_record_was_registered,
        Some(home),
    )
    .await?
    .ok_or_else(|| "缺少 DSH_HOME".to_string())
}

fn latest_instance<'a>(cfg: &'a Config, host_id: &str) -> Option<&'a DshInstance> {
    cfg.instances
        .iter()
        .filter(|i| {
            i.host_id == host_id
                && cfg
                    .homes
                    .iter()
                    .any(|h| h.id == i.home_id && h.host_id == host_id)
        })
        .filter_map(|instance| {
            let version = cfg
                .versions
                .iter()
                .find(|v| v.id == instance.version_id && v.host_id == host_id)?;
            let precedence = semver::Version::parse(&version.version).ok();
            Some((precedence, instance))
        })
        .max_by(|(a, _), (b, _)| match (a, b) {
            (Some(a), Some(b)) => a.cmp_precedence(b),
            _ => a.cmp(b),
        })
        .map(|(_, instance)| instance)
}

async fn commit_installed_instance(
    state: &AppState,
    request: &InstallRequest<'_>,
    version_record: &DshVersion,
    version_record_was_registered: bool,
    dedicated_home: Option<DshHome>,
) -> Result<Option<String>, String> {
    let InstallRequest {
        task_id,
        name,
        host,
        ..
    } = *request;
    let _lifecycle = crate::process::lock_lifecycle(state).await?;
    let mut tasks = state.tasks.lock().await;
    let task = tasks
        .get_mut(task_id)
        .filter(|task| task.state == TaskState::Running)
        .ok_or_else(|| "任务已取消".to_string())?;
    let mut cfg = state.config.lock().unwrap();
    let current_host = crate::config::resolve_host(&cfg, Some(&host.id))?;
    if !current_host.same_connection_settings(host) {
        return Err("安装期间主机连接设置已更改，请重试".to_string());
    }
    let previous = latest_instance(&cfg, &host.id).cloned();
    if previous.is_none() && dedicated_home.is_none() {
        return Ok(None);
    }
    let id = crate::config::commit(&state.config_path, &mut cfg, |cfg| {
        if cfg
            .instances
            .iter()
            .any(|i| i.name == name && i.host_id == host.id)
        {
            return Err("同名实例已存在".to_string());
        }
        let home_id = match &previous {
            Some(instance) => instance.home_id.clone(),
            None => {
                let home = dedicated_home.ok_or_else(|| "缺少专属数据目录".to_string())?;
                if let Some(existing) = cfg
                    .homes
                    .iter()
                    .find(|h| h.host_id == host.id && host.paths_equal(&h.path, &home.path))
                {
                    existing.id.clone()
                } else {
                    let id = home.id.clone();
                    cfg.homes.push(home);
                    id
                }
            }
        };
        if let Some(current) = cfg
            .versions
            .iter()
            .find(|v| v.host_id == host.id && v.version == version_record.version)
        {
            if current.id != version_record.id
                || !host.paths_equal(&current.dir, &version_record.dir)
            {
                return Err("安装期间版本记录已更改，请重试".to_string());
            }
        } else if version_record_was_registered {
            return Err("安装期间版本已被移除，请重试".to_string());
        } else {
            cfg.versions.push(version_record.clone());
        }
        let inst = DshInstance {
            id: new_id("i"),
            name: name.to_string(),
            version_id: version_record.id.clone(),
            home_id,
            host_id: version_record.host_id.clone(),
            env_overrides: Default::default(),
            default_profile: previous.as_ref().and_then(|i| i.default_profile.clone()),
            last_profile: previous.as_ref().and_then(|i| i.last_profile.clone()),
            port: previous.and_then(|i| i.port),
        };
        let id = inst.id.clone();
        cfg.instances.push(inst);
        Ok(id)
    })?;
    task.instance_id = Some(id.clone());
    Ok(Some(id))
}

async fn ensure_web_profile_template<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    home_path: &std::path::Path,
    version: &DshVersion,
) -> Result<(), String> {
    let profiles = crate::profile::profiles_dir(home_path);
    let temp_dir = profiles.join("__temp__");
    if temp_dir.exists() {
        return Ok(());
    }
    let web_dir = profiles.join("web");

    let web_populated = web_dir.is_dir()
        && std::fs::read_dir(&web_dir)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
    if web_populated {
        push_task_log(
            app,
            state,
            task_id,
            "web profile 已存在，直接复制为 __temp__ 模板",
        )
        .await;
        copy_web_template(home_path, &web_dir, &temp_dir)?;
        push_task_log(app, state, task_id, "web profile 模板 __temp__ 已创建").await;
        return Ok(());
    }

    let bin = crate::launch::version_bin(&version.dir);
    if !crate::launch::version_bin_ready(&version.dir) {
        return Err(format!(
            "版本 {} 安装不完整（缺少 {}）",
            version.version,
            bin.display()
        ));
    }

    push_task_log(app, state, task_id, "正在初始化 web profile…").await;

    let node = crate::runtime::node_for_spawn_checked(state).await?;
    if !task_is_running(state, task_id).await {
        return Err("任务已取消".to_string());
    }
    let mut child = crate::launch::template_boot_command(&node, &version.dir, home_path, 0)
        .map_err(|e| format!("启动 DSH 生成 profile 失败: {e}"))?
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("启动 DSH 生成 profile 失败: {e}"))?;

    let stderr_tail = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let mut stderr_reader = None;
    if let Some(err) = child.stderr.take() {
        let tail = stderr_tail.clone();
        let app2 = app.clone();
        let tid = task_id.to_string();
        stderr_reader = Some(tauri::async_runtime::spawn(async move {
            let state = app2.state::<AppState>();
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let l = l.trim_end_matches(['\r', '\n']).trim().to_string();
                if l.is_empty() {
                    continue;
                }
                {
                    let mut guard = tail.lock().unwrap();
                    if guard.len() >= 200 {
                        guard.remove(0);
                    }
                    guard.push(l.clone());
                }
                push_task_log(&app2, &state, &tid, &l).await;
            }
        }));
    }

    let mut timer = tokio::time::interval(std::time::Duration::from_millis(300));
    let mut attempts = 0;
    let mut ready_port = None;
    if let Some(out) = child.stdout.take() {
        let mut reader = BufReader::new(out).lines();
        loop {
            tokio::select! {
                line = reader.next_line() => {
                    match line {
                        Ok(Some(l)) => {
                            let l = l.trim().to_string();
                            if !l.is_empty() {
                                push_task_log(app, state, task_id, &l).await;
                            }
                            ready_port = crate::process::url_in(&l)
                                .as_deref()
                                .and_then(crate::process::port_of_url)
                                .filter(|&port| port != 0);
                            if ready_port.is_some() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                _ = timer.tick() => {
                    attempts += 1;
                    if attempts > 200 || !task_is_running(state, task_id).await { break; }
                }
            }
        }
    }

    child.kill().await.ok();
    let _ = child.wait().await;
    if let Some(reader) = stderr_reader.take() {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(1000), reader).await;
    }
    if !task_is_running(state, task_id).await {
        return Err("任务已取消".to_string());
    }

    let Some(ready_port) = ready_port else {
        let summary = {
            let tail = stderr_tail.lock().unwrap();
            let errors: Vec<String> = tail
                .iter()
                .filter(|l| l.to_lowercase().contains("error"))
                .cloned()
                .collect();
            let source: &[String] = if errors.is_empty() { &tail } else { &errors };
            source
                .iter()
                .rev()
                .take(2)
                .rev()
                .cloned()
                .collect::<Vec<_>>()
                .join(" | ")
        };
        if summary.is_empty() {
            return Err("生成 web profile 超时或失败".to_string());
        }
        return Err(format!("生成 web profile 超时或失败：{summary}"));
    };

    let msg = format!("web profile 初始化已就绪（端口 {ready_port}）");
    push_task_log(app, state, task_id, &msg).await;
    if !web_dir.exists() {
        return Err("web profile 目录未生成".to_string());
    }
    copy_web_template(home_path, &web_dir, &temp_dir)?;
    push_task_log(app, state, task_id, "web profile 模板 __temp__ 已创建").await;
    Ok(())
}

pub(crate) async fn push_task_log<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    line: &str,
) {
    let mut tasks = state.tasks.lock().await;
    if let Some(task) = tasks
        .get_mut(task_id)
        .filter(|task| task.state == TaskState::Running)
    {
        push_log_locked(task, line);
        emit_log(app, task_id, task.logs.last().unwrap());
    }
}

fn copy_web_template(home: &Path, web: &Path, template: &Path) -> Result<(), String> {
    let staging = home.join(new_id(".profile-template"));
    let result = copy_dir(web, &staging).and_then(|()| {
        crate::profile::scrub_profile_port_pin(&staging);
        std::fs::rename(&staging, template)
    });
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result.map_err(|e| format!("复制 __temp__ profile 失败: {e}"))
}

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

async fn install_version_streamed<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    host: &Host,
    version: &str,
    source_tag_exists: impl AsyncFn(&str) -> Result<bool, String>,
) -> Result<DshVersion, String> {
    if !host.builtin {
        return install_version_remote(app, state, task_id, host, version, source_tag_exists).await;
    }

    let mut layout = install_layout(host, &state.data_dir, version)?;
    let listing =
        crate::commands::run_npm_view(state, &["versions"], layout.registry.as_deref()).await?;
    if !crate::commands::npm_version_list(&listing)?
        .iter()
        .any(|published| published == version)
    {
        push_task_log(
            app,
            state,
            task_id,
            &format!("@deepseek-ai/dsh@{version} 未发布到 npm，检查 GitHub 标签 dsh-v{version}…"),
        )
        .await;
        if !source_tag_exists(version).await? {
            return Err(format!(
                "版本 {version} 既未发布到 npm，也不存在 GitHub 标签 dsh-v{version}"
            ));
        }
        return install_version_from_repo(app, state, task_id, &mut layout, version, &host.id)
            .await;
    }

    let pnpm_prog = crate::toolchain::ensure_pnpm_for_task(app, state, task_id).await?;
    if !task_is_running(state, task_id).await {
        return Err("任务已取消".to_string());
    }

    layout.rebuildable = prepare_local_version_dir(&layout)?;
    install_via_pnpm(app, state, task_id, &layout, &pnpm_prog, version).await?;
    verify_local_install(&layout.dir).await?;

    Ok(installed_version(version, layout.dir, &host.id))
}

fn prepare_local_version_dir(layout: &InstallLayout) -> Result<bool, String> {
    std::fs::create_dir_all(&layout.versions_dir).map_err(|e| format!("创建版本目录失败: {e}"))?;
    match std::fs::create_dir(&layout.dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && layout.dir.is_dir() => Ok(false),
        Err(e) => Err(format!("创建版本目录失败: {e}")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InstallLayout {
    pub versions_dir: PathBuf,
    pub dir: PathBuf,
    pub store_dir: PathBuf,
    pub data_dir: PathBuf,
    pub registry: Option<String>,
    pub extra_env: Vec<(String, String)>,
    pub path_dirs: Vec<String>,
    node: Option<PathBuf>,
    rebuildable: bool,
}

impl InstallLayout {
    fn remote_claim(&self, task_id: &str) -> crate::remote::InstallClaim {
        let version = self.dir.file_name().expect("版本目录应以版本号结尾");
        crate::remote::InstallClaim::new(
            self.node.as_deref().unwrap_or_else(|| Path::new("node")),
            &self.data_dir,
            &self.dir,
            &version.to_string_lossy(),
            task_id,
        )
    }
}

pub(crate) fn install_layout(
    host: &Host,
    launcher_data_dir: &Path,
    version: &str,
) -> Result<InstallLayout, String> {
    let data_dir = host.data_dir(launcher_data_dir)?;
    let versions_dir = data_dir.join("versions");
    let dir = versions_dir.join(version);
    let store_dir = crate::toolchain::store_dir(&data_dir);
    let registry = crate::toolchain::registry_for_host(host);
    Ok(InstallLayout {
        versions_dir,
        dir,
        store_dir,
        data_dir,
        registry,
        extra_env: if host.builtin {
            Vec::new()
        } else {
            host.extra_env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        },
        path_dirs: Vec::new(),
        node: None,
        rebuildable: false,
    })
}

async fn install_version_remote<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    host: &Host,
    version: &str,
    source_tag_exists: impl AsyncFn(&str) -> Result<bool, String>,
) -> Result<DshVersion, String> {
    let mut layout = install_layout(host, &state.data_dir, version)?;
    let target = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
    if !task_is_running(state, task_id).await {
        return Err("任务已取消".to_string());
    }
    let tool =
        crate::toolchain::ensure_pnpm_for_task_on(app, state, task_id, Some(&host.id)).await?;
    let pnpm = tool.path;
    layout.path_dirs = tool.path_dirs;
    layout.node = Some(tool.node.ok_or_else(crate::runtime::node_missing_error)?);

    let claim = layout.remote_claim(task_id);
    let claim_status = claim
        .acquire(&*state.host_transport, &target)
        .await
        .map_err(|e| format!("无法取得远端版本 {version} 的安装占位：{e}"))?;
    if claim_status.complete {
        push_task_log(app, state, task_id, "远端版本目录已安装完成，继续登记…").await;
        return Ok(installed_version(version, layout.dir, &host.id));
    }
    layout.rebuildable = claim_status.rebuildable;

    let on_npm = crate::remote::npm_has_version(
        &*state.host_transport,
        &target,
        version,
        layout.registry.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;

    if !on_npm {
        push_task_log(
            app,
            state,
            task_id,
            &format!(
                "@deepseek-ai/dsh@{version} 不在那台机器的 npm 上，检查 GitHub 标签 dsh-v{version} 并从源码构建…"
            ),
        )
        .await;
        if !source_tag_exists(version).await? {
            return Err(format!(
                "版本 {version} 既未发布到 npm，也不存在 GitHub 标签 dsh-v{version}"
            ));
        }
    }
    if !task_is_running(state, task_id).await {
        return Err("任务已取消".to_string());
    }
    run_remote_install_steps(
        app, state, task_id, &target, &layout, &pnpm, version, on_npm,
    )
    .await?;
    claim
        .mark_complete(&*state.host_transport, &target)
        .await
        .map_err(|e| format!("没能确认远端版本 {version} 的完成状态，目录已保留，请重试：{e}"))?;

    Ok(installed_version(version, layout.dir, &host.id))
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_install_steps<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    target: &crate::ssh::RemoteHost,
    layout: &InstallLayout,
    pnpm: &Path,
    version: &str,
    on_npm: bool,
) -> Result<(), String> {
    let result = if on_npm {
        install_remote_from_npm(app, state, task_id, target, layout, pnpm, version).await
    } else {
        install_remote_from_source(app, state, task_id, target, layout, pnpm, version).await
    };

    match result {
        Ok(()) => Ok(()),
        Err(RemoteStepFailure::Confirmed(message)) => Err(message),
        Err(RemoteStepFailure::RebuildVersion(message)) => {
            if !task_is_running(state, task_id).await {
                return Err("任务已取消".to_string());
            }
            if !layout.rebuildable {
                return Err(format!("{message}。无法确认版本目录可重建，已保留现场"));
            }
            match remove_remote_dir(state, target, layout, task_id).await {
                Ok(()) => push_task_log(app, state, task_id, "已清理未完成的版本目录").await,
                Err(cleanup) => return Err(format!("{message}。{}", cleanup.message())),
            }
            Err(message)
        }
        Err(RemoteStepFailure::Cancelled) => Err("任务已取消".to_string()),
        Err(RemoteStepFailure::Unconfirmed(message)) => {
            Err(format!("{message}。没能确认远端安装状态，未继续清理"))
        }
    }
}

async fn install_remote_from_npm<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    target: &crate::ssh::RemoteHost,
    layout: &InstallLayout,
    pnpm: &Path,
    version: &str,
) -> Result<(), RemoteStepFailure> {
    const MAX_ATTEMPTS: u32 = 3;
    let mut attempt: u32 = 1;
    let mut round: u32 = 0;
    let mut approvals = BuildApprovals::default();
    loop {
        if !task_is_running(state, task_id).await {
            return Err(RemoteStepFailure::Cancelled);
        }
        round += 1;
        ensure_remote_build_scripts_allowed(state, target, layout, task_id, approvals.approved())
            .await?;

        let argv = remote_npm_install_argv(pnpm, layout, version);
        let log_path = remote_step_log_path(&layout.data_dir, task_id, &format!("npm-{round}"));

        let run = match run_remote_streamed(
            app,
            state,
            task_id,
            target,
            &log_path,
            argv,
            "pnpm install",
            layout,
        )
        .await
        {
            Ok(run) => run,
            Err(e) => return Err(e),
        };
        let output = run.output;
        let failed_code = match run.outcome {
            RemoteCommandOutcome::Cancelled => {
                return Err(RemoteStepFailure::Cancelled);
            }
            RemoteCommandOutcome::Exited(0) => break,
            RemoteCommandOutcome::Exited(code) => Some(code),
            RemoteCommandOutcome::MissingExitCode => None,
        };
        if !task_is_running(state, task_id).await {
            return Err(RemoteStepFailure::Cancelled);
        }
        if let Some(failure) = remote_pnpm_recovery(
            &output,
            failed_code,
            &log_path,
            layout,
            PnpmStep::NpmInstall,
        ) {
            return Err(failure);
        }
        if !ordinary_exit_failure(failed_code) {
            return Err(RemoteStepFailure::failed(remote_install_failure(
                &output,
                failed_code,
                &log_path,
            )));
        }

        if mentions_ignored_builds(&output) {
            match approvals.step(&output) {
                ApprovalStep::Approve(fresh) => {
                    push_task_log(app, state, task_id, &approval_round_note(&fresh)).await;
                    continue;
                }
                ApprovalStep::Rewrite => {
                    push_task_log(
                        app,
                        state,
                        task_id,
                        "pnpm 拦截了构建脚本，正在批准 allowBuilds 后重试…",
                    )
                    .await;
                    continue;
                }
                ApprovalStep::GiveUp => {
                    return Err(RemoteStepFailure::failed(build_approval_failure(
                        &approvals,
                        &remote_install_failure(&output, failed_code, &log_path),
                    )));
                }
            }
        }
        if attempt >= MAX_ATTEMPTS {
            return Err(RemoteStepFailure::failed(remote_install_failure(
                &output,
                failed_code,
                &log_path,
            )));
        }
        if !task_is_running(state, task_id).await {
            return Err(RemoteStepFailure::Cancelled);
        }
        push_task_log(
            app,
            state,
            task_id,
            &format!("安装失败，正在重试（第 {attempt} 次重试）…"),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        attempt += 1;
    }

    ensure_remote_pending_builds(
        app,
        state,
        task_id,
        target,
        layout,
        pnpm,
        PnpmStep::NpmInstall,
    )
    .await
}

async fn install_remote_from_source<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    target: &crate::ssh::RemoteHost,
    layout: &InstallLayout,
    pnpm: &Path,
    version: &str,
) -> Result<(), RemoteStepFailure> {
    let tag = format!("dsh-v{version}");
    if !task_is_running(state, task_id).await {
        return Err(RemoteStepFailure::Cancelled);
    }

    let checkout_manifest = layout.dir.join("apps/cli/package.json");
    let path = checkout_manifest.to_string_lossy();
    let reused = crate::remote::read_file_optional(&*state.host_transport, target, &path)
        .await
        .map_err(|e| RemoteStepFailure::unconfirmed(format!("读取远端源码清单 {path} 失败：{e}")))?
        .is_some();
    if !task_is_running(state, task_id).await {
        return Err(RemoteStepFailure::Cancelled);
    }
    if reused {
        push_task_log(app, state, task_id, "复用已克隆的源码目录").await;
    } else {
        push_task_log(
            app,
            state,
            task_id,
            &format!("该版本仅发布在 GitHub，正在那台机器上克隆 {tag} 源码（浅克隆）…"),
        )
        .await;
        let argv = crate::remote::measured_argv(
            &remote_git_argv(
                layout,
                &[
                    "clone".to_string(),
                    "--depth".to_string(),
                    "1".to_string(),
                    "--branch".to_string(),
                    tag.clone(),
                    format!("https://github.com/{}.git", crate::commands::DSH_REPO),
                    layout.dir.to_string_lossy().to_string(),
                ],
            ),
            &layout.versions_dir.to_string_lossy(),
        );
        let log_path = remote_step_log_path(&layout.data_dir, task_id, "clone");
        let RemoteStepRun { outcome, output } = run_remote_streamed(
            app,
            state,
            task_id,
            target,
            &log_path,
            argv,
            "git clone",
            layout,
        )
        .await?;
        let code = outcome
            .status(&output, &log_path)
            .map_err(RemoteStepFailure::failed)?;
        if code != 0 {
            return Err(RemoteStepFailure::failed(remote_install_failure(
                &output,
                Some(code),
                &log_path,
            )));
        }
    }

    push_task_log(
        app,
        state,
        task_id,
        "安装依赖（pnpm install --frozen-lockfile），首次可能需要几分钟…",
    )
    .await;
    let mut deps = vec!["install".to_string(), "--frozen-lockfile".to_string()];
    deps.extend(crate::toolchain::pnpm_store_flags_with(
        &layout.store_dir,
        "http",
        layout.registry.as_deref(),
    ));
    let argv = crate::remote::measured_argv(
        &remote_pnpm_argv(pnpm, layout, &deps),
        &layout.dir.to_string_lossy(),
    );
    let log_path = remote_step_log_path(&layout.data_dir, task_id, "deps");
    run_remote_streamed(
        app,
        state,
        task_id,
        target,
        &log_path,
        argv,
        "pnpm install（源码）",
        layout,
    )
    .await?
    .pnpm_result(&log_path, layout, PnpmStep::SourceInstall)?;
    ensure_remote_pending_builds(
        app,
        state,
        task_id,
        target,
        layout,
        pnpm,
        PnpmStep::SourceInstall,
    )
    .await?;

    push_task_log(app, state, task_id, "构建（pnpm run build）…").await;
    let argv = crate::remote::measured_argv(
        &remote_pnpm_argv(pnpm, layout, &["run".to_string(), "build".to_string()]),
        &layout.dir.to_string_lossy(),
    );
    let log_path = remote_step_log_path(&layout.data_dir, task_id, "build");
    run_remote_streamed(
        app,
        state,
        task_id,
        target,
        &log_path,
        argv,
        "pnpm run build",
        layout,
    )
    .await?
    .pnpm_result(&log_path, layout, PnpmStep::SourceBuild)?;

    let versions_dir = layout.versions_dir.to_string_lossy().to_string();
    let installed =
        crate::remote::installed_versions(&*state.host_transport, target, &versions_dir, &[])
            .await
            .map_err(|e| RemoteStepFailure::unconfirmed(e.to_string()))?;
    if !installed
        .versions
        .iter()
        .any(|v| v.name == version && v.bin_ready)
    {
        return Err(RemoteStepFailure::unconfirmed(format!(
            "构建完成后未能确认 CLI 入口 {}/apps/cli/lib/bin.js，请查看任务日志中的构建输出",
            layout.dir.display()
        )));
    }
    Ok(())
}

async fn ensure_remote_pending_builds<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    target: &crate::ssh::RemoteHost,
    layout: &InstallLayout,
    pnpm: &Path,
    stage: PnpmStep,
) -> Result<(), RemoteStepFailure> {
    let mut pending =
        remote_pending_builds(app, state, task_id, target, &layout.dir, stage).await?;
    if pending.is_empty() {
        return Ok(());
    }
    let shown = pending
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    push_task_log(
        app,
        state,
        task_id,
        &format!(
            "检测到 {} 个依赖的构建脚本未执行（{shown}…），在那台机器上运行 pnpm rebuild 补建…",
            pending.len()
        ),
    )
    .await;
    let argv = crate::remote::measured_argv(
        &remote_pnpm_argv(pnpm, layout, &["rebuild".to_string()]),
        &layout.dir.to_string_lossy(),
    );
    let log_path = remote_step_log_path(&layout.data_dir, task_id, "rebuild");
    run_remote_streamed(
        app,
        state,
        task_id,
        target,
        &log_path,
        argv,
        "pnpm rebuild",
        layout,
    )
    .await?
    .pnpm_result(&log_path, layout, PnpmStep::Rebuild)?;
    pending =
        remote_pending_builds(app, state, task_id, target, &layout.dir, PnpmStep::Rebuild).await?;
    if !pending.is_empty() {
        let shown = pending
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return Err(RemoteStepFailure::failed(format!(
            "pnpm rebuild 后仍有 {} 个依赖未完成构建: {shown}",
            pending.len()
        )));
    }
    push_task_log(app, state, task_id, "依赖构建脚本补建完成").await;
    Ok(())
}

async fn remote_pending_builds<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    target: &crate::ssh::RemoteHost,
    dir: &Path,
    stage: PnpmStep,
) -> Result<Vec<String>, RemoteStepFailure> {
    let path = dir.join(BUILD_MANIFEST_PATH);
    let manifest = format!("远端依赖构建清单 {}", path.display());
    let transport = &*state.host_transport;
    let bytes = crate::remote::read_file_optional(transport, target, &path.to_string_lossy())
        .await
        .map_err(|e| RemoteStepFailure::unconfirmed(format!("读取{manifest} 失败：{e}")))?;
    let missing = match stage
        .inspect(&manifest, bytes.as_deref())
        .map_err(RemoteStepFailure::failed)?
    {
        BuildManifest::Pending(packages) => return Ok(packages),
        BuildManifest::ReviewSourceLockfile(reason) => reason,
    };
    let lockfile = dir.join("pnpm-lock.yaml");
    let bytes = crate::remote::read_file_optional(transport, target, &lockfile.to_string_lossy())
        .await
        .map_err(|e| {
            RemoteStepFailure::unconfirmed(format!(
                "{missing}。读取远端源码锁文件 {} 失败：{e}",
                lockfile.display()
            ))
        })?;
    let reason = explain_source_manifest_absence(&missing, &lockfile, bytes.as_deref())
        .map_err(RemoteStepFailure::failed)?;
    push_task_log(app, state, task_id, &reason).await;
    Ok(Vec::new())
}

fn remote_argv(
    layout: &InstallLayout,
    env: &[(&str, &str)],
    program: &str,
    args: &[String],
) -> Vec<String> {
    let mut argv = vec!["/usr/bin/env".to_string()];
    for (key, value) in &layout.extra_env {
        argv.push(format!("{key}={value}"));
    }
    for (key, value) in env {
        argv.push(format!("{key}={value}"));
    }
    argv.push(program.to_string());
    argv.extend(args.iter().cloned());
    argv
}

fn remote_pnpm_argv(pnpm: &Path, layout: &InstallLayout, args: &[String]) -> Vec<String> {
    let mut env = crate::toolchain::pnpm_network_env().to_vec();
    env.push(("CI", "true"));
    remote_argv(layout, &env, &pnpm.to_string_lossy(), args)
}

fn remote_npm_install_argv(pnpm: &Path, layout: &InstallLayout, version: &str) -> Vec<String> {
    crate::remote::measured_argv(
        &remote_pnpm_argv(
            pnpm,
            layout,
            &crate::toolchain::pnpm_install_args(
                &layout.dir,
                &layout.store_dir,
                layout.registry.as_deref(),
                &format!("@deepseek-ai/dsh@{version}"),
            ),
        ),
        &layout.dir.to_string_lossy(),
    )
}

fn remote_git_argv(layout: &InstallLayout, args: &[String]) -> Vec<String> {
    remote_argv(
        layout,
        &[("GIT_TERMINAL_PROMPT", "0"), ("CI", "true")],
        "git",
        args,
    )
}

fn remote_step_log_path(data_dir: &Path, task_id: &str, step: &str) -> String {
    data_dir
        .join("logs")
        .join(format!("install-{task_id}-{step}.log"))
        .to_string_lossy()
        .to_string()
}

#[derive(Debug)]
enum RemoteStepFailure {
    Confirmed(String),
    RebuildVersion(String),
    Unconfirmed(String),
    Cancelled,
}

impl RemoteStepFailure {
    fn failed(message: impl Into<String>) -> Self {
        Self::Confirmed(message.into())
    }

    fn unconfirmed(message: impl Into<String>) -> Self {
        Self::Unconfirmed(message.into())
    }

    fn message(self) -> String {
        match self {
            Self::Confirmed(message)
            | Self::RebuildVersion(message)
            | Self::Unconfirmed(message) => message,
            Self::Cancelled => "任务已取消".to_string(),
        }
    }
}

enum RemoteCommandOutcome {
    Exited(i32),
    MissingExitCode,
    Cancelled,
}

impl RemoteCommandOutcome {
    fn status(self, logs: &[String], log_path: &str) -> Result<i32, String> {
        match self {
            Self::Exited(code) => Ok(code),
            Self::MissingExitCode => Err(remote_install_failure(logs, None, log_path)),
            Self::Cancelled => Err("任务已取消".to_string()),
        }
    }
}

struct RemoteStepRun {
    outcome: RemoteCommandOutcome,
    output: Vec<String>,
}

impl RemoteStepRun {
    fn pnpm_result(
        self,
        log_path: &str,
        layout: &InstallLayout,
        step: PnpmStep,
    ) -> Result<(), RemoteStepFailure> {
        let exit_code = match self.outcome {
            RemoteCommandOutcome::Exited(0) => return Ok(()),
            RemoteCommandOutcome::Exited(code) => Some(code),
            RemoteCommandOutcome::MissingExitCode => None,
            RemoteCommandOutcome::Cancelled => return Err(RemoteStepFailure::Cancelled),
        };
        Err(
            remote_pnpm_recovery(&self.output, exit_code, log_path, layout, step).unwrap_or_else(
                || {
                    RemoteStepFailure::failed(remote_install_failure(
                        &self.output,
                        exit_code,
                        log_path,
                    ))
                },
            ),
        )
    }
}

fn remote_pnpm_recovery(
    output: &[String],
    exit_code: Option<i32>,
    log_path: &str,
    layout: &InstallLayout,
    step: PnpmStep,
) -> Option<RemoteStepFailure> {
    let modules_dir = step.install_modules_dir(&layout.dir);
    Some(
        match pnpm_failure_evidence(output, exit_code, modules_dir.as_deref())? {
            PnpmFailureEvidence::RebuildVersion(evidence) => {
                RemoteStepFailure::RebuildVersion(format!(
                    "pnpm 报告版本目录中的依赖链接位置不匹配：{}。远端日志：{log_path}",
                    shorten_line(evidence)
                ))
            }
            PnpmFailureEvidence::SharedStore(evidence) => {
                RemoteStepFailure::failed(with_integrity_hint(
                    remote_install_exit_diagnostic(output, exit_code, log_path),
                    evidence,
                    &layout.store_dir,
                    log_path,
                ))
            }
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_streamed<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    target: &crate::ssh::RemoteHost,
    log_path: &str,
    argv: Vec<String>,
    what: &str,
    layout: &InstallLayout,
) -> Result<RemoteStepRun, RemoteStepFailure> {
    if !task_is_running(state, task_id).await {
        return Err(RemoteStepFailure::Cancelled);
    }

    push_task_log(app, state, task_id, &format!("正在远端执行 {what}…")).await;

    let transport = state.host_transport.clone();
    let argv = layout.remote_claim(task_id).owned_argv(&argv);
    let run = spawn_remote_run(state, target, &argv, log_path, &layout.path_dirs)
        .await
        .map_err(|e| {
            RemoteStepFailure::unconfirmed(format!(
                "没能确认 {what} 是否已在远端启动：{e}。远端日志：{log_path}"
            ))
        })?;
    {
        let mut tasks = state.tasks.lock().await;
        if let Some(task) = tasks.get_mut(task_id) {
            task.remote = Some(run.clone());
        }
    }

    let result = follow_remote_log(app, state, task_id, &transport, &run, log_path, what).await;
    clear_remote_run(state, task_id).await;
    let (outcome, output) = result?;
    Ok(RemoteStepRun { outcome, output })
}

async fn follow_remote_log<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    transport: &Arc<dyn crate::ssh::HostTransport>,
    run: &RemoteRun,
    log_path: &str,
    what: &str,
) -> Result<(RemoteCommandOutcome, Vec<String>), RemoteStepFailure> {
    let mut offset = 0u64;
    let mut pending = Vec::new();
    let mut discarding = false;
    let mut output: Vec<String> = Vec::new();
    let mut timeouts: u32 = 0;
    let mut draining_after_exit = false;
    loop {
        let wait_secs = if draining_after_exit {
            0
        } else {
            REMOTE_TAIL_WAIT_SECS
        };
        let page = match crate::remote::read_install_log_page(
            &**transport,
            &run.host,
            log_path,
            offset,
            run.pid,
            wait_secs,
        )
        .await
        {
            Ok(page) => page,
            Err(e) => {
                if e.kind == crate::ssh::HostErrorKind::Timeout && timeouts < MAX_FOLLOW_TIMEOUTS {
                    timeouts += 1;
                    push_task_log(
                        app,
                        state,
                        task_id,
                        &format!("{what} 读取日志超时（{e}），正在重新读取…"),
                    )
                    .await;
                    tokio::time::sleep(FOLLOW_TIMEOUT_PAUSE).await;
                    continue;
                }
                return Err(RemoteStepFailure::unconfirmed(format!(
                    "{what} 读取远端日志失败：{e}。读不到日志不等于命令失败：那台机器上它可能还在跑。远端日志：{log_path}"
                )));
            }
        };
        offset = page.offset;
        let last_page = draining_after_exit && page.bytes.len() < crate::remote::MAX_TAIL_BYTES;
        pending.extend_from_slice(&page.bytes);
        if last_page && !pending.ends_with(b"\n") {
            pending.push(b'\n');
        }

        if let Some(code) = drain_log_lines(
            app,
            state,
            task_id,
            &mut pending,
            &mut discarding,
            &mut output,
        )
        .await
        {
            return Ok((RemoteCommandOutcome::Exited(code), output));
        }
        if last_page {
            return Ok((RemoteCommandOutcome::MissingExitCode, output));
        }
        draining_after_exit |= !page.alive;
        if !task_is_running(state, task_id).await {
            if !draining_after_exit {
                stop_run_on_cancel(state, task_id, run)
                    .await
                    .map_err(RemoteStepFailure::unconfirmed)?;
            }
            return Ok((RemoteCommandOutcome::Cancelled, output));
        }
    }
}

async fn clear_remote_run(state: &State<'_, AppState>, task_id: &str) {
    let mut tasks = state.tasks.lock().await;
    if let Some(task) = tasks.get_mut(task_id) {
        task.remote = None;
    }
}

async fn drain_log_lines<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    pending: &mut Vec<u8>,
    discarding: &mut bool,
    output: &mut Vec<String>,
) -> Option<i32> {
    let mut status = None;
    let mut consumed = 0;
    for span in pending.split_inclusive(|byte| *byte == b'\n') {
        let whole = span.strip_suffix(b"\n");
        if *discarding {
            *discarding = whole.is_none();
            consumed += span.len();
            continue;
        }

        let bytes = whole.unwrap_or(span);
        let cut = bytes.len() > crate::remote::MAX_LOG_LINE_BYTES;
        if whole.is_none() && !cut {
            break;
        }
        consumed += span.len();

        let line = if cut {
            cut_line_prefix(bytes)
        } else {
            String::from_utf8_lossy(bytes)
                .trim_end_matches('\r')
                .to_string()
        };
        let marker = if cut {
            None
        } else {
            crate::remote::exit_status_of(&line)
        };
        if let Some(code) = marker {
            status = Some(code);
        } else if !line.trim().is_empty() {
            push_task_log(app, state, task_id, &line).await;
            collect_command_line(output, line);
        }
        if cut {
            *discarding = whole.is_none();
            let note = format!(
                "输出有一行超过 {} 字节，已截断",
                crate::remote::MAX_LOG_LINE_BYTES
            );
            push_task_log(app, state, task_id, &note).await;
            collect_command_line(output, note);
        }
    }
    pending.drain(..consumed);
    status
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ExitEvidence {
    None,
    Killed,
    OutOfMemory,
}

fn exit_evidence(line: &str) -> ExitEvidence {
    if memory_diagnostic(std::slice::from_ref(&line.to_owned())).is_some() {
        ExitEvidence::OutOfMemory
    } else if killed_diagnostic(&[line.to_owned()]).is_some() {
        ExitEvidence::Killed
    } else {
        ExitEvidence::None
    }
}

fn collect_command_line(lines: &mut Vec<String>, line: String) {
    if lines.len() >= MAX_LOG_LINES {
        let first = exit_evidence(&lines[0]);
        let discard = if first > ExitEvidence::None && first > exit_evidence(&lines[1]) {
            1
        } else {
            0
        };
        lines.remove(discard);
    }
    lines.push(line);
}

async fn ensure_remote_build_scripts_allowed(
    state: &State<'_, AppState>,
    target: &crate::ssh::RemoteHost,
    layout: &InstallLayout,
    task_id: &str,
    approve: &[String],
) -> Result<(), RemoteStepFailure> {
    let manifest = layout.dir.join("pnpm-workspace.yaml");
    let path = manifest.to_string_lossy().to_string();
    let bytes = crate::remote::read_file_optional(&*state.host_transport, target, &path)
        .await
        .map_err(|e| {
            RemoteStepFailure::unconfirmed(format!("读取远端安装工作区配置 {path} 失败：{e}"))
        })?;
    let raw = std::str::from_utf8(bytes.as_deref().unwrap_or_default()).map_err(|e| {
        RemoteStepFailure::unconfirmed(format!("远端安装工作区配置 {path} 无法解码：{e}"))
    })?;
    let Some(document) = crate::plugins::build_scripts_manifest(raw, approve) else {
        return Ok(());
    };
    let claim = layout.remote_claim(task_id);
    let script = crate::remote::replace_install_workspace_script(
        &path,
        bytes.as_deref(),
        document.as_bytes(),
    );
    let replaced = claim
        .run_owned(&*state.host_transport, target, script)
        .await
        .and_then(|out| crate::remote::decode_file_replacement(&out))
        .map_err(|e| {
            RemoteStepFailure::unconfirmed(format!(
                "没能确认是否写入远端安装工作区配置 {path}：{e}"
            ))
        })?;
    if !replaced {
        return Err(RemoteStepFailure::unconfirmed(format!(
            "远端安装工作区配置 {path} 已更改，请重试"
        )));
    }
    Ok(())
}

async fn spawn_remote_run(
    state: &AppState,
    target: &crate::ssh::RemoteHost,
    argv: &[String],
    log_path: &str,
    path_dirs: &[String],
) -> Result<RemoteRun, crate::ssh::HostError> {
    let pid = state
        .host_transport
        .spawn_detached(target, argv, log_path, path_dirs)
        .await?;
    Ok(RemoteRun {
        host: target.clone(),
        pid,
    })
}

async fn stop_remote_run(state: &AppState, run: &RemoteRun) -> Result<(), String> {
    let transport = state.host_transport.clone();
    transport
        .stop_group(&run.host, run.pid)
        .await
        .map_err(|e| format!("没能停掉那台机器上的安装进程（pid {}）：{e}", run.pid))?;

    let deadline = tokio::time::Instant::now() + REMOTE_STOP_TIMEOUT;
    while crate::remote::alive(&*transport, &run.host, run.pid)
        .await
        .map_err(|e| {
            format!(
                "没能确认那台机器上的安装进程是否已停止（pid {}）：{e}",
                run.pid
            )
        })?
    {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "那台机器上的安装进程（pid {}）在 {} 秒内没有退出，它可能还在跑；请稍后重试，或到那台机器上处理",
                run.pid,
                REMOTE_STOP_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(REMOTE_STOP_TICK).await;
    }
    Ok(())
}

async fn stop_run_on_cancel(
    state: &AppState,
    task_id: &str,
    run: &RemoteRun,
) -> Result<(), String> {
    stop_remote_run(state, run)
        .await
        .map_err(|e| format!("任务 {task_id} 取消后，没能确认那台机器上的安装进程已停止：{e}"))
}

async fn remove_remote_dir(
    state: &State<'_, AppState>,
    target: &crate::ssh::RemoteHost,
    layout: &InstallLayout,
    task_id: &str,
) -> Result<(), RemoteStepFailure> {
    layout
        .remote_claim(task_id)
        .remove_version(&*state.host_transport, target)
        .await
        .map_err(|e| {
            RemoteStepFailure::unconfirmed(format!(
                "没能确认远端目录 {} 已清理：{e}",
                layout.dir.display()
            ))
        })
}

pub(crate) fn inside(root: &Path, path: &Path) -> bool {
    let root = root.to_string_lossy();
    let path = path.to_string_lossy();
    if path.split('/').any(|part| part == "..") {
        return false;
    }
    let root = root.trim_end_matches('/');
    !root.is_empty() && path.starts_with(&format!("{root}/"))
}

static OUT_OF_MEMORY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?i)^(?:(?:Error:\s+)?(?:(?:ERR_PNPM_ENOMEM|\[ERR_PNPM_ENOMEM\])(?:\s|$)|ENOMEM(?::\s|$)|",
        r"spawn\s+.+\s+ENOMEM(?::\s|$)|",
        r"(?:out of memory|cannot allocate memory|memory allocation(?: of [0-9]+ bytes)? failed)[.!]?$)|",
        r#"(?:code[:=]|npm (?:ERR!|error) code)\s+['\"]?ENOMEM(?:['\"]?[\s,}]|$)|"#,
        r"FATAL ERROR:\s+(?:(?:[^\r\n]+ )?Allocation failed - |",
        r"(?:Reached heap limit|Ineffective mark-compacts near heap limit) )?",
        r"(?:JavaScript heap|process) out of memory\b|",
        r"(?:kernel:\s+|\[[0-9. ]+\]\s+)?(?:oom-kill:constraint=|(?:Memory cgroup )?Out of memory: Killed process [0-9]+|",
        r"[A-Za-z0-9_./-]+ invoked oom-killer:)|",
        r"(?:[^:]+: )?(?:fork: |virtual memory exhausted: )?Cannot allocate memory$|",
        r"what\(\):\s+std::bad_alloc\b)",
    ))
        .expect("valid memory error pattern")
});

fn memory_diagnostic(logs: &[String]) -> Option<String> {
    logs.iter().rev().find_map(|line| {
        let line = line.trim();
        if !OUT_OF_MEMORY.is_match(line) {
            return None;
        }
        let line = crate::applog::redact_urls(line);
        let matched = &line[..OUT_OF_MEMORY.find(&line)?.end()];
        let start = matched
            .char_indices()
            .rev()
            .nth(159)
            .map_or(0, |(index, _)| index);
        if start == 0 {
            Some(shorten_line(&line))
        } else {
            Some(format!("…{}", shorten_line(&line[start..])))
        }
    })
}

fn killed_diagnostic(logs: &[String]) -> Option<&str> {
    static KILLED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)^(?:Killed(?:: 9)?$|.+: line [0-9]+:[ \t]+[0-9]+[ \t]+Killed(?:[ \t]|$))",
        )
        .unwrap()
    });
    logs.iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| KILLED.is_match(line))
}

fn install_exit_diagnostic(
    logs: &[String],
    exit_code: Option<i32>,
    status: &str,
) -> Option<String> {
    if let Some(evidence) = memory_diagnostic(logs) {
        return Some(format!("内存不够（{evidence}；{status}）"));
    }

    let killed = killed_diagnostic(logs);
    if ordinary_exit_failure(exit_code) && killed.is_none() {
        return None;
    }
    let evidence = killed.map_or_else(|| last_meaningful_lines(logs, 3), shorten_line);
    Some(if evidence.is_empty() {
        format!("原因待确认（{status}）")
    } else {
        format!("原因待确认（{status}；{evidence}）")
    })
}

fn remote_install_exit_diagnostic(
    logs: &[String],
    exit_code: Option<i32>,
    log_path: &str,
) -> Option<String> {
    let status = match exit_code {
        Some(code) => format!("退出码 {code}"),
        None => "未记录退出码".to_string(),
    };
    install_exit_diagnostic(logs, exit_code, &status)
        .map(|reason| format!("安装命令失败：{reason}。远端日志：{log_path}"))
}

const NETWORK_WORDS: [&str; 12] = [
    "enotfound",
    "econnrefused",
    "econnreset",
    "econnaborted",
    "etimedout",
    "eai_again",
    "esockettimedout",
    "getaddrinfo",
    "no such host",
    "temporary failure in name resolution",
    "network is unreachable",
    "socket hang up",
];

fn registry_error(line: &str) -> bool {
    NETWORK_WORDS.iter().any(|word| line.contains(word))
}

fn build_script_error(line: &str) -> bool {
    line.contains("exited with exit status")
        || ((line.contains("postinstall") || line.contains("preinstall"))
            && (line.contains("failed") || line.contains("error")))
}

fn remote_install_failure(logs: &[String], exit_code: Option<i32>, log_path: &str) -> String {
    let status = exit_code.map_or_else(
        || "未记录退出码".to_string(),
        |code| format!("退出码 {code}"),
    );
    let location = format!("远端日志：{log_path}");
    if memory_diagnostic(logs).is_some() || killed_diagnostic(logs).is_some() {
        if let Some(message) = remote_install_exit_diagnostic(logs, exit_code, log_path) {
            return message;
        }
    }
    if let Some(cited) = failure_evidence(logs, registry_error) {
        return format!("pnpm install 失败：远程主机连不上 registry（{cited}），{status}。请在远程主机上运行 npm ping，或在主机记录里填写可访问的 registry。{location}");
    }
    if let Some(cited) = failure_evidence(logs, build_script_error) {
        return format!("pnpm install 失败：依赖的构建脚本执行失败（{cited}），{status}。请检查远程主机的 node 和编译工具链。{location}");
    }
    if let Some(message) = remote_install_exit_diagnostic(logs, exit_code, log_path) {
        return message;
    }
    let tail = last_meaningful_lines(logs, 3);
    format!("pnpm install 失败（{status}）{tail}。{location}")
}

fn failure_evidence(lines: &[String], matches: impl Fn(&str) -> bool) -> Option<String> {
    lines
        .iter()
        .rev()
        .find(|line| matches(&line.to_ascii_lowercase()))
        .map(|line| shorten_line(&crate::applog::redact_urls(line.trim())))
}

fn last_meaningful_lines(log: &[String], count: usize) -> String {
    let mut lines: Vec<String> = log
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .rev()
        .take(count)
        .map(|line| shorten_line(&crate::applog::redact_urls(line)))
        .collect();
    lines.reverse();
    lines.join(" | ")
}

fn shorten_line(line: &str) -> String {
    const MAX: usize = 160;
    if line.chars().count() <= MAX {
        return line.to_string();
    }
    line.chars().take(MAX).collect::<String>() + "…"
}

fn mentions_ignored_builds(logs: &[String]) -> bool {
    logs.iter().any(|line| {
        line.contains("ERR_PNPM_IGNORED_BUILDS") || line.contains("Ignored build scripts")
    })
}

const MAX_APPROVAL_ROUNDS: u32 = 2;

#[derive(Default)]
struct BuildApprovals {
    approved: Vec<String>,
    rounds: u32,
}

enum ApprovalStep {
    Approve(Vec<String>),
    Rewrite,
    GiveUp,
}

impl BuildApprovals {
    fn approved(&self) -> &[String] {
        &self.approved
    }

    fn step(&mut self, logs: &[String]) -> ApprovalStep {
        if self.rounds >= MAX_APPROVAL_ROUNDS {
            return ApprovalStep::GiveUp;
        }
        self.rounds += 1;
        let fresh: Vec<String> = ignored_build_packages(logs)
            .into_iter()
            .filter(|name| !self.approved.contains(name))
            .collect();
        if fresh.is_empty() {
            return ApprovalStep::Rewrite;
        }
        self.approved.extend(fresh.clone());
        ApprovalStep::Approve(fresh)
    }
}

fn approval_round_note(names: &[String]) -> String {
    format!(
        "pnpm 拒绝运行 {} 个依赖的构建脚本（{}），已按它报出的包名写进 allowBuilds，正在重试…",
        names.len(),
        names.join("、")
    )
}

fn build_approval_failure(approvals: &BuildApprovals, reason: &str) -> String {
    let names = approvals
        .approved
        .iter()
        .take(6)
        .cloned()
        .collect::<Vec<_>>()
        .join("、");
    let approved = if names.is_empty() {
        "（pnpm 没有报出任何包名）".to_string()
    } else {
        format!("（{names}）")
    };
    format!(
        "pnpm 仍然拒绝运行依赖的构建脚本：已经把它报出的包名{approved}写进 allowBuilds 并重试过 {} 轮，结果没有变化。\
         这个版本的 pnpm 的批准方式可能与启动器写入的 allowBuilds 不一致。{reason}",
        approvals.rounds
    )
}

fn ignored_build_packages(logs: &[String]) -> Vec<String> {
    const MARK: &str = "Ignored build scripts:";
    let Some(at) = logs.iter().position(|line| line.contains(MARK)) else {
        return Vec::new();
    };
    let mut list = logs[at][logs[at].find(MARK).unwrap() + MARK.len()..]
        .trim()
        .to_string();
    for line in &logs[at + 1..] {
        if !list.ends_with(',') {
            break;
        }
        list.push(' ');
        list.push_str(line.trim());
    }
    list.split(',').filter_map(build_package_name).collect()
}

fn build_package_name(entry: &str) -> Option<String> {
    let entry = entry.trim();
    if entry.is_empty() {
        return None;
    }
    match entry.rfind('@') {
        Some(at) if at > 0 => Some(entry[..at].to_string()),
        _ => Some(entry.to_string()),
    }
}

enum PnpmFailureEvidence<'a> {
    RebuildVersion(&'a str),
    SharedStore(&'a str),
}

fn ordinary_exit_failure(exit_code: Option<i32>) -> bool {
    matches!(exit_code, Some(1..=127))
}

fn pnpm_failure_evidence<'a>(
    logs: &'a [String],
    exit_code: Option<i32>,
    modules_dir: Option<&Path>,
) -> Option<PnpmFailureEvidence<'a>> {
    let mut mismatch = None;
    let mut lines = logs
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .peekable();
    while let Some(raw) = lines.next() {
        let payload = raw.strip_prefix("Error:").map_or(raw, str::trim_start);
        let code = payload.split_whitespace().next().map(|word| {
            word.strip_prefix('[')
                .and_then(|word| word.strip_suffix(']'))
                .unwrap_or_else(|| word.trim_end_matches(':'))
        });
        match code {
            Some("ERR_PNPM_TARBALL_INTEGRITY" | "ERR_PNPM_UNEXPECTED_PKG_CONTENT_IN_STORE") => {
                return Some(PnpmFailureEvidence::SharedStore(raw));
            }
            Some("ERR_PNPM_UNEXPECTED_STORE") if modules_dir.is_some() => {
                let reported = lines.peek().and_then(|line| {
                    let (path, store) = line
                        .strip_prefix("The dependencies at \"")?
                        .split_once("\" are currently linked from the store at \"")?;
                    let store = store.strip_suffix("\".")?;
                    (!store.is_empty()).then(|| Path::new(path))
                });
                if reported == modules_dir {
                    mismatch = Some(PnpmFailureEvidence::RebuildVersion(raw));
                }
            }
            _ => {}
        }
    }
    mismatch.filter(|_| {
        ordinary_exit_failure(exit_code)
            && killed_diagnostic(logs).is_none()
            && memory_diagnostic(logs).is_none()
    })
}

fn shared_store_diagnostic(evidence: &str, store_dir: &Path, log_path: &str) -> String {
    format!(
        "pnpm 报告包完整性异常（{}）。共享 pnpm 缓存 {} 已保留，请根据日志手动核查涉及的包、registry 和缓存记录。日志：{log_path}",
        shorten_line(evidence),
        store_dir.display()
    )
}

fn with_integrity_hint(
    diagnostic: Option<String>,
    evidence: &str,
    store_dir: &Path,
    log_path: &str,
) -> String {
    let hint = shared_store_diagnostic(evidence, store_dir, log_path);
    match diagnostic {
        Some(reason) => format!("{reason}。{hint}"),
        None => hint,
    }
}

async fn recover_local_pnpm_failure<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    layout: &InstallLayout,
    step: PnpmStep,
    failure: &LocalCommandFailure,
    output: &[String],
) -> Option<String> {
    let modules_dir = step.install_modules_dir(&layout.dir);
    match pnpm_failure_evidence(output, failure.exit_code(), modules_dir.as_deref())? {
        PnpmFailureEvidence::SharedStore(evidence) => Some(with_integrity_hint(
            failure.install_diagnostic(),
            evidence,
            &layout.store_dir,
            &layout.data_dir.join("logs/latest.log").to_string_lossy(),
        )),
        PnpmFailureEvidence::RebuildVersion(evidence) => {
            let message = format!(
                "pnpm 报告版本目录中的依赖链接位置不匹配：{}",
                shorten_line(evidence)
            );
            if !task_is_running(state, task_id).await {
                return Some("任务已取消".to_string());
            }
            if !layout.rebuildable
                || !std::fs::symlink_metadata(&layout.versions_dir).is_ok_and(|m| m.is_dir())
                || !std::fs::symlink_metadata(&layout.dir).is_ok_and(|m| m.is_dir())
            {
                return Some(format!("{message}。无法确认版本目录可重建，已保留现场"));
            }
            if let Err(error) = std::fs::remove_dir_all(&layout.dir) {
                return Some(format!(
                    "{message}。清理版本目录 {} 失败：{error}",
                    layout.dir.display()
                ));
            }
            push_task_log(app, state, task_id, "已清理未完成的版本目录").await;
            Some(message)
        }
    }
}

async fn run_local_pnpm_step<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    layout: &InstallLayout,
    cmd: tokio::process::Command,
    step: PnpmStep,
) -> Result<(), String> {
    let mut output = Vec::new();
    let what = step.label();
    match run_streamed_command_collecting(app, state, task_id, cmd, what, &mut output).await {
        Ok(()) => Ok(()),
        Err(failure) => Err(recover_local_pnpm_failure(
            app, state, task_id, layout, step, &failure, &output,
        )
        .await
        .or_else(|| failure.install_diagnostic())
        .unwrap_or(failure.message)),
    }
}

async fn install_via_pnpm<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    layout: &InstallLayout,
    pnpm_prog: &std::path::Path,
    version: &str,
) -> Result<(), String> {
    const MAX_ATTEMPTS: u32 = 3;
    let mut attempt: u32 = 1;
    let mut approvals = BuildApprovals::default();
    let dir = &layout.dir;
    loop {
        if !task_is_running(state, task_id).await {
            return Err("任务已取消".to_string());
        }
        crate::plugins::ensure_build_scripts_allowed(dir, approvals.approved())?;

        let mut cmd = tokio::process::Command::new(pnpm_prog);
        crate::process::hide_console(&mut cmd);
        cmd.args(crate::toolchain::pnpm_install_args(
            dir,
            &layout.store_dir,
            layout.registry.as_deref(),
            &format!("@deepseek-ai/dsh@{version}"),
        ));
        crate::toolchain::apply_pnpm_network_env(&mut cmd);
        cmd.env("CI", "true");

        let mut output = Vec::new();
        match run_streamed_command_collecting(app, state, task_id, cmd, "pnpm install", &mut output)
            .await
        {
            Ok(()) => break,
            Err(failure) => {
                if !task_is_running(state, task_id).await {
                    return Err("任务已取消".to_string());
                }
                if let Some(message) = recover_local_pnpm_failure(
                    app,
                    state,
                    task_id,
                    layout,
                    PnpmStep::NpmInstall,
                    &failure,
                    &output,
                )
                .await
                {
                    return Err(message);
                }
                let retryable = ordinary_exit_failure(failure.exit_code());
                let terminal_message = || failure.install_diagnostic().unwrap_or(failure.message);
                if !retryable {
                    return Err(terminal_message());
                }
                if mentions_ignored_builds(&output) {
                    match approvals.step(&output) {
                        ApprovalStep::Approve(fresh) => {
                            push_task_log(app, state, task_id, &approval_round_note(&fresh)).await;
                            continue;
                        }
                        ApprovalStep::Rewrite => {
                            push_task_log(
                                app,
                                state,
                                task_id,
                                "pnpm 拦截了构建脚本，正在批准 allowBuilds 后重试…",
                            )
                            .await;
                            continue;
                        }
                        ApprovalStep::GiveUp => {
                            return Err(build_approval_failure(&approvals, &terminal_message()));
                        }
                    }
                }
                if attempt >= MAX_ATTEMPTS {
                    return Err(terminal_message());
                }
                if !task_is_running(state, task_id).await {
                    return Err("任务已取消".to_string());
                }
                push_task_log(
                    app,
                    state,
                    task_id,
                    &format!("安装失败，正在重试（第 {attempt} 次重试）…"),
                )
                .await;
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                attempt += 1;
            }
        }
    }

    ensure_pending_builds(app, state, task_id, layout, pnpm_prog, PnpmStep::NpmInstall).await
}

async fn ensure_pending_builds<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    layout: &InstallLayout,
    pnpm_prog: &Path,
    stage: PnpmStep,
) -> Result<(), String> {
    let dir = &layout.dir;
    let pending = local_pending_builds(app, state, task_id, dir, stage).await?;
    if pending.is_empty() {
        return Ok(());
    }
    let shown = pending
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    push_task_log(
        app,
        state,
        task_id,
        &format!(
            "检测到 {} 个依赖的构建脚本未执行（{shown}…），运行 pnpm rebuild 补建…",
            pending.len()
        ),
    )
    .await;
    let mut cmd = tokio::process::Command::new(pnpm_prog);
    crate::process::hide_console(&mut cmd);
    cmd.current_dir(dir).arg("rebuild").env("CI", "true");
    run_local_pnpm_step(app, state, task_id, layout, cmd, PnpmStep::Rebuild).await?;
    let still = local_pending_builds(app, state, task_id, dir, PnpmStep::Rebuild).await?;
    if !still.is_empty() {
        let shown = still.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        return Err(format!(
            "pnpm rebuild 后仍有 {} 个依赖未完成构建: {shown}",
            still.len()
        ));
    }
    push_task_log(app, state, task_id, "依赖构建脚本补建完成").await;
    Ok(())
}

fn installed_version(version: &str, dir: PathBuf, host_id: &str) -> DshVersion {
    DshVersion {
        id: new_id("v"),
        version: version.to_string(),
        dir,
        host_id: host_id.to_string(),
    }
}

async fn verify_local_install(dir: &Path) -> Result<(), String> {
    for _ in 0..5 {
        if crate::launch::version_bin_ready(dir) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    if crate::launch::version_bin_ready(dir) {
        return Ok(());
    }
    Err(format!(
        "安装后未找到可用的 CLI 入口 {}，请查看任务日志",
        crate::launch::version_bin(dir).display()
    ))
}

async fn github_tag_exists(version: &str) -> Result<bool, String> {
    let url = crate::plugins::github_api_url(&format!(
        "/repos/{}/git/ref/tags/dsh-v{version}",
        crate::commands::DSH_REPO
    ));
    match crate::plugins::fetch_json(&url, 256 * 1024).await {
        Ok(_) => Ok(true),
        Err(e) if e.contains("HTTP 404") => Ok(false),
        Err(e) if e.contains("HTTP 403") || e.contains("HTTP 429") => Err(format!(
            "GitHub API 请求被限流，无法确认版本 {version} 是否存在；请稍后重试{e}"
        )),
        Err(e) => Err(e),
    }
}

async fn install_version_from_repo<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    layout: &mut InstallLayout,
    version: &str,
    host_id: &str,
) -> Result<DshVersion, String> {
    let tag = format!("dsh-v{version}");
    let repo_url = format!("https://github.com/{}.git", crate::commands::DSH_REPO);
    if !task_is_running(state, task_id).await {
        return Err("任务已取消".to_string());
    }
    layout.rebuildable = prepare_local_version_dir(layout)?;
    let dir = &layout.dir;
    let manifest = dir.join("apps/cli/package.json");
    let reused = read_local_file_optional(&manifest)
        .map_err(|e| format!("读取本机源码清单 {} 失败：{e}", manifest.display()))?
        .is_some();
    if !reused {
        push_task_log(
            app,
            state,
            task_id,
            &format!("该版本仅发布在 GitHub，正在克隆 {tag} 源码（浅克隆）…"),
        )
        .await;
        let mut cmd = tokio::process::Command::new("git");
        crate::process::hide_console(&mut cmd);
        cmd.args(["clone", "--depth", "1", "--branch", &tag, &repo_url])
            .arg(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("CI", "true");
        let mut output = Vec::new();
        run_streamed_command_collecting(app, state, task_id, cmd, "git clone", &mut output)
            .await
            .map_err(|failure| {
                if let Some(message) = failure.install_diagnostic() {
                    return message;
                }
                let e = failure.message;
                if e.contains("程序") || e.contains("program") || e.contains("not found") {
                    format!("源码构建需要安装 Git：{e}")
                } else {
                    e
                }
            })?;
    } else {
        push_task_log(app, state, task_id, "复用已克隆的源码目录").await;
    }

    let pnpm_prog = crate::toolchain::ensure_pnpm_for_task(app, state, task_id).await?;

    push_task_log(
        app,
        state,
        task_id,
        "安装依赖（pnpm install --frozen-lockfile），首次可能需要几分钟…",
    )
    .await;
    let mut cmd = tokio::process::Command::new(&pnpm_prog);
    crate::process::hide_console(&mut cmd);
    cmd.current_dir(dir)
        .args(["install", "--frozen-lockfile"])
        .args(crate::toolchain::pnpm_store_flags_with(
            &layout.store_dir,
            "http",
            layout.registry.as_deref(),
        ));
    crate::toolchain::apply_pnpm_network_env(&mut cmd);
    cmd.env("CI", "true");
    run_local_pnpm_step(app, state, task_id, layout, cmd, PnpmStep::SourceInstall).await?;
    ensure_pending_builds(
        app,
        state,
        task_id,
        layout,
        &pnpm_prog,
        PnpmStep::SourceInstall,
    )
    .await?;

    push_task_log(app, state, task_id, "构建（pnpm run build）…").await;
    let mut cmd = tokio::process::Command::new(&pnpm_prog);
    crate::process::hide_console(&mut cmd);
    cmd.current_dir(dir)
        .args(["run", "build"])
        .env("CI", "true");
    run_local_pnpm_step(app, state, task_id, layout, cmd, PnpmStep::SourceBuild).await?;

    verify_local_install(dir).await?;
    Ok(installed_version(version, dir.clone(), host_id))
}

const BUILD_MANIFEST_PATH: &str = "node_modules/.modules.yaml";

#[derive(Clone, Copy, PartialEq, Eq)]
enum PnpmStep {
    NpmInstall,
    SourceInstall,
    Rebuild,
    SourceBuild,
}

enum BuildManifest {
    Pending(Vec<String>),
    ReviewSourceLockfile(String),
}

impl PnpmStep {
    fn label(self) -> &'static str {
        match self {
            Self::NpmInstall => "pnpm install",
            Self::SourceInstall => "pnpm install（源码）",
            Self::Rebuild => "pnpm rebuild",
            Self::SourceBuild => "pnpm run build",
        }
    }

    fn install_modules_dir(self, version_dir: &Path) -> Option<PathBuf> {
        match self {
            Self::NpmInstall | Self::SourceInstall => Some(version_dir.join("node_modules")),
            Self::Rebuild | Self::SourceBuild => None,
        }
    }

    fn inspect(self, manifest: &str, bytes: Option<&[u8]>) -> Result<BuildManifest, String> {
        if let Some(bytes) = bytes {
            return parse_pending_builds(bytes)
                .map(BuildManifest::Pending)
                .map_err(|e| format!("解析{manifest} 失败：{e}"));
        }
        let command = self.label();
        let missing = format!("{command} 后缺少{manifest}");
        if self == Self::SourceInstall {
            Ok(BuildManifest::ReviewSourceLockfile(missing))
        } else {
            Err(missing)
        }
    }
}

async fn local_pending_builds<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    dir: &Path,
    stage: PnpmStep,
) -> Result<Vec<String>, String> {
    let path = dir.join(BUILD_MANIFEST_PATH);
    let manifest = format!("依赖构建清单 {}", path.display());
    let bytes = read_local_file_optional(&path).map_err(|e| format!("读取{manifest} 失败：{e}"))?;
    let missing = match stage.inspect(&manifest, bytes.as_deref())? {
        BuildManifest::Pending(packages) => return Ok(packages),
        BuildManifest::ReviewSourceLockfile(reason) => reason,
    };
    let lockfile = dir.join("pnpm-lock.yaml");
    let bytes = read_local_file_optional(&lockfile)
        .map_err(|e| format!("{missing}。读取源码锁文件 {} 失败：{e}", lockfile.display()))?;
    let reason = explain_source_manifest_absence(&missing, &lockfile, bytes.as_deref())?;
    push_task_log(app, state, task_id, &reason).await;
    Ok(Vec::new())
}

fn read_local_file_optional(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::{Error, ErrorKind};

    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => std::fs::read(path).map(Some),
        Ok(_) => Err(Error::new(ErrorKind::InvalidData, "该路径不是普通文件")),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            for entry in path.ancestors() {
                match std::fs::symlink_metadata(entry) {
                    Ok(metadata) if metadata.is_symlink() => {
                        std::fs::metadata(entry)?;
                    }
                    Ok(_) => break,
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn parse_pending_builds(raw: &[u8]) -> Result<Vec<String>, String> {
    let manifest = serde_json::from_slice(raw)
        .or_else(|_| serde_yaml::from_slice(raw))
        .map_err(|e| e.to_string())?;
    let serde_yaml::Value::Mapping(mut manifest) = manifest else {
        return Err("清单必须是键值映射".to_string());
    };
    if manifest
        .get("layoutVersion")
        .and_then(serde_yaml::Value::as_u64)
        != Some(5)
    {
        return Err("清单 layoutVersion 必须为整数 5".to_string());
    }
    let pending = manifest
        .remove("pendingBuilds")
        .ok_or_else(|| "清单缺少 pendingBuilds".to_string())?;
    serde_yaml::from_value(pending).map_err(|e| e.to_string())
}

fn explain_source_manifest_absence(
    missing: &str,
    lockfile: &Path,
    bytes: Option<&[u8]>,
) -> Result<String, String> {
    let path = lockfile.display();
    let bytes =
        bytes.ok_or_else(|| format!("{missing}。找不到源码锁文件 {path}，无法确认缺失原因"))?;
    let lock: serde_yaml::Mapping = serde_yaml::from_slice(bytes)
        .map_err(|e| format!("{missing}。解析源码锁文件 {path} 失败：{e}"))?;
    let has_version = lock
        .get("lockfileVersion")
        .is_some_and(|value| value.is_string() || value.is_number());
    let has_importers = lock
        .get("importers")
        .and_then(|value| value.as_mapping())
        .is_some_and(|importers| !importers.is_empty());
    let no_packages = ["packages", "snapshots"].into_iter().all(|key| {
        lock.get(key)
            .is_none_or(|value| value.as_mapping().is_some_and(|map| map.is_empty()))
    });
    if has_version && has_importers && no_packages {
        Ok(format!(
            "{missing}。源码锁文件 {path} 没有外部依赖可补建，继续构建源码"
        ))
    } else {
        Err(format!(
            "{missing}。源码锁文件 {path} 无法证明没有外部依赖，无法确认缺失原因"
        ))
    }
}

enum StreamPipe {
    Out(tokio::process::ChildStdout),
    Err(tokio::process::ChildStderr),
}

impl tokio::io::AsyncRead for StreamPipe {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            StreamPipe::Out(p) => std::pin::Pin::new(p).poll_read(cx, buf),
            StreamPipe::Err(p) => std::pin::Pin::new(p).poll_read(cx, buf),
        }
    }
}

async fn stream_pipe<R: tauri::Runtime, P: tokio::io::AsyncRead + Unpin>(
    app: tauri::AppHandle<R>,
    task_id: String,
    pipe: P,
    collected: Arc<Mutex<Vec<String>>>,
) {
    let state = app.state::<AppState>();
    let mut reader = BufReader::new(pipe);
    let mut pending: Vec<u8> = Vec::new();
    let mut discarding = false;
    loop {
        let (whole_line, taken) = {
            let available = match reader.fill_buf().await {
                Ok([]) => break,
                Ok(bytes) => bytes,
                Err(_) => break,
            };
            match available.iter().position(|byte| *byte == b'\n') {
                Some(at) => {
                    if !discarding {
                        pending.extend_from_slice(&available[..at]);
                    }
                    (true, at + 1)
                }
                None => {
                    if !discarding {
                        pending.extend_from_slice(available);
                    }
                    (false, available.len())
                }
            }
        };
        reader.consume(taken);
        if pending.len() > crate::remote::MAX_LOG_LINE_BYTES {
            let cut = cut_line_prefix(&pending);
            pending.clear();
            if let Some(line) = record_stream_line(&app, &state, &task_id, cut).await {
                collect_command_line(&mut *collected.lock().await, line);
            }
            if let Some(line) = record_stream_line(
                &app,
                &state,
                &task_id,
                format!(
                    "输出有一行超过 {} 字节，已截断",
                    crate::remote::MAX_LOG_LINE_BYTES
                ),
            )
            .await
            {
                collect_command_line(&mut *collected.lock().await, line);
            }
            discarding = !whole_line;
            continue;
        }
        if whole_line {
            if !discarding {
                let line = String::from_utf8_lossy(&pending).to_string();
                if let Some(line) = record_stream_line(&app, &state, &task_id, line).await {
                    collect_command_line(&mut *collected.lock().await, line);
                }
            }
            pending.clear();
            discarding = false;
        }
    }
    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending).to_string();
        if let Some(line) = record_stream_line(&app, &state, &task_id, line).await {
            collect_command_line(&mut *collected.lock().await, line);
        }
    }
}

fn cut_line_prefix(pending: &[u8]) -> String {
    if pending.windows(3).any(|part| part == b"://") {
        return "[含 URL 的超长行已省略]".to_string();
    }
    let mut end = crate::remote::CUT_LINE_PREFIX_BYTES.min(pending.len());
    while end > 0 && std::str::from_utf8(&pending[..end]).is_err() {
        end -= 1;
    }
    String::from_utf8_lossy(&pending[..end]).to_string()
}

async fn record_stream_line<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    line: String,
) -> Option<String> {
    let line = line.trim_end_matches(['\r', '\n']).to_string();
    if line.is_empty() {
        return None;
    }
    let mut tasks = state.tasks.lock().await;
    if let Some(task) = tasks
        .get_mut(task_id)
        .filter(|task| task.state == TaskState::Running)
    {
        push_log_locked(task, &line);
        task.percent = (task.percent + 1).min(90);
        emit_log(app, task_id, task.logs.last().unwrap());
        if task.logs.len() % 20 == 0 {
            emit_progress(app, task_id, TaskState::Running, task.percent, None, None);
        }
    }
    Some(line)
}

pub(crate) fn push_log_locked(task: &mut TaskInfo, line: &str) {
    if task.logs.len() >= MAX_LOG_LINES {
        task.logs.remove(0);
    }
    let line = crate::applog::redact_urls(line);
    let mut end = line.len().min(crate::remote::MAX_LOG_LINE_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    task.logs.push(line[..end].to_string());
}

pub(crate) fn emit_progress<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    id: &str,
    state: TaskState,
    percent: u32,
    message: Option<String>,
    instance_id: Option<String>,
) {
    let _ = app.emit(
        TASK_PROGRESS_EVENT,
        TaskProgress {
            id: id.to_string(),
            state,
            percent,
            message,
            instance_id,
        },
    );
}

fn emit_log<R: tauri::Runtime>(app: &tauri::AppHandle<R>, id: &str, line: &str) {
    let _ = app.emit(
        TASK_LOG_EVENT,
        TaskLog {
            id: id.to_string(),
            line: line.to_string(),
        },
    );
}

struct LocalCommandFailure {
    message: String,
    cause: LocalCommandFailureCause,
    diagnostic: Option<String>,
}

enum LocalCommandFailureCause {
    Other,
    Spawn(std::io::Error),
    Exit(std::process::ExitStatus),
}

impl LocalCommandFailure {
    fn spawn(what: &str, error: std::io::Error) -> Self {
        Self {
            message: format!("{what} 启动失败: {error}（请确认已安装 Node.js 与 pnpm）"),
            cause: LocalCommandFailureCause::Spawn(error),
            diagnostic: None,
        }
    }

    fn exit_code(&self) -> Option<i32> {
        match self.cause {
            LocalCommandFailureCause::Exit(status) => status.code(),
            _ => None,
        }
    }

    fn install_diagnostic(&self) -> Option<String> {
        self.diagnostic.clone()
    }

    async fn save_diagnostic(
        &mut self,
        data_dir: &Path,
        task_id: &str,
        what: &str,
        logs: &[String],
    ) {
        let failure = match &self.cause {
            LocalCommandFailureCause::Spawn(error)
                if error.kind() == std::io::ErrorKind::OutOfMemory =>
            {
                format!("{what} 启动失败：内存不够（{error}）")
            }
            LocalCommandFailureCause::Exit(status) => {
                let code = status.code();
                let raw = code.map_or_else(|| status.to_string(), |code| format!("退出码 {code}"));
                let Some(reason) = install_exit_diagnostic(logs, code, &raw) else {
                    return;
                };
                format!("{what} 失败：{reason}")
            }
            _ => return,
        };
        self.diagnostic = Some(save_install_diagnostic(data_dir, task_id, &failure, logs).await);
    }
}

impl From<String> for LocalCommandFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            cause: LocalCommandFailureCause::Other,
            diagnostic: None,
        }
    }
}

async fn save_install_diagnostic(
    data_dir: &Path,
    task_id: &str,
    failure: &str,
    output: &[String],
) -> String {
    use tokio::io::AsyncWriteExt;

    crate::log_warn!("安装任务 {task_id}：{failure}");

    let log_dir = data_dir.join("logs");
    let path = log_dir.join(format!("install-{task_id}.log"));
    let saved = async {
        tokio::fs::create_dir_all(&log_dir).await?;
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = tokio::io::BufWriter::new(options.open(&path).await?);
        file.write_all(failure.as_bytes()).await?;
        for line in output {
            file.write_all(b"\n").await?;
            file.write_all(crate::applog::redact_urls(line).as_bytes())
                .await?;
        }
        file.write_all(b"\n\n").await?;
        file.flush().await
    }
    .await;

    match saved {
        Ok(()) => format!("{failure}。本机日志：{}", path.display()),
        Err(error) => format!(
            "{failure}。无法写入本机安装日志（{}）：{error}。请查看任务日志。",
            path.display()
        ),
    }
}

#[cfg(test)]
async fn run_streamed_command<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    cmd: tokio::process::Command,
    what: &str,
) -> Result<(), String> {
    let mut ignored = Vec::new();
    run_streamed_command_collecting(app, state, task_id, cmd, what, &mut ignored)
        .await
        .map_err(|failure| failure.diagnostic.unwrap_or(failure.message))
}

async fn run_streamed_command_collecting<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, AppState>,
    task_id: &str,
    mut cmd: tokio::process::Command,
    what: &str,
    output: &mut Vec<String>,
) -> Result<(), LocalCommandFailure> {
    let cmdline = {
        let std_cmd = cmd.as_std();
        let mut s = std_cmd.get_program().to_string_lossy().to_string();
        for arg in std_cmd.get_args() {
            s.push(' ');
            s.push_str(&arg.to_string_lossy());
        }
        s
    };
    push_task_log(app, state, task_id, &format!("$ {cmdline}")).await;
    crate::log_debug!("run_streamed_command[{what}]: {cmdline}");

    crate::proxy::apply_to_command(&mut cmd)?;

    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);

    let (shared_child, stdout, stderr, local_install) = {
        let mut tasks = state.tasks.lock().await;
        let task = tasks
            .get_mut(task_id)
            .filter(|task| task.state == TaskState::Running)
            .ok_or_else(|| "任务已取消".to_string())?;
        let local_install =
            task.holds_install_slot() && task.host_id == crate::config::LOCAL_HOST_ID;
        let mut child = match cmd.kill_on_drop(true).spawn() {
            Ok(child) => child,
            Err(error) => {
                drop(tasks);
                let mut failure = LocalCommandFailure::spawn(what, error);
                if local_install {
                    failure
                        .save_diagnostic(&state.data_dir, task_id, what, &[])
                        .await;
                }
                return Err(failure);
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let shared_child = Arc::new(Mutex::new(Some(child)));
        task.child = Some(shared_child.clone());
        (shared_child, stdout, stderr, local_install)
    };

    let collected: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut pipe_readers = Vec::new();
    for pipe in [stdout.map(StreamPipe::Out), stderr.map(StreamPipe::Err)]
        .into_iter()
        .flatten()
    {
        let app2 = app.clone();
        let tid = task_id.to_string();
        let collected = collected.clone();
        pipe_readers.push(tauri::async_runtime::spawn(async move {
            stream_pipe(app2, tid, pipe, collected).await;
        }));
    }

    {
        let app2 = app.clone();
        let tid = task_id.to_string();
        let hb_child = shared_child.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
                let still_running = {
                    let mut guard = hb_child.lock().await;
                    match guard.as_mut() {
                        Some(c) => matches!(c.try_wait(), Ok(None)),
                        None => false,
                    }
                };
                if !still_running {
                    break;
                }
                let state = app2.state::<AppState>();
                let mut tasks = state.tasks.lock().await;
                let Some(task) = tasks.get_mut(&tid) else {
                    break;
                };
                if task.state != TaskState::Running {
                    break;
                }
                if task.percent < 90 {
                    task.percent = (task.percent + 2).min(90);
                } else if task.percent < 99 {
                    task.percent += 1;
                } else {
                    break;
                }
                emit_progress(&app2, &tid, TaskState::Running, task.percent, None, None);
            }
        });
    }

    let status = loop {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let mut guard = shared_child.lock().await;
        let Some(child) = guard.as_mut() else {
            return Err("任务已取消".to_string().into());
        };
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => continue,
            Err(e) => return Err(format!("{what} 等待失败: {e}").into()),
        }
    };

    {
        let mut tasks = state.tasks.lock().await;
        if let Some(task) = tasks.get_mut(task_id) {
            task.child = None;
        }
    }

    for reader in pipe_readers {
        let _ = reader.await;
    }
    output.extend(collected.lock().await.iter().cloned());

    if !status.success() {
        let logs = &*output;
        let is_error_line = |l: &str| {
            let s = l.to_lowercase();
            s.contains("err_pnpm")
                || s.contains("error")
                || s.contains("aborted")
                || s.contains("failed")
                || s.contains("timeout")
        };
        let summary = match logs.iter().rposition(|l| is_error_line(l)) {
            Some(i) => logs[i..]
                .iter()
                .filter(|l| !l.trim().is_empty())
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(" | "),
            None => {
                let mut tail: Vec<String> = logs
                    .iter()
                    .rev()
                    .filter(|l| !l.trim().is_empty())
                    .take(3)
                    .cloned()
                    .collect();
                tail.reverse();
                tail.join(" | ")
            }
        };
        let summary = if summary.is_empty() {
            format!("{what} 退出码 {status}（子进程未输出任何日志）")
        } else {
            summary
        };
        crate::log_warn!("{what} 失败（{status}）: {summary}");
        let mut failure = LocalCommandFailure {
            message: format!("{what} 失败: {summary}"),
            cause: LocalCommandFailureCause::Exit(status),
            diagnostic: None,
        };
        if local_install && task_is_running(state, task_id).await {
            failure
                .save_diagnostic(&state.data_dir, task_id, what, output)
                .await;
        }
        return Err(failure);
    }
    crate::log_debug!("run_streamed_command[{what}]: 完成");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_version_string_accepts_semver_shapes() {
        assert!(valid_version_string("1.2.3"));
        assert!(valid_version_string("0.1.3-alpha.2"));
        assert!(valid_version_string("0.2.0-rc.8+build.1"));
        assert!(valid_version_string("22.14.0"));
    }

    #[test]
    fn valid_version_string_rejects_path_segments() {
        assert!(!valid_version_string(""));
        assert!(!valid_version_string(".."));
        assert!(!valid_version_string("../evil"));
        assert!(!valid_version_string("a/b"));
        assert!(!valid_version_string("a\\b"));
        assert!(!valid_version_string("v1.2.3\n"));
        assert!(!valid_version_string("1.2.3 "));
        assert!(!valid_version_string("../../evil"));
        assert!(!valid_version_string(&"1".repeat(65)));
    }

    #[test]
    fn pending_builds_empty_inline_list_is_not_confused_by_following_keys() {
        let raw = r#"{
  "layoutVersion": 5,
  "pendingBuilds": [],
  "publicHoistPattern": [],
  "registries": {
    "default": "https://registry.npmjs.org/"
  }
}"#;
        assert!(parse_pending_builds(raw.as_bytes()).unwrap().is_empty());
    }

    #[test]
    fn pending_builds_reads_json_with_a_long_hoisted_dependency_key() {
        let dependency = format!("@scope/package@1.0.0({})", "peer@1.0.0".repeat(110));
        let raw = serde_json::json!({
            "hoistedDependencies": { (dependency): { "@scope/package": "private" } },
            "layoutVersion": 5,
            "pendingBuilds": ["koffi@3.2.1"]
        });
        let bytes = serde_json::to_vec_pretty(&raw).unwrap();
        assert_eq!(parse_pending_builds(&bytes).unwrap(), ["koffi@3.2.1"]);
    }

    #[test]
    fn pending_builds_reads_populated_block_list() {
        let raw = "layoutVersion: 5\npendingBuilds:\n  - koffi@3.2.1\n  - protobufjs@7.6.6\npublicHoistPattern: []\n";
        assert_eq!(
            parse_pending_builds(raw.as_bytes()).unwrap(),
            vec!["koffi@3.2.1".to_string(), "protobufjs@7.6.6".to_string()]
        );
    }

    #[test]
    fn an_unrelated_mapping_is_not_a_build_manifest() {
        assert!(parse_pending_builds(br#"{"other": 1}"#).is_err());
    }

    fn test_tmp_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tmp")
    }

    fn patch_fixture(profile: &str, raw: &str) -> std::path::PathBuf {
        let root = test_tmp_dir().join(format!(
            "dsh-lan-bind-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = root.join("profiles").join(profile);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cordis.patch.yml"), raw).unwrap();
        root
    }

    const MANAGED_BLOCK: &str = "# --- remote-web-ui lan-bind block (managed - do not edit) ---\n\
- id: webserver\n  \
name: '@deepseek-ai/dsh-host-webserver'\n  \
config:\n    host: '0.0.0.0'\n    port: 3080\n    compression: gzip\n\
# --- end remote-web-ui lan-bind block ---\n";

    #[test]
    fn assert_lan_bind_port_rewrites_only_the_managed_port() {
        let home = patch_fixture("web", MANAGED_BLOCK);
        crate::profile::assert_profile_lan_bind_port(&home, "web", 3099).unwrap();
        let text = std::fs::read_to_string(home.join("profiles/web/cordis.patch.yml")).unwrap();
        assert!(text.contains("port: 3099"), "{text}");
        assert!(!text.contains("port: 3080"), "{text}");
        assert!(text.contains("host: '0.0.0.0'"), "{text}");
        assert!(text.contains("compression: gzip"), "{text}");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn assert_lan_bind_port_leaves_unmanaged_profiles_alone() {
        let home = patch_fixture("web", "[]\n\n- id: webserver\n  config:\n    port: 3080\n");
        crate::profile::assert_profile_lan_bind_port(&home, "web", 3099).unwrap();
        let text = std::fs::read_to_string(home.join("profiles/web/cordis.patch.yml")).unwrap();
        assert_eq!(text, "[]\n\n- id: webserver\n  config:\n    port: 3080\n");

        crate::profile::assert_profile_lan_bind_port(&home, "absent", 3099).unwrap();
        assert!(!home.join("profiles/absent").exists());
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn assert_lan_bind_port_refuses_path_traversal_profile() {
        let home = patch_fixture("web", MANAGED_BLOCK);
        for profile in ["../web", "..", "/tmp/evil"] {
            assert!(crate::profile::assert_profile_lan_bind_port(&home, profile, 3099).is_err());
        }
        let text = std::fs::read_to_string(home.join("profiles/web/cordis.patch.yml")).unwrap();
        assert!(text.contains("port: 3080"), "{text}");
        std::fs::remove_dir_all(&home).ok();
    }

    use crate::remote::testing::{marked, FakeAnswer, FakeCall, FakeTransport};
    use crate::ssh::RemoteHost;
    use std::sync::Arc;

    const REMOTE_DATA_DIR: &str = "/home/demo/.local/share/dsh-launcher";

    fn remote_host() -> Host {
        Host {
            id: "host-lab".into(),
            display_name: "服务器".into(),
            ssh_target: "lab".into(),
            registry: Some("https://mirror.example/npm".into()),
            extra_env: [(
                "HTTPS_PROXY".to_string(),
                "http://10.0.0.1:8080".to_string(),
            )]
            .into_iter()
            .collect(),
            data_dir: Some(PathBuf::from(REMOTE_DATA_DIR)),
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        }
    }

    fn remote_target() -> RemoteHost {
        RemoteHost {
            id: "host-lab".into(),
            target: "lab".into(),
            socket: PathBuf::from("/tmp/dsh-launcher-t5.sock"),
        }
    }

    fn state_with(transport: Arc<dyn crate::ssh::HostTransport>) -> AppState {
        let root = test_tmp_dir().join(new_id("install-test"));
        AppState {
            config_path: root.join("config.json"),
            data_dir: root,
            config: std::sync::Mutex::new(crate::config::Config::default()),
            running: tokio::sync::Mutex::new(Default::default()),
            lifecycle: Default::default(),
            tasks: tokio::sync::Mutex::new(Default::default()),
            host_transport: transport,
            connections: Default::default(),
            remote_scan: std::sync::Mutex::new(std::collections::HashSet::new()),
            forwards: Default::default(),
        }
    }

    fn install_app(state: AppState) -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_app();
        app.manage(state);
        app
    }

    async fn running_install_task(app: &tauri::App<tauri::test::MockRuntime>, id: &str) {
        let state = app.state::<AppState>();
        let mut tasks = state.tasks.lock().await;
        tasks.insert(
            id.to_string(),
            TaskInfo {
                id: id.to_string(),
                kind: "install-version".to_string(),
                label: "下载 DSH 并创建实例".to_string(),
                version: "0.1.0-rc.6".to_string(),
                host_id: "host-lab".to_string(),
                state: TaskState::Running,
                percent: 0,
                created_at: now_millis(),
                message: None,
                instance_id: None,
                instance_name: None,
                reserved_home_path: None,
                install_worker_active: true,
                instance_setup: Default::default(),
                logs: Vec::new(),
                child: None,
                remote: None,
            },
        );
    }

    async fn run_source_install_task(
        app: &tauri::App<tauri::test::MockRuntime>,
        host: &Host,
    ) -> TaskInfo {
        running_install_task(app, "t-source").await;
        let state = app.state::<AppState>();
        let home = host
            .dedicated_home_path(&state.data_dir, "0.1.0-rc.6")
            .unwrap();
        {
            let mut tasks = state.tasks.lock().await;
            let task = tasks.get_mut("t-source").unwrap();
            task.host_id = host.id.clone();
            task.reserved_home_path = Some(home);
        }
        run_create_instance_task(
            app.handle(),
            &state,
            InstallRequest {
                task_id: "t-source",
                name: "0.1.0-rc.6",
                version: "0.1.0-rc.6",
                reserved_home_path: None,
                host,
            },
            async |version| {
                assert_eq!(version, "0.1.0-rc.6");
                Ok(true)
            },
        )
        .await;
        let task = state.tasks.lock().await["t-source"].clone();
        let cfg = state.config.lock().unwrap();
        if task.state == TaskState::Done {
            let instance = cfg
                .instances
                .iter()
                .find(|i| Some(&i.id) == task.instance_id.as_ref())
                .unwrap();
            assert_eq!(instance.host_id, host.id);
            assert!(cfg.versions.iter().any(|v| v.id == instance.version_id
                && v.version == "0.1.0-rc.6"
                && v.host_id == host.id));
        } else {
            assert!(cfg.instances.is_empty() && cfg.versions.is_empty());
        }
        task
    }

    #[tokio::test]
    async fn a_finished_task_keeps_only_its_tail_and_the_newest_few_are_kept() {
        let app = install_app(state_with(crate::remote::testing::idle()));
        let state = app.state::<AppState>();
        let total = MAX_FINISHED_TASKS + 5;
        {
            let mut tasks = state.tasks.lock().await;
            for index in 0..total {
                let id = format!("t-{index}");
                tasks.insert(
                    id.clone(),
                    TaskInfo {
                        id,
                        kind: "install-version".to_string(),
                        label: "下载 DSH 并创建实例".to_string(),
                        version: "0.1.0-rc.6".to_string(),
                        host_id: "host-lab".to_string(),
                        state: TaskState::Running,
                        percent: 10,
                        created_at: index as i64,
                        message: None,
                        instance_id: None,
                        instance_name: None,
                        reserved_home_path: None,
                        install_worker_active: true,
                        instance_setup: Default::default(),
                        logs: (0..MAX_LOG_LINES)
                            .map(|line| format!("第 {line} 行"))
                            .collect(),
                        child: None,
                        remote: None,
                    },
                );
            }
        }

        for index in 0..total {
            let id = format!("t-{index}");
            let result = if index == total - 1 {
                cancel_install(app.handle().clone(), &state, &id)
                    .await
                    .unwrap();
                Err("任务已取消".to_string())
            } else if index == total - 2 {
                Err("依赖安装失败".to_string())
            } else {
                Ok(())
            };
            finish_task(app.handle(), &state, &id, result, |_, ()| {}).await;
        }

        {
            let mut tasks = state.tasks.lock().await;
            tasks.insert(
                "t-running".to_string(),
                TaskInfo {
                    id: "t-running".to_string(),
                    kind: "install-version".to_string(),
                    label: "下载 DSH 并创建实例".to_string(),
                    version: "0.2.0-rc.2".to_string(),
                    host_id: "host-lab".to_string(),
                    state: TaskState::Running,
                    percent: 40,
                    created_at: total as i64,
                    message: None,
                    instance_id: None,
                    instance_name: None,
                    reserved_home_path: None,
                    install_worker_active: true,
                    instance_setup: Default::default(),
                    logs: vec!["正在下载".to_string(), "正在解包".to_string()],
                    child: None,
                    remote: None,
                },
            );
        }

        {
            let tasks = state.tasks.lock().await;
            assert_eq!(
                tasks.len(),
                MAX_FINISHED_TASKS + 1,
                "终态任务只保留最近的那些，运行中的那条一直在"
            );
            assert!(
                !tasks.contains_key("t-0"),
                "最旧的终态任务该被淘汰：{:?}",
                tasks.keys().collect::<Vec<_>>()
            );
            let newest = tasks
                .get(&format!("t-{}", total - 1))
                .expect("最新的那条要留下");
            assert_eq!(
                newest.logs.len(),
                TERMINAL_LOG_LINES,
                "终态任务的日志只留尾巴"
            );
            let last_line = format!("第 {} 行", MAX_LOG_LINES - 1);
            assert_eq!(newest.logs.last(), Some(&last_line));
        }

        let listed = list_tasks(app.state::<AppState>()).await.unwrap();
        assert!(listed
            .iter()
            .filter(|task| task.state == TaskState::Done)
            .all(|task| task.logs.is_empty()));
        for terminal_state in [TaskState::Error, TaskState::Cancelled] {
            let task = listed
                .iter()
                .find(|task| task.state == terminal_state)
                .unwrap();
            assert_eq!(task.logs.len(), TERMINAL_LOG_LINES);
            let suffix = if task.state == TaskState::Error {
                "error: 依赖安装失败".to_string()
            } else {
                format!("第 {} 行", MAX_LOG_LINES - 1)
            };
            assert_eq!(task.logs.last(), Some(&suffix));
        }
        let running = listed
            .iter()
            .find(|task| task.id == "t-running")
            .expect("运行中的任务也在列表里");
        assert_eq!(
            running.logs,
            vec!["正在下载".to_string(), "正在解包".to_string()],
            "运行中的任务保留日志尾巴，页面打开时能看到"
        );
    }

    #[tokio::test]
    async fn a_pipe_line_that_never_ends_is_cut_at_the_cap() {
        let app = install_app(state_with(crate::remote::testing::idle()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();

        let mut output = "x"
            .repeat(crate::remote::MAX_LOG_LINE_BYTES + 4096)
            .into_bytes();
        output.extend_from_slice("\n最后一行\n".as_bytes());
        stream_pipe(
            app.handle().clone(),
            "t-1".to_string(),
            &output[..],
            Arc::new(Mutex::new(Vec::new())),
        )
        .await;

        let tasks = state.tasks.lock().await;
        let logs = &tasks.get("t-1").unwrap().logs;
        assert!(
            logs.iter()
                .all(|line| line.len() <= crate::remote::MAX_LOG_LINE_BYTES),
            "任何一行都不该超过上限：{:?}",
            logs.iter().map(String::len).collect::<Vec<_>>()
        );
        assert_eq!(
            logs.len(),
            3,
            "被切断的那一行只留下替身和一句说明，其余全部丢弃：{logs:?}"
        );
        assert_eq!(logs[0].len(), crate::remote::CUT_LINE_PREFIX_BYTES);
        assert!(logs[1].contains("已截断"), "截断要说明：{logs:?}");
        assert_eq!(
            logs.last().map(String::as_str),
            Some("最后一行"),
            "截断之后的行照常记录"
        );
    }

    #[tokio::test]
    async fn a_remote_log_line_truncated_across_pages_does_not_report_oom_from_its_suffix() {
        let page = "x".repeat(crate::remote::MAX_TAIL_BYTES);
        let tail = "Out of memory\n最后一行\n<<<DSH-EXIT>>>137<<<DSH-END>>>";
        let fake = FakeTransport::new();
        for text in [page.as_str(), page.as_str(), tail] {
            fake.answering(FakeAnswer::stdout(
                crate::remote::testing::tail_stdout_after_exit(text, 0),
            ));
        }
        let app = install_app(state_with(fake.clone()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let run = RemoteRun {
            host: remote_target(),
            pid: 4242,
        };

        let (outcome, output) = follow_remote_log(
            app.handle(),
            &state,
            "t-1",
            &state.host_transport,
            &run,
            "install.log",
            "安装",
        )
        .await
        .unwrap();

        let code = outcome.status(&output, "install.log").unwrap();
        assert_eq!(code, 137);
        let message = remote_install_failure(&output, Some(code), "install.log");
        assert!(message.contains("原因待确认"), "{message}");
        assert_eq!(output.len(), 3);
        assert_eq!(output[0], "x".repeat(crate::remote::CUT_LINE_PREFIX_BYTES));
        assert!(output[1].contains("已截断"));
        assert_eq!(output[2], "最后一行");
    }

    #[tokio::test]
    async fn a_complete_overlong_remote_log_line_is_truncated_without_exposing_a_url() {
        let max = crate::remote::MAX_LOG_LINE_BYTES;
        let complete = "y".repeat(max);
        let page = format!(
            "{}\nhttps://fixture:example-password{}@example.test/\n{complete}\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n",
            "x".repeat(max + 1),
            "x".repeat(max),
        );
        let fake = FakeTransport::new().answering(FakeAnswer::stdout(
            crate::remote::testing::tail_stdout_after_exit(&page, 0),
        ));
        let app = install_app(state_with(fake));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let run = RemoteRun {
            host: remote_target(),
            pid: 4242,
        };

        let (outcome, output) = follow_remote_log(
            app.handle(),
            &state,
            "t-1",
            &state.host_transport,
            &run,
            "install.log",
            "安装",
        )
        .await
        .unwrap();

        assert_eq!(outcome.status(&output, "install.log").unwrap(), 1);
        assert_eq!(output.len(), 5);
        assert_eq!(output[0], "x".repeat(crate::remote::CUT_LINE_PREFIX_BYTES));
        assert!(output[1].contains("已截断"));
        assert!(output[2].contains("URL") && !output[2].contains("example-password"));
        assert!(output[3].contains("已截断"));
        assert_eq!(output[4], complete);
    }

    const IGNORED_BUILDS_LOG: &str = "Progress: resolved 531, reused 0, downloaded 534, added 531, done\n\
Error: ERR_PNPM_IGNORED_BUILDS\n  \u{00d7} adding a new package\n  \
\u{2570}\u{2500}\u{25b6} Ignored build scripts: @deepseek-ai/dsh-subprocess-local@0.2.0-rc.2,\n      \
@google/genai@2.21.0, koffi@3.1.1, node-pty@1.2.0-beta.15,\n      protobufjs@7.6.6\n  \
help: Run \"pnpm approve-builds\" to pick which dependencies should be allowed\n        to run scripts.\n\
<<<DSH-EXIT>>>1<<<DSH-END>>>\n";

    const POSTINSTALL_FAILURE_LOG: &str =
        "Progress: resolved 531, reused 0, downloaded 534, added 531, done\n\
protobufjs@7.6.6 postinstall: `node scripts/postinstall` exited with exit status: 127\n\
<<<DSH-EXIT>>>127<<<DSH-END>>>\n";

    fn answer_one_install_round(fake: &Arc<FakeTransport>, log: &str) {
        fake.answering(FakeAnswer::failed(2, "没有工作区文件"))
            .answering(FakeAnswer::stdout(marked(r#"{"replaced":true}"#)))
            .answering(FakeAnswer::Pid(4242))
            .answering(FakeAnswer::stdout(
                crate::remote::testing::tail_stdout_after_exit(log, log.len() as u64),
            ));
        if !log.contains("<<<DSH-EXIT>>>") {
            fake.answering(FakeAnswer::stdout(
                crate::remote::testing::tail_stdout_after_exit("", log.len() as u64),
            ));
        }
    }

    #[tokio::test]
    async fn a_remote_install_that_keeps_refusing_build_scripts_ends_in_a_failure() {
        let fake = FakeTransport::new();
        for _ in 0..8 {
            answer_one_install_round(&fake, IGNORED_BUILDS_LOG);
        }
        let app = install_app(state_with(fake.clone()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let layout = install_layout(&remote_host(), Path::new("/launcher"), "0.1.0-rc.6").unwrap();

        let outcome = install_remote_from_npm(
            app.handle(),
            &state,
            "t-1",
            &remote_target(),
            &layout,
            Path::new("/home/demo/.local/share/pnpm/pnpm"),
            "0.1.0-rc.6",
        )
        .await;

        let err = outcome.expect_err("同一份拒绝一直重试下去不是安装成功");
        let starts = fake
            .calls()
            .iter()
            .filter(|call| matches!(call, FakeCall::Spawn(_)))
            .count();
        assert!(
            starts <= 3,
            "同一份拒绝不能被反复重试，一共起了 {starts} 次安装"
        );
        assert!(
            matches!(&err, RemoteStepFailure::Confirmed(_)),
            "这是安装自己的失败，那半棵树可以清掉：{err:?}"
        );
        let said = err.message();
        assert!(
            said.contains("构建脚本"),
            "失败要说清是构建脚本批准这一步：{said}"
        );
        assert!(said.contains("koffi"), "理由要点出 pnpm 报出的包名：{said}");
        assert!(said.contains("allowBuilds"), "要说清试过什么办法：{said}");
    }

    #[tokio::test]
    async fn a_remote_install_approves_the_packages_that_machine_reported() {
        let fake = FakeTransport::new();
        answer_one_install_round(&fake, IGNORED_BUILDS_LOG);
        answer_one_install_round(
            &fake,
            "Done in 30.9s using pnpm v12.11.2\n<<<DSH-EXIT>>>0<<<DSH-END>>>\n",
        );
        fake.answering(empty_build_manifest_reply());
        let app = install_app(state_with(fake.clone()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let layout = install_layout(&remote_host(), Path::new("/launcher"), "0.1.0-rc.6").unwrap();

        let outcome = install_remote_from_npm(
            app.handle(),
            &state,
            "t-1",
            &remote_target(),
            &layout,
            Path::new("/home/demo/.local/share/pnpm/pnpm"),
            "0.1.0-rc.6",
        )
        .await;
        assert!(outcome.is_ok(), "{outcome:?}");

        use base64::Engine as _;
        let replacement =
            regex::Regex::new(r"printf %s [^A-Za-z0-9]*([A-Za-z0-9+/=]{24,})").unwrap();
        let written: Vec<String> = fake
            .calls()
            .iter()
            .filter_map(|call| match call {
                FakeCall::Run(script) => replacement.captures(script).map(|parts| {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(&parts[1])
                        .unwrap();
                    String::from_utf8(bytes).unwrap()
                }),
                _ => None,
            })
            .collect();
        assert_eq!(written.len(), 2, "每一轮都要写出这一轮的清单：{written:?}");
        let approved = written.last().unwrap();
        assert!(approved.contains("  koffi: true"), "{approved}");
        assert!(approved.contains("  node-pty: true"), "{approved}");
        assert!(
            approved.contains("\"@deepseek-ai/dsh-subprocess-local\": true"),
            "{approved}"
        );
    }

    #[tokio::test]
    async fn a_build_script_failure_after_approval_is_not_reported_as_an_unknown_approval() {
        let fake = FakeTransport::new();
        answer_one_install_round(&fake, IGNORED_BUILDS_LOG);
        answer_one_install_round(&fake, POSTINSTALL_FAILURE_LOG);
        answer_one_install_round(&fake, POSTINSTALL_FAILURE_LOG);
        answer_one_install_round(&fake, POSTINSTALL_FAILURE_LOG);

        let app = install_app(state_with(fake.clone()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let mut layout =
            install_layout(&remote_host(), Path::new("/launcher"), "0.1.0-rc.6").unwrap();
        layout.path_dirs = vec!["/home/demo/.nvm/versions/node/v22.14.0/bin".to_string()];

        let outcome = run_remote_install_steps(
            app.handle(),
            &state,
            "t-1",
            &remote_target(),
            &layout,
            Path::new("/home/demo/.local/share/pnpm/pnpm"),
            "0.1.0-rc.6",
            true,
        )
        .await;

        let said = outcome.expect_err("postinstall 失败不是安装成功");
        assert!(
            said.contains("构建脚本执行失败"),
            "要说清是依赖的构建脚本失败：{said}"
        );
        assert!(said.contains("protobufjs"), "要点出失败的包：{said}");
        assert!(
            !said.contains("还不认识的批准方式"),
            "第 1 轮的拒绝不能拿来解释后面的失败：{said}"
        );

        let spawns: Vec<String> = fake
            .calls()
            .iter()
            .filter_map(|call| match call {
                FakeCall::Spawn(script) => Some(script.clone()),
                _ => None,
            })
            .collect();
        assert_version_cleanups(&fake, &layout, 0);
        assert_eq!(spawns.len(), 4, "一轮批准构建脚本加三轮失败：{spawns:?}");
        for script in &spawns {
            assert!(
                script
                    .contains("export PATH='/home/demo/.nvm/versions/node/v22.14.0/bin':\"$PATH\""),
                "安装命令的 PATH 要带 node 目录：{script}"
            );
        }
    }

    fn assert_version_cleanups(fake: &FakeTransport, layout: &InstallLayout, expected: usize) {
        let calls = fake.calls();
        let cleanup_scripts: Vec<_> = calls
            .iter()
            .filter_map(|call| match call {
                FakeCall::Run(script) if script.contains("rm -rf") => Some(script),
                _ => None,
            })
            .collect();
        assert_eq!(cleanup_scripts.len(), expected);
        for script in cleanup_scripts {
            assert!(script.contains(layout.dir.to_str().unwrap()), "{script}");
            assert!(
                !script.contains(layout.store_dir.to_str().unwrap()),
                "{script}"
            );
        }
    }

    #[tokio::test]
    async fn a_source_manifest_read_error_does_not_delete_or_build_the_checkout() {
        for reply in [
            FakeAnswer::failed(3, "Permission denied"),
            FakeAnswer::fail(crate::ssh::HostErrorKind::Unreachable, "connection closed"),
            FakeAnswer::stdout(marked(r#"{"data":"invalid base64"}"#)),
        ] {
            let fake = FakeTransport::new().answering(reply);
            let app = install_app(state_with(fake.clone()));
            running_install_task(&app, "t-1").await;
            let state = app.state::<AppState>();
            let layout =
                install_layout(&remote_host(), Path::new("/launcher"), "0.1.0-rc.6").unwrap();

            let err = run_remote_install_steps(
                app.handle(),
                &state,
                "t-1",
                &remote_target(),
                &layout,
                Path::new("/usr/bin/pnpm"),
                "0.1.0-rc.6",
                false,
            )
            .await
            .unwrap_err();

            assert!(
                err.contains("读取远端源码清单") && err.contains("未继续清理"),
                "{err}"
            );
            assert!(matches!(fake.calls().as_slice(), [FakeCall::Run(script)]
                if script.contains("apps/cli/package.json")));
            assert_version_cleanups(&fake, &layout, 0);
        }
    }

    #[tokio::test]
    async fn remote_install_reports_memory_exhaustion_only_with_evidence() {
        let oom =
            "FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory";
        let cases = [
            ("Killed", Some(1), "原因待确认"),
            (
                "pkg postinstall$ node setup.js\nKilled",
                Some(137),
                "原因待确认",
            ),
            ("Killed", None, "原因待确认"),
            ("", Some(137), "原因待确认"),
            ("", Some(134), "原因待确认"),
            ("", Some(139), "原因待确认"),
            (oom, Some(134), "内存不够"),
            (
                "See docs for ENOMEM\ngetaddrinfo EAI_AGAIN",
                Some(137),
                "连不上 registry",
            ),
            (
                "postinstall exited with exit status: 127",
                Some(134),
                "构建脚本执行失败",
            ),
        ];
        for (index, (line, code, reason)) in cases.into_iter().enumerate() {
            let log = match code {
                Some(code) => format!("{line}\n<<<DSH-EXIT>>>{code}<<<DSH-END>>>\n"),
                None => line.to_string(),
            };
            let round = if ordinary_exit_failure(code) { 3 } else { 1 };
            let (fake, _, task) = remote_install_failure_case(
                &format!("remote-memory-{index}"),
                &log,
                true,
                round,
                false,
            )
            .await;
            let id = &task.id;
            let message = task.message.as_deref().unwrap();
            assert!(message.contains(reason), "预期 {reason}：{message}");
            assert_eq!(message.contains("内存不够"), line == oom, "{message}");
            assert_eq!(
                message.contains("原因待确认"),
                reason == "原因待确认",
                "{message}"
            );
            if let Some(last_line) = line.lines().last() {
                assert!(message.contains(last_line), "{message}");
            }
            let status = code.map_or_else(
                || "未记录退出码".to_string(),
                |code| format!("退出码 {code}"),
            );
            assert!(message.contains(&status), "{message}");
            let log_path = format!("{REMOTE_DATA_DIR}/logs/install-{id}-npm-{round}.log");
            assert!(message.contains(&log_path), "{message}");
            assert!(
                fake.calls()
                    .iter()
                    .any(|call| matches!(call, FakeCall::Spawn(script)
                    if script.contains(&log_path))),
                "远端命令应将输出写到任务提示中的日志路径：{log_path}"
            );
        }
    }

    #[tokio::test]
    async fn source_install_preserves_the_version_after_an_ordinary_clone_or_build_failure() {
        const EXIT_OK: &str = "<<<DSH-EXIT>>>0<<<DSH-END>>>\n";
        const EXIT_FAILED: &str = "fixture command failure\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n";
        let tail = |log| crate::remote::testing::tail_stdout_after_exit(log, 0);
        let build_mismatch = remote_store_mismatch(&format!(
            "{REMOTE_DATA_DIR}/versions/0.1.0-rc.6/node_modules"
        ));
        for (clone_failed, failure_log) in [
            (true, EXIT_FAILED),
            (false, EXIT_FAILED),
            (false, &build_mismatch),
        ] {
            let fake = FakeTransport::new();
            fake.answering(FakeAnswer::failed(2, "没有源码清单"))
                .answering(FakeAnswer::Pid(4241));
            if clone_failed {
                fake.answering(FakeAnswer::stdout(tail(failure_log)));
            } else {
                fake.answering(FakeAnswer::stdout(tail(EXIT_OK)))
                    .answering(FakeAnswer::Pid(4242))
                    .answering(FakeAnswer::stdout(tail(EXIT_OK)))
                    .answering(empty_build_manifest_reply())
                    .answering(FakeAnswer::Pid(4243))
                    .answering(FakeAnswer::stdout(tail(failure_log)));
            }
            let app = install_app(state_with(fake.clone()));
            running_install_task(&app, "t-1").await;
            let state = app.state::<AppState>();
            let mut layout =
                install_layout(&remote_host(), Path::new("/launcher"), "0.1.0-rc.6").unwrap();
            layout.rebuildable = true;

            let err = run_remote_install_steps(
                app.handle(),
                &state,
                "t-1",
                &remote_target(),
                &layout,
                Path::new("/usr/bin/pnpm"),
                "0.1.0-rc.6",
                false,
            )
            .await
            .unwrap_err();

            let step = if clone_failed {
                "-clone.log"
            } else {
                "-build.log"
            };
            assert!(err.contains(step), "{err}");
            assert_version_cleanups(&fake, &layout, 0);
        }
    }

    #[tokio::test]
    async fn remote_source_install_can_explain_a_missing_build_manifest_from_the_lockfile() {
        const EMPTY_LOCK: &[u8] = b"lockfileVersion: '9.0'\nimporters:\n  .: {}\n";
        const NONEMPTY_LOCK: &[u8] =
            b"lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  koffi@3.2.1: {}\n";
        let success = || {
            FakeAnswer::stdout(crate::remote::testing::tail_stdout_after_exit(
                "<<<DSH-EXIT>>>0<<<DSH-END>>>\n",
                0,
            ))
        };
        for (index, (lockfile, can_build)) in [
            (None, true),
            (Some(EMPTY_LOCK), true),
            (Some(NONEMPTY_LOCK), false),
        ]
        .into_iter()
        .enumerate()
        {
            let fake = FakeTransport::new();
            answer_install_tools_and_claim(&fake, false);
            fake.answering(FakeAnswer::stdout(marked("[]")));
            fake.answering(FakeAnswer::stdout(crate::remote::testing::file_stdout(
                b"{}",
            )))
            .answering(FakeAnswer::Pid(4242))
            .answering(success());
            if let Some(contents) = lockfile {
                fake.answering(FakeAnswer::failed(2, "没有模块清单"))
                    .answering(FakeAnswer::stdout(crate::remote::testing::file_stdout(
                        contents,
                    )));
            } else {
                fake.answering(empty_build_manifest_reply());
            }
            if can_build {
                fake.answering(FakeAnswer::Pid(4243))
                    .answering(success())
                    .answering(FakeAnswer::stdout(marked(&format!(
                        r#"{{"versions":[{{"name":"0.1.0-rc.6","dir":"{REMOTE_DATA_DIR}/versions/0.1.0-rc.6","bin_ready":true}}]}}"#
                    ))))
                    .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)))
                    .answering(FakeAnswer::stdout(marked(&format!(
                        r#"{{"path":"{REMOTE_DATA_DIR}/homes/0.1.0-rc.6"}}"#
                    ))))
                    .answering(FakeAnswer::stdout(marked(r#"{"profiles":["web"]}"#)));
            }
            let (state, root, host) =
                state_for_install(fake.clone(), &format!("source-build-manifest-{index}"));
            let task = run_source_install_task(&install_app(state), &host).await;
            let logs = &task.logs;
            if can_build {
                assert_eq!(task.state, TaskState::Done, "{task:?}");
                assert!(fake
                    .calls()
                    .iter()
                    .any(|call| matches!(call, FakeCall::Run(script)
                    if script.contains("dsh-install-complete"))));
                let explained = logs.iter().any(|line| line.contains("没有外部依赖可补建"));
                assert_eq!(explained, lockfile.is_some(), "{logs:?}");
            } else {
                assert_eq!(task.state, TaskState::Error, "{task:?}");
                let err = task.message.unwrap();
                assert!(
                    err.contains("pnpm install（源码） 后缺少远端依赖构建清单"),
                    "{err}"
                );
                assert!(err.contains("pnpm-lock.yaml"), "{err}");
                assert!(
                    !logs.iter().any(|line| line.contains("pnpm run build")),
                    "{logs:?}"
                );
            }
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn a_remote_install_task_fails_when_the_build_manifest_cannot_be_parsed() {
        for bytes in [
            b"unrelated: true".as_slice(),
            b"layoutVersion: 5",
            b"layoutVersion: 5\npendingBuild: []",
            b"layoutVersion: nonsense\npendingBuilds: []",
            b"layoutVersion: 5.5\npendingBuilds: []",
            b"layoutVersion: 4\npendingBuilds: []",
            b"layoutVersion: 5\npendingBuilds: [unclosed",
            b"layoutVersion: 5\npendingBuilds: [42]",
            b"layoutVersion: 5\npendingBuilds: scalar",
            b"pendingBuilds: [invalid-\xff]",
            b"# only a comment",
        ] {
            let (fake, task) = remote_install_with_build_manifest([FakeAnswer::stdout(
                crate::remote::testing::file_stdout(bytes),
            )])
            .await;
            assert_remote_manifest_failure(&fake, task, "解析远端依赖构建清单");
        }
    }

    #[tokio::test]
    async fn a_remote_install_task_fails_when_the_build_manifest_is_missing() {
        let (fake, task) =
            remote_install_with_build_manifest([FakeAnswer::failed(2, "没有模块清单")]).await;
        assert_remote_manifest_failure(&fake, task, "pnpm install 后缺少远端依赖构建清单");
    }

    #[tokio::test]
    async fn a_failed_pending_builds_read_does_not_mark_the_install_complete() {
        for (answer, detail) in [
            (
                FakeAnswer::failed(3, "Permission denied"),
                "Permission denied",
            ),
            (
                FakeAnswer::fail(crate::ssh::HostErrorKind::Unreachable, "connection closed"),
                "connection closed",
            ),
            (
                FakeAnswer::stdout(marked(r#"{"data":"invalid base64"}"#)),
                "文件内容无法解码",
            ),
        ] {
            let (fake, task) = remote_install_with_build_manifest([answer]).await;
            assert!(
                task.message.as_deref().unwrap_or_default().contains(detail),
                "{task:?}"
            );
            assert_remote_manifest_failure(&fake, task, "读取远端依赖构建清单");
        }
    }

    #[tokio::test]
    async fn remote_install_tasks_rebuild_only_when_the_build_manifest_lists_pending_packages() {
        let (_, task) = remote_install_with_build_manifest([empty_build_manifest_reply()]).await;
        assert_eq!(task.state, TaskState::Done, "{task:?}");
        assert!(!task.logs.iter().any(|line| line.contains("pnpm rebuild")));

        let retry_manifest = |after_rebuild| {
            [
                FakeAnswer::stdout(crate::remote::testing::file_stdout(
                    b"layoutVersion: 5\npendingBuilds: [koffi@3.2.1]",
                )),
                FakeAnswer::Pid(4243),
                FakeAnswer::stdout(crate::remote::testing::tail_stdout_after_exit(
                    "<<<DSH-EXIT>>>0<<<DSH-END>>>\n",
                    0,
                )),
                after_rebuild,
            ]
        };
        let (fake, task) =
            remote_install_with_build_manifest(retry_manifest(empty_build_manifest_reply())).await;
        assert_eq!(task.state, TaskState::Done, "{task:?}");
        assert!(fake
            .calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Spawn(script)
            if script.contains("-rebuild.log"))));
        assert!(task
            .logs
            .iter()
            .any(|line| line.contains("依赖构建脚本补建完成")));

        let (fake, task) = remote_install_with_build_manifest(retry_manifest(FakeAnswer::failed(
            2,
            "没有模块清单",
        )))
        .await;
        assert_remote_manifest_failure(&fake, task, "pnpm rebuild 后缺少远端依赖构建清单");
    }

    fn assert_remote_manifest_failure(fake: &Arc<FakeTransport>, task: TaskInfo, expected: &str) {
        assert_eq!(task.state, TaskState::Error);
        let err = task.message.unwrap();
        assert!(
            err.contains(expected) && err.contains(".modules.yaml"),
            "{err}"
        );
        assert!(matches!(fake.calls().last(), Some(FakeCall::Run(script))
            if script.contains("node_modules/.modules.yaml")));
        assert!(!removed_anything(fake));
    }

    async fn remote_install_with_build_manifest(
        replies: impl IntoIterator<Item = FakeAnswer>,
    ) -> (Arc<FakeTransport>, TaskInfo) {
        let fake = FakeTransport::new();
        answer_install_tools_registry_and_claim(&fake, true);
        answer_one_install_round(&fake, "<<<DSH-EXIT>>>0<<<DSH-END>>>\n");
        for reply in replies {
            fake.answering(reply);
        }
        fake.answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"path":"{REMOTE_DATA_DIR}/homes/0.1.0-rc.6"}}"#
            ))))
            .answering(FakeAnswer::stdout(marked(r#"{"profiles":["web"]}"#)));
        let tag = format!("build-manifest-{}", uuid::Uuid::new_v4().simple());
        let (state, root, host) = state_for_install(fake.clone(), &tag);
        let app = install_app(state);
        let state = app.state::<AppState>();
        let id = start_create_instance_task(
            app.handle().clone(),
            app.state::<AppState>(),
            "0.1.0-rc.6".to_string(),
            "0.1.0-rc.6".to_string(),
            Some(host.id),
        )
        .await
        .unwrap();
        let task = wait_for_install(&state, &id, |task| !task.holds_install_slot()).await;
        std::fs::remove_dir_all(root).unwrap();
        (fake, task)
    }

    fn state_for_install(
        transport: Arc<dyn crate::ssh::HostTransport>,
        tag: &str,
    ) -> (AppState, PathBuf, Host) {
        let root = test_tmp_dir().join(format!("dsh-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let host = Host {
            id: format!("host-{tag}"),
            ..remote_host()
        };
        let state = AppState {
            config_path: root.join("config.json"),
            data_dir: root.join("data"),
            config: std::sync::Mutex::new(crate::config::Config {
                hosts: vec![Host::local(), host.clone()],
                ..Default::default()
            }),
            running: Default::default(),
            lifecycle: Default::default(),
            tasks: Default::default(),
            host_transport: transport,
            connections: Default::default(),
            remote_scan: Default::default(),
            forwards: Default::default(),
        };
        (state, root, host)
    }

    fn removed_anything(fake: &Arc<FakeTransport>) -> bool {
        fake.calls().iter().any(|call| match call {
            FakeCall::Run(script) => script.contains("rm -rf"),
            _ => false,
        })
    }

    fn answer_install_tools_and_registry(fake: &Arc<FakeTransport>) {
        answer_install_tools_registry_and_claim(fake, false);
    }

    fn answer_install_tools_registry_and_claim(fake: &Arc<FakeTransport>, rebuildable: bool) {
        answer_install_tools_and_claim(fake, rebuildable);
        fake.answering(FakeAnswer::stdout(marked(r#"["0.1.0-rc.6"]"#)));
    }

    fn answer_install_tools_and_claim(fake: &Arc<FakeTransport>, rebuildable: bool) {
        fake.answering(FakeAnswer::stdout(
            crate::remote::testing::environment_stdout(
                crate::remote::testing::remote_tool(
                    "/home/linuxbrew/.linuxbrew/bin/node",
                    "v26.4.0",
                    "system",
                ),
                crate::remote::testing::remote_tool(
                    "/home/linuxbrew/.linuxbrew/bin/pnpm",
                    "12.11.2",
                    "system",
                ),
                &["brew"],
            ),
        ))
        .answering(FakeAnswer::stdout(marked(&format!(
            r#"{{"complete":false,"rebuildable":{rebuildable}}}"#
        ))));
    }

    fn empty_build_manifest_reply() -> FakeAnswer {
        FakeAnswer::stdout(crate::remote::testing::file_stdout(
            br#"{"layoutVersion":5,"pendingBuilds":[]}"#,
        ))
    }

    fn answer_install_start(fake: &Arc<FakeTransport>) {
        answer_install_tools_and_registry(fake);
        fake.answering(FakeAnswer::failed(2, "没有工作区文件"))
            .answering(FakeAnswer::stdout(marked(r#"{"replaced":true}"#)))
            .answering(FakeAnswer::Pid(4242));
    }

    #[tokio::test]
    async fn remote_install_preserves_the_version_after_an_ordinary_failure() {
        let (fake, layout, failed) = remote_install_failure_case(
            "ordinary-failure",
            POSTINSTALL_FAILURE_LOG,
            true,
            3,
            false,
        )
        .await;
        assert!(failed.message.unwrap().contains("protobufjs"));
        assert_version_cleanups(&fake, &layout, 0);
    }

    #[tokio::test]
    async fn remote_install_cleans_only_the_new_version_with_rebuild_evidence() {
        let log = remote_store_mismatch(&format!(
            "{REMOTE_DATA_DIR}/versions/0.1.0-rc.6/node_modules"
        ));
        let (fake, layout, failed) =
            remote_install_failure_case("fresh-version", &log, true, 1, true).await;
        assert!(failed
            .message
            .unwrap()
            .contains("ERR_PNPM_UNEXPECTED_STORE"));
        assert_version_cleanups(&fake, &layout, 1);
    }

    #[tokio::test]
    async fn remote_install_preserves_existing_versions_even_with_rebuild_evidence() {
        let log = remote_store_mismatch(&format!(
            "{REMOTE_DATA_DIR}/versions/0.1.0-rc.6/node_modules"
        ));
        let (fake, layout, failed) =
            remote_install_failure_case("existing-version", &log, false, 1, false).await;
        assert!(failed.message.unwrap().contains("无法确认版本目录可重建"));
        assert_version_cleanups(&fake, &layout, 0);
    }

    #[tokio::test]
    async fn remote_install_preserves_the_version_when_the_store_mismatch_does_not_name_its_modules(
    ) {
        for (index, log) in [
            UNEXPECTED_STORE_LOG.to_string(),
            remote_store_mismatch("/unrelated/project/node_modules"),
        ]
        .into_iter()
        .enumerate()
        {
            let (fake, layout, failed) = remote_install_failure_case(
                &format!("unrelated-store-error-{index}"),
                &log,
                true,
                3,
                false,
            )
            .await;
            let message = failed.message.unwrap();
            assert!(message.contains("ERR_PNPM_UNEXPECTED_STORE"), "{message}");
            assert_version_cleanups(&fake, &layout, 0);
        }
    }

    #[tokio::test]
    async fn remote_install_keeps_the_version_when_a_store_mismatch_also_reports_oom_or_killed() {
        let mismatch = store_mismatch(&format!(
            "{REMOTE_DATA_DIR}/versions/0.1.0-rc.6/node_modules"
        ));
        for (case, diagnostic, expected) in [
            ("mixed-store-killed", "Killed", "原因待确认"),
            ("mixed-store-oom", "npm error code ENOMEM", "内存不够"),
        ] {
            let log = format!("{mismatch}\n{diagnostic}\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n");
            let (fake, layout, failed) =
                remote_install_failure_case(case, &log, true, 3, false).await;
            let message = failed.message.unwrap();
            assert!(
                message.contains(expected) && message.contains(diagnostic),
                "{message}"
            );
            assert_version_cleanups(&fake, &layout, 0);
        }
    }

    #[tokio::test]
    async fn remote_install_preserves_the_version_after_unexplained_termination() {
        for (case, log, expected) in [
            (
                "killed-with-status",
                "Killed\n<<<DSH-EXIT>>>137<<<DSH-END>>>\n",
                "退出码 137",
            ),
            (
                "status-137",
                "<<<DSH-EXIT>>>137<<<DSH-END>>>\n",
                "退出码 137",
            ),
            (
                "status-134",
                "<<<DSH-EXIT>>>134<<<DSH-END>>>\n",
                "退出码 134",
            ),
            (
                "status-139",
                "<<<DSH-EXIT>>>139<<<DSH-END>>>\n",
                "退出码 139",
            ),
            (
                "killed-wrapped",
                "Killed\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n",
                "退出码 1",
            ),
            ("killed-without-status", "Killed", "未记录退出码"),
        ] {
            let rounds = if case == "killed-wrapped" { 3 } else { 1 };
            let (fake, layout, failed) =
                remote_install_failure_case(case, log, true, rounds, false).await;
            let message = failed.message.unwrap();
            let log_path = format!(
                "{REMOTE_DATA_DIR}/logs/install-{}-npm-{rounds}.log",
                failed.id
            );
            for expected in ["原因待确认", expected, &log_path] {
                assert!(message.contains(expected), "{message}");
            }
            if log.starts_with("Killed") {
                assert!(message.contains("Killed"), "{message}");
            }
            assert!(!message.contains("内存不够"), "{message}");
            assert_version_cleanups(&fake, &layout, 0);
        }
    }

    #[tokio::test]
    async fn remote_install_reports_explicit_memory_evidence_and_log_path() {
        for (case, evidence, code) in [
            (
                "v8-memory",
                "FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory",
                134,
            ),
            (
                "v8-zone-memory",
                "FATAL ERROR: Zone Allocation failed - process out of memory",
                134,
            ),
            (
                "kernel-memory",
                "kernel: oom-kill:constraint=CONSTRAINT_MEMCG,task=node,pid=123",
                137,
            ),
        ] {
            let log = format!("{evidence}\nKilled\n<<<DSH-EXIT>>>{code}<<<DSH-END>>>\n");
            let (fake, layout, failed) =
                remote_install_failure_case(case, &log, true, 1, false).await;
            let message = failed.message.unwrap();
            let log_path = format!("{REMOTE_DATA_DIR}/logs/install-{}-npm-1.log", failed.id);
            let status = format!("退出码 {code}");
            for expected in ["内存不够", evidence, &status, &log_path] {
                assert!(message.contains(expected), "{message}");
            }
            assert_version_cleanups(&fake, &layout, 0);
        }
    }

    #[tokio::test]
    async fn remote_install_retries_an_ordinary_enomem_exit_and_can_succeed() {
        let fake = FakeTransport::new();
        answer_install_tools_and_registry(&fake);
        answer_one_install_round(
            &fake,
            "npm error code ENOMEM\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n",
        );
        answer_one_install_round(&fake, "<<<DSH-EXIT>>>0<<<DSH-END>>>\n");
        fake.answering(empty_build_manifest_reply())
            .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)));
        let (state, root, host) = state_for_install(fake.clone(), "remote-enomem-retry");
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let version = install_version_remote(
            app.handle(),
            &state,
            "t-1",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .unwrap();
        assert_eq!(version.version, "0.1.0-rc.6");
        assert!(fake
            .calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Spawn(script)
            if script.contains("-npm-2.log"))));
        assert!(!removed_anything(&fake));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn remote_install_registry_error_keeps_oom_killer_as_a_package_name() {
        let evidence = "ERR_PNPM_FETCH_404 GET https://registry.npmjs.org/oom-killer: Not Found";
        let log = format!("{evidence}\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n");
        let (fake, layout, failed) =
            remote_install_failure_case("missing-oom-killer-package", &log, true, 3, false).await;
        let message = failed.message.unwrap();
        assert!(message.contains(evidence), "{message}");
        assert!(!message.contains("内存不够"), "{message}");
        assert_version_cleanups(&fake, &layout, 0);
    }

    #[tokio::test]
    async fn remote_install_reports_store_integrity_evidence_without_cleanup() {
        let mismatch = store_mismatch(&format!(
            "{REMOTE_DATA_DIR}/versions/0.1.0-rc.6/node_modules"
        ));
        let log = format!("{mismatch}\nERR_PNPM_TARBALL_INTEGRITY package checksum mismatch\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n");
        let (fake, layout, failed) =
            remote_install_failure_case("store-integrity", &log, true, 1, false).await;
        let message = failed.message.unwrap();
        assert!(message.contains("ERR_PNPM_TARBALL_INTEGRITY"), "{message}");
        assert!(
            message.contains(layout.store_dir.to_str().unwrap()),
            "{message}"
        );
        assert!(
            message.contains("手动核查") && message.contains("-npm-1.log"),
            "{message}"
        );
        assert_version_cleanups(&fake, &layout, 0);
    }

    const UNEXPECTED_STORE_LOG: &str =
        "ERR_PNPM_UNEXPECTED_STORE Unexpected store location\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n";

    fn remote_store_mismatch(modules_dir: &str) -> String {
        format!(
            "{}\n<<<DSH-EXIT>>>1<<<DSH-END>>>\n",
            store_mismatch(modules_dir)
        )
    }

    fn store_mismatch(modules_dir: &str) -> String {
        format!(
            "[ERR_PNPM_UNEXPECTED_STORE] Unexpected store location\n\n\
             The dependencies at \"{modules_dir}\" are currently linked from the store at \"/previous-store\"."
        )
    }

    async fn remote_install_failure_case(
        tag: &str,
        log: &str,
        rebuildable: bool,
        rounds: usize,
        cleaned: bool,
    ) -> (Arc<FakeTransport>, InstallLayout, TaskInfo) {
        let fake = FakeTransport::new();
        answer_install_tools_registry_and_claim(&fake, rebuildable);
        for _ in 0..rounds {
            answer_one_install_round(&fake, log);
        }
        if cleaned {
            fake.answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)));
        }
        let (state, root, host) = state_for_install(fake.clone(), tag);
        let layout = install_layout(&host, &state.data_dir, "0.1.0-rc.6").unwrap();
        let app = install_app(state);
        let state = app.state::<AppState>();
        let id = start_create_instance_task(
            app.handle().clone(),
            app.state::<AppState>(),
            "0.1.0-rc.6".to_string(),
            "0.1.0-rc.6".to_string(),
            Some(host.id),
        )
        .await
        .unwrap();
        let failed = wait_for_install(&state, &id, |task| task.state == TaskState::Error).await;
        std::fs::remove_dir_all(root).unwrap();
        (fake, layout, failed)
    }

    #[tokio::test]
    async fn a_follow_that_times_out_after_the_install_finished_keeps_the_version() {
        let fake = FakeTransport::new();
        answer_install_start(&fake);
        fake.answering(FakeAnswer::fail(
            crate::ssh::HostErrorKind::Timeout,
            "ssh lab 在 40 秒内没有返回",
        ))
        .answering(FakeAnswer::stdout(
            crate::remote::testing::tail_stdout_after_exit(
                "Done in 30.9s using pnpm v12.11.2\n<<<DSH-EXIT>>>0<<<DSH-END>>>\n",
                0,
            ),
        ))
        .answering(empty_build_manifest_reply())
        .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)));
        let (state, root, host) = state_for_install(fake.clone(), "follow-timeout");
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();

        let outcome = install_version_remote(
            app.handle(),
            &state,
            "t-1",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await;

        let record = outcome.expect("装好的版本不该因为一次读日志超时被丢掉");
        assert_eq!(record.version, "0.1.0-rc.6");
        assert!(
            !removed_anything(&fake),
            "一次读日志超时不是删掉版本目录的理由：{:?}",
            fake.calls()
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_follow_that_never_answers_leaves_the_version_directory_alone() {
        let fake = FakeTransport::new();
        answer_install_start(&fake);
        for _ in 0..5 {
            fake.answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Timeout,
                "ssh lab 在 40 秒内没有返回",
            ));
        }
        let (state, root, host) = state_for_install(fake.clone(), "follow-dead");
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();

        let err = install_version_remote(
            app.handle(),
            &state,
            "t-1",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .expect_err("读不到日志不能说安装成功");

        assert!(err.contains("读取远端日志失败"), "{err}");
        assert!(
            err.contains(&format!("{REMOTE_DATA_DIR}/logs/install-t-1-npm-1.log")),
            "{err}"
        );
        assert!(
            !removed_anything(&fake),
            "读不到日志时那台机器上可能还在装，版本目录要留下：{:?}",
            fake.calls()
        );
        assert!(
            state.config.lock().unwrap().versions.is_empty(),
            "没有装成的东西不该被登记"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn losing_the_spawn_receipt_preserves_directory_and_blocks_a_competing_retry() {
        let fake = FakeTransport::new();
        answer_install_tools_and_registry(&fake);
        fake.answering(FakeAnswer::failed(2, "没有工作区文件"))
            .answering(FakeAnswer::stdout(marked(r#"{"replaced":true}"#)))
            .answering(FakeAnswer::fail(
                crate::ssh::HostErrorKind::Unreachable,
                "transport closed before returning the receipt",
            ));
        let (state, root, host) = state_for_install(fake.clone(), "spawn-receipt");
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let err = install_version_remote(
            app.handle(),
            &state,
            "t-1",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .unwrap_err();
        assert!(err.contains("没能确认"), "{err}");
        assert!(!removed_anything(&fake));

        fake.answering(FakeAnswer::failed(3, "无法确认远端安装已结束，目录已保留"));
        running_install_task(&app, "t-2").await;
        let retry = install_version_remote(
            app.handle(),
            &state,
            "t-2",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .unwrap_err();
        assert!(retry.contains("安装占位"), "{retry}");
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| matches!(call, FakeCall::Spawn(_)))
                .count(),
            1
        );
        assert!(!removed_anything(&fake));

        fake.answering(FakeAnswer::stdout(marked(r#"{"complete":false}"#)))
            .answering(FakeAnswer::stdout(marked(r#"["0.1.0-rc.6"]"#)))
            .answering(FakeAnswer::failed(2, "没有工作区文件"))
            .answering(FakeAnswer::stdout(marked(r#"{"replaced":true}"#)))
            .answering(FakeAnswer::Pid(4243))
            .answering(FakeAnswer::stdout(
                crate::remote::testing::tail_stdout_after_exit("<<<DSH-EXIT>>>0<<<DSH-END>>>\n", 0),
            ))
            .answering(empty_build_manifest_reply())
            .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)));
        running_install_task(&app, "t-3").await;
        install_version_remote(
            app.handle(),
            &state,
            "t-3",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .unwrap();
        assert!(!removed_anything(&fake));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_retry_uses_the_completed_install_when_its_previous_receipt_was_lost() {
        let fake = FakeTransport::new();
        answer_install_start(&fake);
        fake.answering(FakeAnswer::stdout(
            crate::remote::testing::tail_stdout_after_exit("<<<DSH-EXIT>>>0<<<DSH-END>>>\n", 0),
        ))
        .answering(empty_build_manifest_reply())
        .answering(FakeAnswer::fail(
            crate::ssh::HostErrorKind::Unreachable,
            "完成状态回执丢失",
        ));
        let (state, root, host) = state_for_install(fake.clone(), "completion-receipt");
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let err = install_version_remote(
            app.handle(),
            &state,
            "t-1",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("没能确认") && err.contains("目录已保留"),
            "{err}"
        );

        let previous_calls = fake.calls().len();
        fake.answering(FakeAnswer::stdout(marked(r#"{"complete":true}"#)));
        running_install_task(&app, "t-2").await;
        let record = install_version_remote(
            app.handle(),
            &state,
            "t-2",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .unwrap();
        assert_eq!(record.version, "0.1.0-rc.6");
        assert_eq!(fake.calls().len(), previous_calls + 1);
        assert!(!removed_anything(&fake));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_failed_workspace_read_leaves_existing_remote_files_alone() {
        let fake = FakeTransport::new();
        answer_install_tools_and_registry(&fake);
        fake.answering(FakeAnswer::failed(3, "Permission denied"));
        let (state, root, host) = state_for_install(fake.clone(), "workspace-read");
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let err = install_version_remote(
            app.handle(),
            &state,
            "t-1",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("读取远端安装工作区配置") && err.contains("Permission denied"),
            "{err}"
        );
        assert!(!removed_anything(&fake));
        assert!(!fake.calls().iter().any(
            |call| matches!(call, FakeCall::Run(script) if script.contains("dsh_expected="))
                || matches!(call, FakeCall::Spawn(_))
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_concurrent_workspace_edit_is_not_overwritten_or_cleaned_up() {
        let fake = FakeTransport::new();
        answer_install_tools_and_registry(&fake);
        fake.answering(FakeAnswer::stdout(marked(
            r#"{"data":"cGFja2FnZXM6IFsuXQo="}"#,
        )))
        .answering(FakeAnswer::stdout(marked(r#"{"replaced":false}"#)));
        let (state, root, host) = state_for_install(fake.clone(), "workspace-edit");
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let err = install_version_remote(
            app.handle(),
            &state,
            "t-1",
            &host,
            "0.1.0-rc.6",
            github_tag_exists,
        )
        .await
        .unwrap_err();
        assert!(err.contains("pnpm-workspace.yaml 已更改"), "{err}");
        assert!(!removed_anything(&fake));
        assert!(!fake
            .calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Spawn(_))));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_install_commits_its_inherited_home_after_other_bindings_finish_changing() {
        let (state, root, host) = state_for_install(FakeTransport::new(), "inherit-after-removal");
        {
            let mut initial = state.config.lock().unwrap();
            for name in ["old", "kept"] {
                initial.homes.push(DshHome {
                    id: name.into(),
                    name: name.into(),
                    path: PathBuf::from(format!("{REMOTE_DATA_DIR}/homes/{name}")),
                    host_id: host.id.clone(),
                });
            }
            let version = DshVersion {
                id: "v-old".into(),
                version: "1.0.0".into(),
                dir: PathBuf::from(format!("{REMOTE_DATA_DIR}/versions/1.0.0")),
                host_id: host.id.clone(),
            };
            initial.versions.push(version.clone());
            initial.instances.push(DshInstance {
                id: "i-old".into(),
                name: "old".into(),
                version_id: version.id,
                home_id: "old".into(),
                host_id: host.id.clone(),
                env_overrides: Default::default(),
                default_profile: None,
                last_profile: None,
                port: None,
            });
        }
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let removal = crate::process::lock_lifecycle(&state).await.unwrap();
        let request = InstallRequest {
            task_id: "t-1",
            name: "new",
            version: "2.0.0",
            reserved_home_path: None,
            host: &host,
        };
        let installed = DshVersion {
            id: "v-new".into(),
            version: request.version.into(),
            dir: PathBuf::from(format!("{REMOTE_DATA_DIR}/versions/2.0.0")),
            host_id: host.id.clone(),
        };
        let mut finish = std::pin::pin!(commit_installed_instance(
            &state, &request, &installed, false, None
        ));
        assert!(matches!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(std::future::Future::poll(
                finish.as_mut(),
                cx
            )))
            .await,
            std::task::Poll::Pending
        ));
        crate::commands::commit_config(&state, |cfg| {
            cfg.instances[0].home_id = "kept".into();
            cfg.homes.retain(|home| home.id != "old");
            Ok(())
        })
        .unwrap();
        drop(removal);
        let id = finish.await.unwrap().unwrap();
        assert_eq!(
            state
                .config
                .lock()
                .unwrap()
                .instances
                .iter()
                .find(|instance| instance.id == id)
                .unwrap()
                .home_id,
            "kept"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn installing_a_version_reuses_the_latest_instance_on_that_host() {
        let fake = FakeTransport::new();
        answer_install_start(&fake);
        fake.answering(FakeAnswer::stdout(
            crate::remote::testing::tail_stdout_after_exit("<<<DSH-EXIT>>>0<<<DSH-END>>>\n", 0),
        ))
        .answering(empty_build_manifest_reply())
        .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)));
        let (state, root, host) = state_for_install(fake, "inherit-settings");
        let new_version = "0.1.0-rc.6";
        {
            let mut cfg = state.config.lock().unwrap();
            for (id, version, host_id) in [
                ("previous", "0.1.0-rc.5", host.id.as_str()),
                ("older", "0.0.9", host.id.as_str()),
                ("local", "2.0.0", crate::config::LOCAL_HOST_ID),
            ] {
                cfg.versions.push(DshVersion {
                    id: format!("v-{id}"),
                    version: version.into(),
                    dir: PathBuf::from(format!("{REMOTE_DATA_DIR}/versions/{version}")),
                    host_id: host_id.into(),
                });
            }
            for (id, version, host_id, port) in [
                ("first", "previous", host.id.as_str(), 41232),
                ("latest", "previous", host.id.as_str(), 41233),
                ("older", "older", host.id.as_str(), 41234),
                ("local", "local", crate::config::LOCAL_HOST_ID, 41235),
            ] {
                cfg.homes.push(DshHome {
                    id: format!("h-{id}"),
                    name: id.into(),
                    path: PathBuf::from(format!("{REMOTE_DATA_DIR}/homes/{id}")),
                    host_id: host_id.into(),
                });
                cfg.instances.push(DshInstance {
                    id: format!("i-{id}"),
                    name: id.into(),
                    version_id: format!("v-{version}"),
                    home_id: format!("h-{id}"),
                    host_id: host_id.into(),
                    env_overrides: [("EXAMPLE".into(), "value".into())].into(),
                    default_profile: Some(format!("{id}-default")),
                    last_profile: Some(format!("{id}-last")),
                    port: Some(port),
                });
            }
        }
        let app = install_app(state);
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let id = do_create_instance(
            app.handle(),
            &state,
            &InstallRequest {
                task_id: "t-1",
                name: new_version,
                version: new_version,
                reserved_home_path: None,
                host: &host,
            },
            github_tag_exists,
        )
        .await
        .expect("安装后应直接复用已有的 DSH_HOME");

        let cfg = state.config.lock().unwrap();
        let inst = cfg.instances.iter().find(|i| i.id == id).unwrap();
        assert_eq!(inst.home_id, "h-latest");
        assert_eq!(inst.default_profile.as_deref(), Some("latest-default"));
        assert_eq!(inst.last_profile.as_deref(), Some("latest-last"));
        assert_eq!(inst.port, Some(41233));
        assert_eq!(cfg.homes.len(), 4);
        assert!(inst.env_overrides.is_empty());
        assert!(cfg
            .versions
            .iter()
            .any(|v| v.id == inst.version_id && v.version == new_version));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_remote_install_task_prepares_the_new_home_on_that_machine() {
        const HOME: &str = "/home/demo/.local/share/dsh-launcher/homes/lab-web";
        let fake = FakeTransport::new().answering(FakeAnswer::stdout(marked(&format!(
            r#"{{"path":"{HOME}"}}"#
        ))));
        for answer in crate::remote::testing::prime_home_answers(
            "http://127.0.0.1:41234/?token=LauncherPrimeTokenForTests",
        ) {
            fake.answering(answer);
        }
        let (state, root, host) = state_for_install(fake.clone(), "install-home");
        state.config.lock().unwrap().versions.push(DshVersion {
            id: "v-lab".into(),
            version: "0.2.0-rc.2".into(),
            dir: PathBuf::from(format!("{REMOTE_DATA_DIR}/versions/0.2.0-rc.2")),
            host_id: host.id.clone(),
        });
        let app = install_app(state);
        let state = app.state::<AppState>();
        running_install_task(&app, "t-1").await;
        let reserved = host
            .dedicated_home_path(&state.data_dir, "lab-web")
            .unwrap();
        {
            let mut tasks = state.tasks.lock().await;
            let task = tasks.get_mut("t-1").unwrap();
            task.host_id = host.id.clone();
            task.version = "0.2.0-rc.2".to_string();
            task.reserved_home_path = Some(reserved.clone());
        }

        let instance_id = do_create_instance(
            app.handle(),
            &state,
            &InstallRequest {
                task_id: "t-1",
                name: "lab-web",
                version: "0.2.0-rc.2",
                reserved_home_path: Some(&reserved),
                host: &host,
            },
            github_tag_exists,
        )
        .await
        .expect("版本已经在那台机器上，建实例这一步不该失败");

        let cfg = state.config.lock().unwrap();
        let inst = cfg.instances.iter().find(|i| i.id == instance_id).unwrap();
        assert_eq!(inst.host_id, host.id);
        let bound = cfg.homes.iter().find(|h| h.id == inst.home_id).unwrap();
        assert_eq!(bound.path, Path::new(HOME));
        drop(cfg);

        let calls = fake.calls();
        let spawn = calls
            .iter()
            .find_map(|call| match call {
                FakeCall::Spawn(script) => Some(script.clone()),
                _ => None,
            })
            .expect("那台机器上要先跑一次 DSH，`profiles/web` 才会出现");
        assert!(spawn.contains(&format!("'DSH_HOME={HOME}'")), "{spawn}");
        assert!(spawn.contains("'--profile' 'web'"), "{spawn}");
        assert!(
            spawn.contains(&format!("{REMOTE_DATA_DIR}/logs/")),
            "那一次启动的输出留在那台机器上：{spawn}"
        );

        let local = state.data_dir.to_string_lossy().to_string();
        for call in &calls {
            if let FakeCall::Run(script) | FakeCall::Spawn(script) = call {
                assert!(
                    !script.contains(&local) && !script.contains("/Users/"),
                    "在别的机器上建 HOME 不该在本机路径上动手：{script}"
                );
            }
        }
        assert!(
            !state.data_dir.join("homes").exists(),
            "本机不该为那台机器上的实例建出这个 HOME：{:?}",
            state.data_dir
        );
        std::fs::remove_dir_all(&root).ok();
    }

    fn fake_pnpm(root: &Path, tag: &str, accepts: Option<&str>) -> PathBuf {
        let script = root.join(format!("pnpm-{tag}"));
        let manifest = root.join("versions/0.1.0-rc.6/pnpm-workspace.yaml");
        let count = root.join(format!("runs-{tag}"));
        let gate = match accepts {
            Some(name) => format!(
                "if grep -q '{name}: true' {} 2>/dev/null; then\n\
                 mkdir -p \"$3/node_modules\"\n\
                 printf 'layoutVersion: 5\\npendingBuilds: []\\n' > \"$3/node_modules/.modules.yaml\"\n\
                 echo 'Done in 1.2s using pnpm v12.11.2'\n\
                 exit 0\nfi\n",
                manifest.display()
            ),
            None => String::new(),
        };
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho run >> {}\n{gate}\
printf '%s\\n' 'Error: ERR_PNPM_IGNORED_BUILDS' \\\n  \
'  \u{2570}\u{2500}\u{25b6} Ignored build scripts: @deepseek-ai/dsh-subprocess-local@0.2.0-rc.2,' \\\n  \
'      koffi@3.1.1, node-pty@1.2.0-beta.15'\nexit 1\n",
                count.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    fn fake_pnpm_that_fails_a_build_script(root: &Path, tag: &str) -> PathBuf {
        let script = root.join(format!("pnpm-{tag}"));
        let count = root.join(format!("runs-{tag}"));
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 if [ -f {count} ]; then\n\
                 printf '%s\\n' 'protobufjs@7.6.6 postinstall: `node scripts/postinstall` exited with exit status: 127'\n\
                 exit 127\n\
                 fi\n\
                 echo run >> {count}\n\
                 printf '%s\\n' 'Error: ERR_PNPM_IGNORED_BUILDS' \\\n  \
                 '  ╰─▶ Ignored build scripts: koffi@3.1.1'\n\
                 exit 1\n",
                count = count.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    fn local_install_scratch(tag: &str) -> PathBuf {
        let root = test_tmp_dir().join(format!(
            "dsh-install-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("versions/0.1.0-rc.6")).unwrap();
        std::fs::create_dir_all(root.join("store")).unwrap();
        root
    }

    fn pnpm_runs(root: &Path, tag: &str) -> usize {
        std::fs::read_to_string(root.join(format!("runs-{tag}")))
            .map(|log| log.lines().count())
            .unwrap_or(0)
    }

    #[cfg(unix)]
    fn write_test_tool(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    async fn wait_for_install(
        state: &State<'_, AppState>,
        id: &str,
        ready: impl Fn(&TaskInfo) -> bool,
    ) -> TaskInfo {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(task) = state.tasks.lock().await.get(id).filter(|task| ready(task)) {
                    break task.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("安装任务未达到预期状态")
    }

    #[cfg(unix)]
    async fn local_install_with_failing_pnpm(root: &Path, failure: &str) -> TaskInfo {
        let mut state = state_with(crate::remote::testing::idle());
        state.config_path = root.join("config.json");
        state.data_dir = root.join("data");
        let tools = root.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let node = tools.join("node");
        let pnpm = tools.join("pnpm");
        write_test_tool(&node, "printf 'v26.0.0\\n'");
        write_test_tool(&tools.join("npm"), r#"printf '["0.1.0-rc.6"]'"#);
        write_test_tool(
            &pnpm,
            &format!(
                r#"
if [ "$1" = "--version" ]; then printf '12.11.2\n'; exit; fi
[ "$1" = "install" ]
{failure}
"#
            ),
        );
        let host = &mut state.config.get_mut().unwrap().hosts[0];
        host.toolchain_overrides.node = Some(node.clone());
        host.toolchain_overrides.pnpm = Some(pnpm);
        host.toolchain.node = Some(crate::config::BoundTool {
            path: node,
            version: "v26.0.0".to_string(),
        });

        let app = install_app(state);
        let state = app.state::<AppState>();
        let task_id = start_create_instance_task(
            app.handle().clone(),
            app.state::<AppState>(),
            "0.1.0-rc.6".to_string(),
            "0.1.0-rc.6".to_string(),
            None,
        )
        .await
        .unwrap();
        wait_for_install(&state, &task_id, |task| task.state == TaskState::Error).await
    }

    #[cfg(unix)]
    fn local_install_diagnostic_log(root: &Path, task: &TaskInfo) -> String {
        let path = root
            .join("data/logs")
            .join(format!("install-{}.log", task.id));
        let message = task.message.as_deref().unwrap();
        assert!(message.contains(path.to_str().unwrap()), "{message}");
        std::fs::read_to_string(path).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_spawn_memory_error_points_to_the_saved_os_error() {
        let app = install_app(state_with(crate::remote::testing::idle()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        state.tasks.lock().await.get_mut("t-1").unwrap().host_id =
            crate::config::LOCAL_HOST_ID.to_string();
        let mut cmd = tokio::process::Command::new("/bin/sh");
        unsafe { cmd.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::ENOMEM))) };
        let message = run_streamed_command(app.handle(), &state, "t-1", cmd, "pnpm install")
            .await
            .unwrap_err();
        let path = state.data_dir.join("logs/install-t-1.log");
        assert!(message.contains("启动失败：内存不够"), "{message}");
        assert!(message.contains(path.to_str().unwrap()), "{message}");
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains(&std::io::Error::from_raw_os_error(libc::ENOMEM).to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_reports_memory_evidence_even_after_more_output() {
        let root = local_install_scratch("heap");
        let failed = local_install_with_failing_pnpm(
            &root,
            r#"
printf 'FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory\n' >&2
i=0
while [ "$i" -lt 1100 ]; do
  printf 'pending build output %s\n' "$i" >&2
  i=$((i + 1))
done
exit 134
"#,
        )
        .await;
        let message = failed.message.as_deref().unwrap();
        assert!(message.contains("内存不够"), "{message}");
        assert!(
            message.contains("JavaScript heap out of memory"),
            "{message}"
        );
        assert!(message.contains("134"), "{message}");
        let log = local_install_diagnostic_log(&root, &failed);
        assert!(log.contains("JavaScript heap out of memory"), "{log}");
        assert!(log.contains("pending build output 1099"), "{log}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_reports_killed_without_a_memory_diagnosis() {
        let root = local_install_scratch("killed");
        let failed = local_install_with_failing_pnpm(&root, "printf 'Killed\\n' >&2; exit 1").await;
        let message = failed.message.as_deref().unwrap();
        assert!(message.contains("原因待确认"), "{message}");
        assert!(!message.contains("内存不够"), "{message}");
        assert!(message.contains("退出码 1"), "{message}");
        let log = local_install_diagnostic_log(&root, &failed);
        assert!(log.lines().any(|line| line == "Killed"), "{log}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_reports_uncertain_cause_for_exit_codes_without_output() {
        let [exit_134, exit_137, exit_139] = [134, 137, 139].map(|code| async move {
            let root = local_install_scratch(&format!("exit-{code}"));
            let failed = local_install_with_failing_pnpm(&root, &format!("exit {code}")).await;
            let message = failed.message.as_deref().unwrap();
            let status = format!("退出码 {code}");
            assert!(message.contains("原因待确认"), "{message}");
            assert!(!message.contains("内存不够"), "{message}");
            assert!(message.contains(&status), "{message}");
            let log = local_install_diagnostic_log(&root, &failed);
            assert!(log.contains(&status), "{log}");
            std::fs::remove_dir_all(root).unwrap();
        });
        tokio::join!(exit_134, exit_137, exit_139);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_keeps_a_network_error_reported_before_exit_137() {
        let root = local_install_scratch("network-137");
        let failed =
            local_install_with_failing_pnpm(&root, "echo 'getaddrinfo EAI_AGAIN'; exit 137").await;
        let message = failed.message.as_deref().unwrap();
        assert!(message.contains("getaddrinfo EAI_AGAIN"), "{message}");
        assert!(message.contains("退出码 137"), "{message}");
        assert!(!message.contains("内存不够"), "{message}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_preserves_the_signal_when_the_process_dies_without_output() {
        let root = local_install_scratch("signal");
        let failed = local_install_with_failing_pnpm(&root, "kill -KILL \"$$\"").await;
        let message = failed.message.as_deref().unwrap();
        assert!(message.contains("原因待确认"), "{message}");
        assert!(!message.contains("内存不够"), "{message}");
        assert!(message.contains("SIGKILL"), "{message}");
        let log = local_install_diagnostic_log(&root, &failed);
        assert!(log.contains("SIGKILL"), "{log}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_preserves_the_version_after_an_ordinary_failure() {
        let (root, layout, failed) =
            local_install_failure_case("fixture permission denied", "exit 1", false).await;
        assert!(failed
            .message
            .unwrap()
            .contains("fixture permission denied"));
        assert!(layout.dir.join("install-evidence").is_file());
        assert!(layout.store_dir.join("other-download").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_cleans_only_the_new_version_with_rebuild_evidence() {
        let (root, layout, failed) = local_install_failure_case(
            "ERR_PNPM_UNEXPECTED_STORE Unexpected store location",
            STORE_MISMATCH_EXIT,
            false,
        )
        .await;
        assert!(failed
            .message
            .unwrap()
            .contains("ERR_PNPM_UNEXPECTED_STORE"));
        assert!(!layout.dir.exists());
        assert!(layout.versions_dir.join("1.2.3/other-version").is_file());
        assert!(layout.store_dir.join("other-download").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_preserves_existing_versions_even_with_rebuild_evidence() {
        let (root, layout, failed) = local_install_failure_case(
            "ERR_PNPM_UNEXPECTED_STORE Unexpected store location",
            STORE_MISMATCH_EXIT,
            true,
        )
        .await;
        assert!(failed.message.unwrap().contains("无法确认版本目录可重建"));
        assert!(layout.dir.join("existing").is_file());
        assert!(layout.store_dir.join("other-download").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    const STORE_MISMATCH_EXIT: &str = r#"
printf 'The dependencies at "%s/node_modules" are currently linked from the store at "/previous-store".\n' "$3" >&2
exit 1
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_preserves_the_version_after_unexplained_termination() {
        for (output, command, status) in [
            ("Killed", "exit 137", "退出码 137"),
            ("", "exit 134", "退出码 134"),
            ("disk extent allocation failed", "exit 139", "退出码 139"),
            ("process stopped", r#"kill -KILL "$$""#, "signal: 9"),
        ] {
            let (root, layout, failed) = local_install_failure_case(output, command, false).await;
            let message = failed.message.unwrap();
            let log = layout
                .data_dir
                .join(format!("logs/install-{}.log", failed.id));
            for expected in ["原因待确认", status, log.to_str().unwrap()] {
                assert!(message.contains(expected), "{message}");
            }
            if !output.is_empty() {
                assert!(message.contains(output), "{message}");
            }
            assert!(!message.contains("内存不够"), "{message}");
            assert!(layout.dir.join("install-evidence").is_file());
            assert!(layout.store_dir.join("other-download").is_file());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_reports_explicit_memory_evidence_and_log_path() {
        for evidence in [
            "ERR_PNPM_ENOMEM mmap failed",
            "Error: spawn /Applications/Tools Folder/node ENOMEM",
            "FATAL ERROR: Zone Allocation failed - process out of memory",
        ] {
            let (root, layout, failed) =
                local_install_failure_case(evidence, "exit 1", false).await;
            let message = failed.message.unwrap();
            let log = layout
                .data_dir
                .join(format!("logs/install-{}.log", failed.id));
            for expected in ["内存不够", evidence, "退出码 1", log.to_str().unwrap()] {
                assert!(message.contains(expected), "{message}");
            }
            assert!(layout.dir.join("install-evidence").is_file());
            assert!(layout.store_dir.join("other-download").is_file());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_registry_error_keeps_enomem_as_a_package_name() {
        let evidence = "ERR_PNPM_FETCH_404 GET https://registry.npmjs.org/enomem: Not Found";
        let (root, layout, failed) = local_install_failure_case(evidence, "exit 1", false).await;
        let message = failed.message.unwrap();
        assert!(message.contains(evidence), "{message}");
        assert!(!message.contains("内存不够"), "{message}");
        assert!(layout.dir.join("install-evidence").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_does_not_read_out_of_memory_in_a_filename_as_a_diagnostic() {
        let evidence = r#"Error: ENOENT: no such file or directory, open "/tmp/out of memory.js""#;
        let (root, layout, failed) = local_install_failure_case(evidence, "exit 1", false).await;
        let message = failed.message.unwrap();
        assert!(message.contains(evidence), "{message}");
        assert!(!message.contains("内存不够"), "{message}");
        assert!(layout.dir.join("install-evidence").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_reports_spawn_enomem_with_the_log_path() {
        let app = install_app(state_with(crate::remote::testing::idle()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();
        let layout = install_layout(&Host::local(), &state.data_dir, "0.1.0-rc.6").unwrap();
        state.tasks.lock().await.get_mut("t-1").unwrap().host_id =
            crate::config::LOCAL_HOST_ID.to_string();
        let mut cmd = tokio::process::Command::new("/bin/sh");
        unsafe {
            cmd.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::ENOMEM)));
        }
        let message = run_local_pnpm_step(
            app.handle(),
            &state,
            "t-1",
            &layout,
            cmd,
            PnpmStep::SourceInstall,
        )
        .await
        .unwrap_err();
        for expected in [
            "内存不够",
            "启动失败",
            layout
                .data_dir
                .join("logs/install-t-1.log")
                .to_str()
                .unwrap(),
        ] {
            assert!(message.contains(expected), "{message}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_source_install_checks_the_checkout_and_registers_only_after_build() {
        for (lockfile, expected_error) in [
            (Some("lockfileVersion: '9.0'\nimporters:\n  .: {}\n"), None),
            (
                Some("lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  koffi@3.2.1: {}\n"),
                Some("无法确认缺失原因"),
            ),
            (None, Some("读取本机源码清单")),
        ] {
            let mut state = state_with(crate::remote::testing::idle());
            let root = state.data_dir.clone();
            let tools = root.join("tools");
            std::fs::create_dir_all(&tools).unwrap();
            let node = tools.join("node");
            let pnpm = tools.join("pnpm");
            write_test_tool(&tools.join("npm"), "echo '[]'");
            write_test_tool(&node, "exit 1");
            write_test_tool(
                &pnpm,
                r#"
case "$1" in
    --version) echo 12.11.2 ;;
    install) touch install-ran ;;
    run) mkdir -p apps/cli/lib; echo fixture > apps/cli/lib/bin.js ;;
    *) exit 1 ;;
esac
"#,
            );
            let host = &mut state.config.get_mut().unwrap().hosts[0];
            host.toolchain_overrides.node = Some(node.clone());
            host.toolchain_overrides.pnpm = Some(pnpm);
            host.toolchain.node = Some(crate::config::BoundTool {
                path: node,
                version: "v26.0.0".to_string(),
            });
            let host = host.clone();
            let dir = install_layout(&host, &state.data_dir, "0.1.0-rc.6")
                .unwrap()
                .dir;
            let cli = dir.join("apps/cli");
            std::fs::create_dir_all(&cli).unwrap();
            let manifest = cli.join("package.json");
            if let Some(lockfile) = lockfile {
                std::fs::write(manifest, "{}").unwrap();
                std::fs::write(dir.join("pnpm-lock.yaml"), lockfile).unwrap();
            } else {
                std::fs::create_dir(manifest).unwrap();
            }
            let home = host
                .dedicated_home_path(&state.data_dir, "0.1.0-rc.6")
                .unwrap();
            std::fs::create_dir_all(crate::profile::profiles_dir(&home).join("__temp__")).unwrap();
            let task = run_source_install_task(&install_app(state), &host).await;
            if let Some(expected) = expected_error {
                assert_eq!(task.state, TaskState::Error, "{task:?}");
                assert!(
                    task.message.as_deref().unwrap().contains(expected),
                    "{task:?}"
                );
                assert!(!cli.join("lib/bin.js").exists());
            } else {
                assert_eq!(task.state, TaskState::Done, "{task:?}");
                assert!(task
                    .logs
                    .iter()
                    .any(|line| line.contains("没有外部依赖可补建")));
                assert!(cli.join("lib/bin.js").is_file());
            }
            assert_eq!(dir.join("install-ran").is_file(), lockfile.is_some());
            assert!(dir.is_dir());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_reports_store_integrity_evidence_without_cleanup() {
        let (root, layout, failed) = local_install_failure_case(
            "Error: ERR_PNPM_UNEXPECTED_PKG_CONTENT_IN_STORE package checksum mismatch",
            "exit 1",
            false,
        )
        .await;
        let message = failed.message.unwrap();
        let log = layout.data_dir.join("logs/latest.log");
        assert!(
            message.contains("ERR_PNPM_UNEXPECTED_PKG_CONTENT_IN_STORE"),
            "{message}"
        );
        assert!(
            message.contains(layout.store_dir.to_str().unwrap()),
            "{message}"
        );
        assert!(
            message.contains("手动核查") && message.contains(log.to_str().unwrap()),
            "{message}"
        );
        assert!(layout.dir.join("install-evidence").is_file());
        assert!(layout.store_dir.join("other-download").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    async fn local_install_failure_case(
        evidence: &str,
        terminate: &str,
        existing: bool,
    ) -> (PathBuf, InstallLayout, TaskInfo) {
        let root = local_install_scratch("version-failure");
        let mut state = state_with(crate::remote::testing::idle());
        state.config_path = root.join("config.json");
        state.data_dir = root.join("data");
        let tools = root.join("tools");
        std::fs::create_dir(&tools).unwrap();
        let node = tools.join("node");
        let pnpm = tools.join("pnpm");
        write_test_tool(&node, "exit 1");
        write_test_tool(&tools.join("npm"), r#"printf '["0.1.0-rc.6"]'"#);
        write_test_tool(
            &pnpm,
            &format!(
                r#"
if [ "$1" = "--version" ]; then printf '12.11.2\n'; exit; fi
printf 'diagnostic evidence\n' > "$3/install-evidence"
echo '{evidence}' >&2
{terminate}
"#
            ),
        );
        let host = &mut state.config.get_mut().unwrap().hosts[0];
        host.toolchain_overrides.node = Some(node.clone());
        host.toolchain_overrides.pnpm = Some(pnpm);
        host.toolchain.node = Some(crate::config::BoundTool {
            path: node,
            version: "v26.0.0".to_string(),
        });
        let layout = install_layout(host, &state.data_dir, "0.1.0-rc.6").unwrap();
        if existing {
            std::fs::create_dir_all(&layout.dir).unwrap();
            std::fs::write(layout.dir.join("existing"), "original version files").unwrap();
        }
        std::fs::create_dir_all(layout.versions_dir.join("1.2.3")).unwrap();
        std::fs::write(
            layout.versions_dir.join("1.2.3/other-version"),
            "other version",
        )
        .unwrap();
        std::fs::create_dir_all(&layout.store_dir).unwrap();
        let cache = layout.store_dir.join("other-download");
        std::fs::write(&cache, "shared cache").unwrap();
        let app = install_app(state);
        let state = app.state::<AppState>();
        let id = start_create_instance_task(
            app.handle().clone(),
            app.state::<AppState>(),
            "0.1.0-rc.6".to_string(),
            "0.1.0-rc.6".to_string(),
            None,
        )
        .await
        .unwrap();
        let failed = wait_for_install(&state, &id, |task| task.state == TaskState::Error).await;
        (root, layout, failed)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_retries_an_ordinary_enomem_exit_and_can_succeed() {
        let task = local_install_with_build_manifest(
            r#"if [ ! -e retried ]; then
                touch retried
                echo "npm error code ENOMEM" >&2
                exit 1
            fi
            printf "layoutVersion: 5\npendingBuilds: []\n" > "$manifest""#,
            "exit 1",
        )
        .await;
        assert_eq!(task.state, TaskState::Done, "{task:?}");
        assert_eq!(
            task.logs
                .iter()
                .filter(|line| line.contains("安装失败，正在重试"))
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_install_task_reports_an_unreadable_build_manifest() {
        let task = local_install_with_build_manifest(r#"mkdir "$manifest""#, "exit 1").await;
        assert_eq!(task.state, TaskState::Error);
        let error = task.message.unwrap();
        assert!(
            error.contains("读取依赖构建清单") && error.contains(".modules.yaml"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_tasks_rebuild_only_when_the_build_manifest_lists_pending_packages() {
        const EMPTY: &str = r#"printf '{"layoutVersion":5,"pendingBuilds":[]}\n' > "$manifest""#;
        const PENDING: &str =
            r#"printf 'layoutVersion: 5\npendingBuilds: [koffi@3.2.1]\n' > "$manifest""#;

        let task = local_install_with_build_manifest(EMPTY, "exit 1").await;
        assert_eq!(task.state, TaskState::Done, "{task:?}");
        assert!(!task.logs.iter().any(|line| line.contains("pnpm rebuild")));

        let task = local_install_with_build_manifest(PENDING, EMPTY).await;
        assert_eq!(task.state, TaskState::Done, "{task:?}");
        assert!(task
            .logs
            .iter()
            .any(|line| line.contains("依赖构建脚本补建完成")));

        for (install, rebuild, expected) in [
            (":", "exit 1", "pnpm install 后缺少依赖构建清单"),
            (
                r#"printf '[]\n' > "$manifest""#,
                "exit 1",
                "解析依赖构建清单",
            ),
            (
                PENDING,
                r#"rm "$manifest""#,
                "pnpm rebuild 后缺少依赖构建清单",
            ),
        ] {
            let task = local_install_with_build_manifest(install, rebuild).await;
            assert_eq!(task.state, TaskState::Error);
            let error = task.message.unwrap();
            assert!(
                error.contains(expected) && error.contains(".modules.yaml"),
                "{error}"
            );
        }
    }

    #[cfg(unix)]
    async fn local_install_with_build_manifest(install: &str, rebuild: &str) -> TaskInfo {
        let mut state = state_with(crate::remote::testing::idle());
        let root = state.data_dir.clone();
        let tools = root.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let node = tools.join("node");
        let pnpm = tools.join("pnpm");
        write_test_tool(&tools.join("npm"), r#"printf '["0.1.0-rc.6"]'"#);
        write_test_tool(
            &node,
            r#"
mkdir -p "$DSH_HOME/profiles/web"
printf '{}\n' > "$DSH_HOME/profiles/web/package.json"
printf 'dsh web: http://127.0.0.1:8080/?token=fixture-secret\n'
"#,
        );
        write_test_tool(
            &pnpm,
            &format!(
                r#"
case "$1" in
    --version) printf '12.11.2\n' ;;
    install)
        cd "$3"
        mkdir -p node_modules/@deepseek-ai/dsh/lib
        printf 'fixture\n' > node_modules/@deepseek-ai/dsh/lib/bin.js
        manifest=node_modules/.modules.yaml
        {install}
        ;;
    rebuild)
        manifest=node_modules/.modules.yaml
        {rebuild}
        ;;
    *) exit 1 ;;
esac
"#
            ),
        );
        let host = &mut state.config.get_mut().unwrap().hosts[0];
        host.toolchain_overrides.node = Some(node.clone());
        host.toolchain_overrides.pnpm = Some(pnpm);
        host.toolchain.node = Some(crate::config::BoundTool {
            path: node,
            version: "v26.0.0".to_string(),
        });
        let app = install_app(state);
        let state = app.state::<AppState>();
        let id = start_create_instance_task(
            app.handle().clone(),
            app.state::<AppState>(),
            "0.1.0-rc.6".to_string(),
            "0.1.0-rc.6".to_string(),
            None,
        )
        .await
        .unwrap();
        let task = wait_for_install(&state, &id, |task| !task.holds_install_slot()).await;
        std::fs::remove_dir_all(root).unwrap();
        task
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_install_can_retry_after_template_failure_and_cancellation() {
        let root = local_install_scratch("template-retry");
        let mut state = state_with(crate::remote::testing::idle());
        state.config_path = root.join("config.json");
        state.data_dir = root.join("data");
        let tool_bin = root.join("tools");
        std::fs::create_dir_all(&tool_bin).unwrap();
        let node = tool_bin.join("node");
        let npm = tool_bin.join("npm");
        let pnpm = tool_bin.join("pnpm");
        let registry = "https://registry.example.invalid/npm";
        let npm_versions = r#"
[ "$(command -v node)" = "$(dirname -- "$0")/node" ]
[ "$*" = "view @deepseek-ai/dsh versions --json --registry https://registry.example.invalid/npm" ]
printf '["0.1.0-rc.6"]'
"#;
        write_test_tool(&npm, "echo 'fixture registry failure' >&2; exit 1");
        write_test_tool(
            &pnpm,
            r#"
if [ "$1" = "--version" ]; then printf '12.11.2\n'; exit; fi
[ "$1" = "install" ]
case " $* " in *" --registry https://registry.example.invalid/npm "*) ;; *) exit 1 ;; esac
mkdir -p "$3/node_modules/@deepseek-ai/dsh/lib"
printf 'fixture\n' > "$3/node_modules/@deepseek-ai/dsh/lib/bin.js"
printf 'layoutVersion: 5\npendingBuilds: []\n' > "$3/node_modules/.modules.yaml"
"#,
        );
        write_test_tool(
            &node,
            r#"
printf '%s\n' "$$" > "$(dirname -- "$0")/failed.pid"
printf 'dsh web: http://127.0.0.1:bad/?token=fixture-secret\n'
echo 'fixture template failure' >&2
exec 1>&-
exec /bin/sleep 10
"#,
        );
        let host = &mut state.config.get_mut().unwrap().hosts[0];
        host.registry = Some(format!(" {registry} "));
        host.toolchain_overrides.node = Some(node.clone());
        host.toolchain_overrides.pnpm = Some(pnpm);
        host.toolchain.node = Some(crate::config::BoundTool {
            path: node.clone(),
            version: "v26.0.0".to_string(),
        });
        let app = install_app(state);
        let state = app.state::<AppState>();
        let start = || {
            start_create_instance_task(
                app.handle().clone(),
                app.state::<AppState>(),
                "0.1.0-rc.6".to_string(),
                "0.1.0-rc.6".to_string(),
                None,
            )
        };

        let failed_lookup = start().await.unwrap();
        let failed = wait_for_install(&state, &failed_lookup, |task| {
            task.state == TaskState::Error
        })
        .await;
        assert!(failed
            .logs
            .iter()
            .any(|line| line.contains("fixture registry failure")));
        assert!(!state.data_dir.join("versions").exists());

        write_test_tool(&npm, npm_versions);
        let first = start().await.unwrap();
        let failed = wait_for_install(&state, &first, |task| !task.holds_install_slot()).await;
        assert_eq!(failed.state, TaskState::Error);
        assert!(failed
            .message
            .as_deref()
            .is_some_and(|message| message.contains("fixture template failure")));
        assert!(failed
            .logs
            .iter()
            .any(|line| line.contains("fixture template failure")));
        assert!(failed
            .logs
            .iter()
            .all(|line| !line.contains("fixture-secret")));
        {
            let cfg = state.config.lock().unwrap();
            assert!(cfg.versions.is_empty() && cfg.homes.is_empty() && cfg.instances.is_empty());
        }
        assert!(!state.config_path.exists());

        write_test_tool(
            &node,
            r#"
printf '%s\n' "$$" > "$(dirname -- "$0")/cancelled.pid"
echo 'fixture warmup started'
exec /bin/sleep 10
"#,
        );
        let second = start().await.unwrap();
        wait_for_install(&state, &second, |task| {
            task.logs
                .iter()
                .any(|line| line.contains("fixture warmup started"))
        })
        .await;
        cancel_install(app.handle().clone(), &state, &second)
            .await
            .unwrap();
        let cancelled = wait_for_install(&state, &second, |task| !task.holds_install_slot()).await;
        assert_eq!(cancelled.state, TaskState::Cancelled);
        assert!(cancelled
            .logs
            .iter()
            .any(|line| line.contains("fixture warmup started")));
        assert!(!state.config_path.exists());

        write_test_tool(
            &node,
            r#"
[ "$6" = --port ] && [ "$7" = 0 ] || { echo 'fixture expected --port 0' >&2; exit 1; }
printf '%s\n' "$$" > "$(dirname -- "$0")/done.pid"
mkdir -p "$DSH_HOME/profiles/web"
printf '{}\n' > "$DSH_HOME/profiles/web/package.json"
printf '%s\n' '- id: webserver' '  port: 45812' > "$DSH_HOME/profiles/web/cordis.patch.yml"
printf 'dsh web: http://127.0.0.1:0/\n'
printf 'dsh web: http://[::1]:45812/?token=fixture-secret\n'
exec /bin/sleep 10
"#,
        );
        let third = start().await.unwrap();
        let done = wait_for_install(&state, &third, |task| !task.holds_install_slot()).await;
        assert_eq!(done.state, TaskState::Done, "{:?}", done.message);
        assert!(done
            .logs
            .iter()
            .any(|line| line.contains("web profile 初始化已就绪（端口 45812）")));
        assert!(done
            .logs
            .iter()
            .all(|line| !line.contains("fixture-secret")));
        let cfg: crate::config::Config =
            serde_json::from_slice(&std::fs::read(&state.config_path).unwrap()).unwrap();
        assert_eq!(
            (cfg.versions.len(), cfg.homes.len(), cfg.instances.len()),
            (1, 1, 1)
        );
        assert_eq!(cfg.instances[0].home_id, cfg.homes[0].id);
        assert_eq!(cfg.instances[0].version_id, cfg.versions[0].id);
        assert!(cfg.homes[0]
            .path
            .join("profiles/__temp__/package.json")
            .is_file());
        let patch = cfg.homes[0].path.join("profiles/__temp__/cordis.patch.yml");
        assert_eq!(
            std::fs::read_to_string(patch).unwrap(),
            "- id: webserver\n  port: 0\n"
        );
        for outcome in ["failed", "cancelled", "done"] {
            let pid: i32 = std::fs::read_to_string(tool_bin.join(format!("{outcome}.pid")))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "{outcome}: pid {pid}");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_worker_keeps_the_version_slot_until_cleanup_finishes() {
        let app = install_app(state_with(crate::remote::testing::idle()));
        running_install_task(&app, "t-old").await;
        let state = app.state::<AppState>();
        {
            let mut tasks = state.tasks.lock().await;
            let old = tasks.get_mut("t-old").unwrap();
            old.host_id = crate::config::LOCAL_HOST_ID.to_string();
        }
        cancel_install(app.handle().clone(), &state, "t-old")
            .await
            .unwrap();
        let err = start_create_instance_task(
            app.handle().clone(),
            app.state::<AppState>(),
            "0.1.0-rc.6".to_string(),
            "0.1.0-rc.6".to_string(),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("收尾"), "{err}");
        assert!(remove_task(app.state::<AppState>(), "t-old".to_string())
            .await
            .is_err());
        finish_task(
            app.handle(),
            &state,
            "t-old",
            Err::<(), _>("任务已取消".to_string()),
            |_, _| {},
        )
        .await;
        assert!(remove_task(app.state::<AppState>(), "t-old".to_string())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn a_local_install_approves_the_packages_pnpm_reported() {
        let root = local_install_scratch("local-approve");
        let dir = root.join("versions/0.1.0-rc.6");
        let pnpm = fake_pnpm(&root, "approve", Some("koffi"));
        let app = install_app(state_with(crate::remote::testing::idle()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();

        let outcome = install_via_pnpm(
            app.handle(),
            &state,
            "t-1",
            &install_layout(&Host::local(), &root, "0.1.0-rc.6").unwrap(),
            &pnpm,
            "0.1.0-rc.6",
        )
        .await;

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(pnpm_runs(&root, "approve"), 2, "被拒一次，批准后一次装成");
        let manifest = std::fs::read_to_string(dir.join("pnpm-workspace.yaml")).unwrap();
        assert!(manifest.contains("  koffi: true"), "{manifest}");
        assert!(
            manifest.contains("\"@deepseek-ai/dsh-subprocess-local\": true"),
            "scoped 包名也要写进去：{manifest}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_local_install_that_keeps_refusing_ends_in_a_failure() {
        let root = local_install_scratch("local-refuse");
        let pnpm = fake_pnpm(&root, "refuse", None);
        let app = install_app(state_with(crate::remote::testing::idle()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();

        let err = install_via_pnpm(
            app.handle(),
            &state,
            "t-1",
            &install_layout(&Host::local(), &root, "0.1.0-rc.6").unwrap(),
            &pnpm,
            "0.1.0-rc.6",
        )
        .await
        .expect_err("一直拒绝下去不是安装成功");

        assert!(
            pnpm_runs(&root, "refuse") <= 3,
            "同一份拒绝不能被反复重试，跑了 {} 次",
            pnpm_runs(&root, "refuse")
        );
        assert!(err.contains("构建脚本"), "{err}");
        assert!(err.contains("koffi"), "理由要点出 pnpm 报出的包名：{err}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_local_build_script_failure_after_approval_is_not_reported_as_an_unknown_approval() {
        let root = local_install_scratch("local-postinstall");
        let layout = install_layout(&Host::local(), &root, "0.1.0-rc.6").unwrap();
        let other_task = layout.store_dir.join("other-download");
        std::fs::create_dir_all(&layout.store_dir).unwrap();
        std::fs::write(&other_task, "用作另一个任务的缓存").unwrap();
        let pnpm = fake_pnpm_that_fails_a_build_script(&root, "postinstall");
        let app = install_app(state_with(crate::remote::testing::idle()));
        running_install_task(&app, "t-1").await;
        let state = app.state::<AppState>();

        let err = install_via_pnpm(app.handle(), &state, "t-1", &layout, &pnpm, "0.1.0-rc.6")
            .await
            .expect_err("postinstall 失败不是安装成功");

        assert!(
            err.contains("postinstall") && err.contains("127"),
            "失败摘要要来自本轮：{err}"
        );
        assert!(
            !err.contains("还不认识的批准方式"),
            "第 1 轮的拒绝不能拿来解释后面的失败：{err}"
        );
        assert!(other_task.is_file());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_local_install_keeps_the_paths_and_registry_it_always_had() {
        let data_dir = Path::new("/Users/me/Library/Application Support/in.dsh-plug.dsh-launcher");
        let layout = install_layout(&Host::local(), data_dir, "0.1.0-rc.6").unwrap();

        assert_eq!(layout.versions_dir, data_dir.join("versions"));
        assert_eq!(layout.dir, data_dir.join("versions").join("0.1.0-rc.6"));
        assert_eq!(layout.store_dir, data_dir.join(".pnpm-store"));
        assert_eq!(layout.data_dir, data_dir);
        assert!(layout.extra_env.is_empty(), "本机不带远端那套额外环境变量");
        assert_eq!(layout.registry, crate::toolchain::registry_mirror());
    }

    #[test]
    fn a_remote_install_uses_that_hosts_paths_registry_and_environment() {
        let layout = install_layout(&remote_host(), Path::new("/launcher"), "0.1.0-rc.6").unwrap();

        assert_eq!(layout.data_dir, Path::new(REMOTE_DATA_DIR));
        assert_eq!(
            layout.dir,
            Path::new(&format!("{REMOTE_DATA_DIR}/versions/0.1.0-rc.6"))
        );
        assert_eq!(
            layout.store_dir,
            Path::new(&format!("{REMOTE_DATA_DIR}/.pnpm-store"))
        );
        assert_eq!(
            layout.versions_dir,
            Path::new(&format!("{REMOTE_DATA_DIR}/versions"))
        );
        assert_eq!(
            layout.registry.as_deref(),
            Some("https://mirror.example/npm")
        );
        assert_eq!(
            layout.extra_env,
            vec![(
                "HTTPS_PROXY".to_string(),
                "http://10.0.0.1:8080".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn a_remote_install_spawns_that_hosts_own_command() {
        let layout = install_layout(&remote_host(), Path::new("/launcher"), "0.1.0-rc.6").unwrap();
        let pnpm = Path::new("/home/demo/.local/share/pnpm/pnpm");
        let argv = remote_npm_install_argv(pnpm, &layout, "0.1.0-rc.6");

        assert_eq!(argv[0], "/bin/sh");
        assert_eq!(argv[1], "-c");
        assert!(
            argv[2].starts_with(&format!("mkdir -p '{REMOTE_DATA_DIR}/versions/0.1.0-rc.6'")),
            "要在那台机器上建好版本目录：{}",
            argv[2]
        );
        assert!(
            argv[2].contains("<<<DSH-EXIT>>>"),
            "退出码要写进日志：{}",
            argv[2]
        );
        assert!(
            argv[2].contains("/home/demo/.local/share/pnpm/pnpm"),
            "工具用探到的绝对路径：{}",
            argv[2]
        );

        let fake = FakeTransport::new().answering(FakeAnswer::Pid(4242));
        let state = state_with(fake.clone());
        let log = remote_step_log_path(&layout.data_dir, "t-1", "npm-1");

        let node_bin = vec!["/home/demo/.nvm/versions/node/v22.14.0/bin".to_string()];
        let run = spawn_remote_run(&state, &remote_target(), &argv, &log, &node_bin)
            .await
            .expect("要能起一个脱离会话的远端进程");
        assert_eq!(run.pid, 4242);

        let calls = fake.calls();
        let script = match calls.last() {
            Some(FakeCall::Spawn(script)) => script.clone(),
            other => panic!("排错了：{other:?}"),
        };
        assert!(script.contains("nohup setsid"), "{script}");
        assert!(
            script.contains("export PATH='/home/demo/.nvm/versions/node/v22.14.0/bin':\"$PATH\""),
            "生命周期脚本要能在 PATH 上找到 node：{script}"
        );
        assert!(
            script.contains("HTTPS_PROXY=http://10.0.0.1:8080"),
            "主机记录里的额外环境变量要跟着命令走：{script}"
        );
        assert!(
            script.contains("/home/demo/.local/share/pnpm/pnpm"),
            "要用那台机器上探到的绝对路径：{script}"
        );
        assert!(
            script.contains("https://mirror.example/npm"),
            "registry 来自那条主机记录：{script}"
        );
        assert!(
            script.contains(&format!("{REMOTE_DATA_DIR}/.pnpm-store")),
            "store 在那台机器的数据目录下：{script}"
        );
        assert!(script.contains("@deepseek-ai/dsh@0.1.0-rc.6"), "{script}");
        assert!(
            script.contains(&log),
            "输出写到那台机器上的日志，启动器读它：{script}"
        );
        assert!(
            !script.contains("/Users/"),
            "远端安装的脚本里不该有本机路径：{script}"
        );
    }

    #[tokio::test]
    async fn cancelling_waits_until_the_remote_install_tree_is_really_gone() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::stdout(marked("{\"alive\":true}")))
            .answering(FakeAnswer::stdout(marked("{\"alive\":false}")));
        let state = state_with(fake.clone());
        let run = RemoteRun {
            host: remote_target(),
            pid: 4242,
        };

        stop_remote_run(&state, &run)
            .await
            .expect("停掉之后要确认它没了");

        let calls = fake.calls();
        assert_eq!(
            calls[0],
            FakeCall::StopGroup(4242),
            "要按进程组停：只停组长会留下占着 store 锁的子进程"
        );
        assert!(calls.len() >= 2, "停完要确认它真的没了：{calls:?}");
        match &calls[1] {
            FakeCall::Run(script) => assert!(script.contains("dsh_pid=4242"), "{script}"),
            other => panic!("排错了：{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_cancel_that_cannot_reach_the_host_says_so() {
        let fake = FakeTransport::new().answering(FakeAnswer::fail(
            crate::ssh::HostErrorKind::Unreachable,
            "ssh: connect to host lab port 22: Connection refused",
        ));
        let state = state_with(fake);
        let run = RemoteRun {
            host: remote_target(),
            pid: 4242,
        };

        let err = stop_remote_run(&state, &run).await.unwrap_err();
        assert!(err.contains("没能停掉"), "{err}");
        assert!(err.contains("4242"), "要点出是哪个进程：{err}");
    }

    #[tokio::test]
    async fn a_cancel_the_click_missed_is_stopped_by_the_worker() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::stdout(marked("{\"alive\":false}")));
        let state = state_with(fake.clone());
        let run = RemoteRun {
            host: remote_target(),
            pid: 4242,
        };

        stop_run_on_cancel(&state, "t-1", &run).await.unwrap();

        assert_eq!(
            fake.calls()[0],
            FakeCall::StopGroup(4242),
            "worker 自己也要停那棵树，而不是只把任务标成已取消"
        );
    }

    #[test]
    fn a_remote_install_that_ran_out_of_memory_is_told_apart_from_a_network_failure() {
        let log = "Progress: resolved 213, reused 0, downloaded 44\nnode: Cannot allocate memory\n";
        let memory = remote_install_failure(
            &log.lines().map(str::to_string).collect::<Vec<_>>(),
            Some(137),
            &format!("{REMOTE_DATA_DIR}/logs/install-t-1-npm-3.log"),
        );
        assert!(memory.contains("内存不够"), "{memory}");
        assert!(
            memory.contains("Cannot allocate memory"),
            "理由要带上日志里的证据：{memory}"
        );
        assert!(memory.contains(REMOTE_DATA_DIR), "要说清日志在哪：{memory}");

        let network = remote_install_failure(
            &[
                "npm http fetch GET 200 https://registry.npmjs.org/@deepseek-ai%2fdsh".to_string(),
                " ERR_PNPM_FETCH_ECONNREFUSED  request to https://mirror.example/npm failed: connect ECONNREFUSED".to_string(),
            ],
            Some(1),
            &format!("{REMOTE_DATA_DIR}/logs/install-t-1-npm-1.log"),
        );
        assert!(network.contains("连不上 registry"), "{network}");
        assert!(
            network.contains("ECONNREFUSED"),
            "理由要带上日志里的证据：{network}"
        );
    }

    #[test]
    fn an_unclassified_remote_install_failure_keeps_the_reported_output() {
        let long_url = format!(
            "ENOMEM: fetch https://user:{}@registry.example",
            "secret".repeat(40)
        );
        let redacted = remote_install_failure(&[long_url], Some(1), "/logs/install.log");
        assert!(redacted.contains("ENOMEM"), "{redacted}");
        assert!(!redacted.contains("secret"));

        let other = remote_install_failure(
            &["pnpm: unknown option".to_string()],
            Some(1),
            &format!("{REMOTE_DATA_DIR}/logs/install-t-1-npm-1.log"),
        );
        assert!(other.contains("unknown option"), "{other}");
        assert!(
            !other.contains("内存不够") && !other.contains("连不上"),
            "{other}"
        );
    }

    #[test]
    fn a_remote_cleanup_stays_inside_that_hosts_data_directory() {
        let root = Path::new(REMOTE_DATA_DIR);
        assert!(inside(root, &root.join("versions/0.1.0-rc.6")));
        assert!(inside(root, &root.join("homes/0.1.0-rc.6")));
        assert!(inside(root, &root.join(".pnpm-store")));
        assert!(!inside(root, root), "数据目录本身不是可以删的东西");
        assert!(!inside(root, Path::new("/home/demo/.dsh")));
        assert!(!inside(
            root,
            Path::new("/home/demo/.local/share/dsh-launcher-other")
        ));
        assert!(
            !inside(root, &root.join("../secrets")),
            "带 .. 的路径一律拒绝"
        );
    }
}
