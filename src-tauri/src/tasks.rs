use crate::applog::redact_urls;
use crate::config::{
    commit, new_id, normalize_dir_path, resolve_host, Config, DshHome, DshInstance, DshVersion,
    Host, LOCAL_HOST_ID,
};
use crate::remote::{
    self, exit_status_of, InstallClaim, CUT_LINE_PREFIX_BYTES, MAX_LOG_LINE_BYTES, MAX_TAIL_BYTES,
};
use crate::runtime::{
    apply_pnpm_network_env, ensure_pnpm_for_task, ensure_pnpm_for_task_on, pnpm_install_args,
    pnpm_network_env, pnpm_store_flags_with, registry_for_host, store_dir,
};
use crate::ssh::{HostErrorKind, RemoteHost};
use crate::{bail, ensure, err, pstr, ser, AppState};
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;

pub const TASK_PROGRESS_EVENT: &str = "task://progress";
pub const TASK_LOG_EVENT: &str = "task://log";
const MAX_LOG_LINES: usize = 1000;
const TERMINAL_LOG_LINES: usize = 50;
const MAX_FINISHED_TASKS: usize = 20;
const BUILD_MANIFEST_PATH: &str = "node_modules/.modules.yaml";
const NET_WORDS: &str = "enotfound|econnrefused|econnreset|econnaborted|etimedout|eai_again|esockettimedout|getaddrinfo|no such host|temporary failure in name resolution|network is unreachable|socket hang up";
type Res<T> = Result<T, String>;
type SRes<T> = Result<T, StepErr>;
macro_rules! tlog { ($c:expr, $($t:tt)*) => { $c.log(&format!($($t)*)).await }; }
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    #[default]
    Running,
    Done,
    Error,
    Cancelled,
}
#[derive(Clone, Debug, Default, Serialize)]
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
    pub reserved_home_path: Option<PathBuf>,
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
    pub host: RemoteHost,
    pub pid: i32,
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
    fn claim(&self, tid: &str) -> InstallClaim {
        let ver = self.dir.file_name().expect("版本目录应以版本号结尾");
        let n = self.node.as_deref().unwrap_or(Path::new("node"));
        InstallClaim::new(n, &self.data_dir, &self.dir, &ver.to_string_lossy(), tid)
    }
}
struct TCtx<'a, R: Runtime>(&'a AppHandle<R>, &'a State<'a, AppState>, &'a str);
impl<R: Runtime> Clone for TCtx<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R: Runtime> Copy for TCtx<'_, R> {}
struct Runner<'a, R: Runtime>(TCtx<'a, R>, &'a Backend, &'a InstallLayout);
impl<R: Runtime> Clone for Runner<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R: Runtime> Copy for Runner<'_, R> {}
#[derive(Clone, Copy, PartialEq, Eq)]
enum PnpmStep {
    NpmInstall,
    SourceInstall,
    Rebuild,
    Animator,
    SourceBuild,
}
impl PnpmStep {
    fn label(self) -> &'static str {
        match self {
            Self::NpmInstall => "pnpm install",
            Self::SourceInstall => "pnpm install（源码）",
            Self::Rebuild => "pnpm rebuild",
            Self::Animator => "检查可选的电脑操作动画",
            Self::SourceBuild => "pnpm run build",
        }
    }
    fn net(self) -> bool {
        matches!(self, Self::NpmInstall | Self::SourceInstall)
    }
}
enum StepErr {
    Confirmed(String),
    RebuildVersion(String),
    Unconfirmed(String),
    Cancelled,
}
impl StepErr {
    fn msg(self) -> String {
        match self {
            Self::Confirmed(m) | Self::RebuildVersion(m) | Self::Unconfirmed(m) => m,
            Self::Cancelled => "任务已取消".into(),
        }
    }
}
enum Backend {
    Local(PathBuf),
    Remote(RemoteHost, PathBuf),
}
#[derive(Default)]
struct StepResult(
    Option<i32>,
    Vec<String>,
    Option<String>,
    Option<String>,
    String,
    bool,
);
impl StepResult {
    fn err(m: String, can: bool) -> Self {
        Self(None, vec![], None, Some(m), String::new(), can)
    }
}
pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
pub(crate) fn valid_version_string(v: &str) -> bool {
    !v.is_empty()
        && !matches!(v, "." | "..")
        && v.len() <= 64
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
}
pub(crate) fn inside(root: &Path, path: &Path) -> bool {
    let (r, p) = (root.to_string_lossy(), path.to_string_lossy());
    let r = r.trim_end_matches('/');
    !r.is_empty() && !p.split('/').any(|s| s == "..") && p.starts_with(&format!("{r}/"))
}
pub(crate) async fn task_is_running(s: &State<'_, AppState>, id: &str) -> bool {
    s.tasks()
        .await
        .get(id)
        .is_some_and(|t| t.state == TaskState::Running)
}
pub(crate) fn install_layout(host: &Host, data_dir: &Path, ver: &str) -> Res<InstallLayout> {
    let dd = host.data_dir(data_dir)?;
    let vd = dd.join("versions");
    let extra_env = if host.builtin {
        vec![]
    } else {
        host.extra_env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    Ok(InstallLayout {
        dir: vd.join(ver),
        versions_dir: vd,
        store_dir: store_dir(&dd),
        data_dir: dd,
        registry: registry_for_host(host),
        extra_env,
        path_dirs: vec![],
        node: None,
        rebuildable: false,
    })
}
#[tauri::command(rename_all = "snake_case")]
pub async fn start_install_version_task(
    app: AppHandle,
    state: State<'_, AppState>,
    version: String,
    host_id: Option<String>,
) -> Res<String> {
    let v = version.trim().to_string();
    ensure!(!v.is_empty(), "版本号不能为空");
    ensure!(valid_version_string(&v), "版本号格式不合法: {v}");
    let _lc = crate::process::lock_lifecycle(&state).await?;
    let (host, home) = {
        let cfg = state.cfg();
        let h = resolve_host(&cfg, host_id.as_deref())?.clone();
        ensure!(!cfg.has_inst_name(&h.id, &v, ""), "同名实例已存在");
        let hm = h.dedicated_home_path(&state.data_dir, &v)?;
        (h, hm)
    };
    let tid = {
        let mut tasks = state.tasks().await;
        let mut setup = None;
        for t in tasks
            .values()
            .filter(|t| t.holds_install_slot() && t.host_id == host.id)
        {
            ensure!(
                t.version != v,
                "版本 {v} 的安装任务还在运行或收尾，请稍后重试"
            );
            ensure!(
                t.instance_name.as_deref() != Some(v.as_str()),
                "同名实例的下载任务已在进行中"
            );
            ensure!(
                !t.reserved_home_path
                    .as_ref()
                    .is_some_and(|p| host.paths_equal(p, &home)),
                "该 DSH_HOME 已被其他安装任务占用"
            );
            setup.get_or_insert_with(|| t.instance_setup.clone());
        }
        let id = new_id("t");
        tasks.insert(
            id.clone(),
            TaskInfo {
                id: id.clone(),
                kind: "install-version".into(),
                label: format!("下载 DSH {v} 并创建实例"),
                version: v.clone(),
                host_id: host.id.clone(),
                created_at: now_millis(),
                instance_name: Some(v.clone()),
                reserved_home_path: Some(home),
                install_worker_active: true,
                instance_setup: setup.unwrap_or_default(),
                ..Default::default()
            },
        );
        id
    };
    emit_progress(&app, &tid, TaskState::Running, 0, None, None);
    let (wapp, wtid) = (app.clone(), tid.clone());
    tauri::async_runtime::spawn(async move {
        run_create_task(
            &wapp,
            &wapp.state(),
            &wtid,
            &v,
            &v,
            &host,
            github_tag_exists,
        )
        .await;
    });
    Ok(tid)
}
#[tauri::command]
pub async fn list_tasks(state: State<'_, AppState>) -> Res<Vec<TaskInfo>> {
    let mut out: Vec<_> = state.tasks().await.values().cloned().collect();
    for t in &mut out {
        match t.state {
            TaskState::Done => t.logs.clear(),
            TaskState::Error | TaskState::Cancelled => trim_terminal_log(t),
            _ => {}
        }
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.created_at));
    Ok(out)
}
#[tauri::command]
pub async fn remove_task(state: State<'_, AppState>, id: String) -> Res<()> {
    let mut tasks = state.tasks().await;
    let t = tasks.get(&id).ok_or("任务不存在")?;
    ensure!(
        t.state != TaskState::Running && !t.holds_install_slot(),
        "任务仍在运行或收尾，请稍后清除"
    );
    tasks.remove(&id);
    Ok(())
}
#[tauri::command]
pub async fn cancel_task(app: AppHandle, state: State<'_, AppState>, id: String) -> Res<()> {
    cancel_task_inner(&app, &state, &id).await
}
async fn cancel_task_inner<R: Runtime>(app: &AppHandle<R>, state: &AppState, id: &str) -> Res<()> {
    let remote = {
        let tasks = state.tasks().await;
        let t = tasks.get(id).ok_or("任务不存在")?;
        if t.state != TaskState::Running || t.instance_id.is_some() {
            return Ok(());
        }
        t.remote.clone()
    };
    if let Some(run) = &remote {
        stop_remote_run(state, run).await?;
    }
    let child = {
        let mut tasks = state.tasks().await;
        let Some(t) = tasks
            .get_mut(id)
            .filter(|t| t.state == TaskState::Running && t.instance_id.is_none())
        else {
            return Ok(());
        };
        (t.state, t.message) = (TaskState::Cancelled, Some("已取消".into()));
        trim_terminal_log(t);
        let ch = t.child.clone();
        prune_finished_tasks(&mut tasks);
        emit_progress(
            app,
            id,
            TaskState::Cancelled,
            0,
            Some("已取消".into()),
            None,
        );
        ch
    };
    if let Some(mut c) = match child {
        Some(ch) => ch.lock().await.take(),
        None => None,
    } {
        #[cfg(unix)]
        if let Some(pid) = c.id() {
            unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
        }
        let _ = c.kill().await;
    }
    Ok(())
}
async fn run_create_task<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    tid: &str,
    name: &str,
    ver: &str,
    host: &Host,
    tag_exists: impl AsyncFn(&str) -> Res<bool>,
) {
    let res = TCtx(app, state, tid)
        .create_instance(name, ver, host, tag_exists)
        .await;
    match &res {
        Ok(id) => crate::log_info!("任务 {tid} 完成，实例 {id} 已创建"),
        Err(m) => crate::log_error!("任务 {tid} 失败：{m}"),
    }
    finish_task(app, state, tid, res, |t, id| {
        (t.instance_id, t.reserved_home_path) = (Some(id), None)
    })
    .await;
}
impl<R: Runtime> TCtx<'_, R> {
    async fn running(self) -> bool {
        task_is_running(self.1, self.2).await
    }
    async fn check(self) -> SRes<()> {
        if self.running().await {
            Ok(())
        } else {
            Err(StepErr::Cancelled)
        }
    }
    async fn log(self, line: &str) {
        push_task_log(self.0, self.1, self.2, line).await;
    }
    async fn create_instance(
        self,
        name: &str,
        ver_s: &str,
        host: &Host,
        tag_exists: impl AsyncFn(&str) -> Res<bool>,
    ) -> Res<String> {
        let ex = self
            .1
            .cfg()
            .versions
            .iter()
            .find(|v| v.version == ver_s && v.host_id == host.id)
            .cloned();
        let was_reg = ex.is_some();
        let ver = match ex {
            Some(v) => v,
            None => {
                ensure!(self.running().await, "任务已取消");
                self.install_ver(host, ver_s, tag_exists).await?
            }
        };
        let (setup, reserved) = {
            let tasks = self.1.tasks().await;
            let t = tasks
                .get(self.2)
                .filter(|t| t.state == TaskState::Running)
                .ok_or("任务已取消")?;
            (t.instance_setup.clone(), t.reserved_home_path.clone())
        };
        let _g = setup.lock().await;
        if let Some(id) = commit_instance(self.1, self.2, name, host, &ver, was_reg, None).await? {
            return Ok(id);
        }
        let raw = pstr(&reserved.ok_or("缺少专属数据目录路径")?);
        let path = if host.builtin {
            let p = normalize_dir_path(&raw)?;
            fs::create_dir_all(&p).map_err(err("创建目录失败"))?;
            p
        } else {
            let tgt = RemoteHost::of(host, &self.1.data_dir).map_err(|e| e.message)?;
            self.1
                .rem(&tgt)
                .ensure_home_path(&raw)
                .await
                .map_err(ser)?
                .into()
        };
        ensure!(self.running().await, "任务已取消");
        if host.builtin {
            self.ensure_local_template(&path, &ver).await?;
        } else {
            tlog!(
                self,
                "正在「{}」上生成 web profile 模板…",
                host.display_name
            );
            crate::process::ensure_remote_web_profile_template(self.1, host, &ver, &path).await?;
        }
        let home = DshHome {
            id: new_id("h"),
            name: name.into(),
            path,
            host_id: host.id.clone(),
        };
        commit_instance(self.1, self.2, name, host, &ver, was_reg, Some(home))
            .await?
            .ok_or_else(|| "缺少 DSH_HOME".into())
    }
    async fn ensure_local_template(self, home: &Path, ver: &DshVersion) -> Res<()> {
        let profs = crate::profile::profiles_dir(home);
        let (tmp, web) = (profs.join("__temp__"), profs.join("web"));
        if tmp.exists() {
            return Ok(());
        }
        if web.is_dir() && fs::read_dir(&web).is_ok_and(|mut d| d.next().is_some()) {
            self.log("web profile 已存在，直接复制为 __temp__ 模板")
                .await;
            copy_web_template(home, &web, &tmp)?;
            self.log("web profile 模板 __temp__ 已创建").await;
            return Ok(());
        }
        let bin = crate::launch::version_bin(&ver.dir);
        ensure!(
            crate::launch::version_bin_ready(&ver.dir),
            "版本 {} 安装不完整（缺少 {}）",
            ver.version,
            bin.display()
        );
        self.log("正在初始化 web profile…").await;
        let node = crate::runtime::node_for_spawn_checked(self.1).await?;
        ensure!(self.running().await, "任务已取消");
        let mut child = crate::launch::template_boot_command(&node, &ver.dir, home, 0)
            .and_then(|mut c| c.kill_on_drop(true).spawn().map_err(ser))
            .map_err(err("启动 DSH 生成 profile 失败"))?;
        let err_tail = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reader = child.stderr.take().map(|e| {
            let (tail, app, tid) = (err_tail.clone(), self.0.clone(), self.2.to_string());
            tauri::async_runtime::spawn(async move {
                let (st, mut ls) = (app.state::<AppState>(), BufReader::new(e).lines());
                while let Ok(Some(l)) = ls.next_line().await {
                    let l = l.trim().to_string();
                    if l.is_empty() {
                        continue;
                    }
                    {
                        let mut g = tail.lock().unwrap();
                        if g.len() >= 200 {
                            g.remove(0);
                        }
                        g.push(l.clone());
                    }
                    push_task_log(&app, &st, &tid, &l).await;
                }
            })
        });
        let (mut tick, mut n, mut port) =
            (tokio::time::interval(Duration::from_millis(300)), 0, None);
        if let Some(out) = child.stdout.take() {
            let mut r = BufReader::new(out).lines();
            loop {
                tokio::select! {
                    line = r.next_line() => match line {
                        Ok(Some(l)) => {
                            let l = l.trim().to_string();
                            if !l.is_empty() { self.log(&l).await; }
                            port = crate::process::url_in(&l).as_deref().and_then(crate::process::port_of_url).filter(|&p| p != 0);
                            if port.is_some() { break; }
                        }
                        _ => break,
                    },
                    _ = tick.tick() => { n += 1; if n > 200 || !self.running().await { break; } }
                }
            }
        }
        let _ = (child.kill().await, child.wait().await);
        if let Some(r) = reader {
            let _ = tokio::time::timeout(Duration::from_secs(1), r).await;
        }
        ensure!(self.running().await, "任务已取消");
        let Some(port) = port else {
            let sum = error_tail(&err_tail.lock().unwrap(), &["error"], 2, false);
            bail!(
                "{}",
                if sum.is_empty() {
                    "生成 web profile 超时或失败".into()
                } else {
                    format!("生成 web profile 超时或失败：{sum}")
                }
            );
        };
        tlog!(self, "web profile 初始化已就绪（端口 {port}）");
        ensure!(web.exists(), "web profile 目录未生成");
        copy_web_template(home, &web, &tmp)?;
        self.log("web profile 模板 __temp__ 已创建").await;
        Ok(())
    }
    async fn install_ver(
        self,
        host: &Host,
        ver: &str,
        tag_exists: impl AsyncFn(&str) -> Res<bool>,
    ) -> Res<DshVersion> {
        let mut lay = install_layout(host, &self.1.data_dir, ver)?;
        let mk_ver = |dir| DshVersion {
            id: new_id("v"),
            version: ver.into(),
            dir,
            host_id: host.id.clone(),
        };
        let (on_npm, b, rclaim) = if host.builtin {
            let on = crate::commands::local_npm_has_version(self.1, ver, lay.registry.as_deref())
                .await?;
            if !on {
                tlog!(
                    self,
                    "@deepseek-ai/dsh@{ver} 未发布到 npm，检查 GitHub 标签 dsh-v{ver}…"
                );
                ensure!(
                    tag_exists(ver).await?,
                    "版本 {ver} 既未发布到 npm，也不存在 GitHub 标签 dsh-v{ver}"
                );
                ensure!(self.running().await, "任务已取消");
                lay.rebuildable = prepare_local_dir(&lay)?;
                let tb = Backend::Local(PathBuf::new());
                Runner(self, &tb, &lay)
                    .ensure_src(ver)
                    .await
                    .map_err(StepErr::msg)?;
                (
                    false,
                    Backend::Local(ensure_pnpm_for_task(self.0, self.1, self.2).await?),
                    None,
                )
            } else {
                let pnpm = ensure_pnpm_for_task(self.0, self.1, self.2).await?;
                ensure!(self.running().await, "任务已取消");
                lay.rebuildable = prepare_local_dir(&lay)?;
                (true, Backend::Local(pnpm), None)
            }
        } else {
            let tgt = RemoteHost::of(host, &self.1.data_dir).map_err(|e| e.message)?;
            ensure!(self.running().await, "任务已取消");
            let (pnpm, node, pdirs) =
                ensure_pnpm_for_task_on(self.0, self.1, self.2, Some(&host.id)).await?;
            (lay.path_dirs, lay.node) = (
                pdirs,
                Some(node.ok_or_else(crate::runtime::node_missing_error)?),
            );
            let claim = lay.claim(self.2);
            let st = claim
                .acquire(self.1.rem(&tgt))
                .await
                .map_err(|e| format!("无法取得远端版本 {ver} 的安装占位：{e}"))?;
            if st.complete {
                self.log("远端版本目录已安装完成，继续登记…").await;
                return Ok(mk_ver(lay.dir));
            }
            lay.rebuildable = st.rebuildable;
            let on = self
                .1
                .rem(&tgt)
                .npm_has_version(ver, lay.registry.as_deref())
                .await
                .map_err(ser)?;
            if !on {
                tlog!(self, "@deepseek-ai/dsh@{ver} 不在那台机器的 npm 上，检查 GitHub 标签 dsh-v{ver} 并从源码构建…");
                ensure!(
                    tag_exists(ver).await?,
                    "版本 {ver} 既未发布到 npm，也不存在 GitHub 标签 dsh-v{ver}"
                );
            }
            ensure!(self.running().await, "任务已取消");
            (on, Backend::Remote(tgt.clone(), pnpm), Some((claim, tgt)))
        };
        let rn = Runner(self, &b, &lay);
        let res = if on_npm {
            rn.npm_install(ver).await
        } else {
            if matches!(b, Backend::Remote(..)) {
                if let Err(e) = rn.ensure_src(ver).await {
                    return Err(rn.finalize_err(e).await);
                }
            }
            rn.build_src(ver).await
        };
        if let Err(e) = res {
            return Err(rn.finalize_err(e).await);
        }
        match rclaim {
            None => verify_local_install(&lay.dir).await?,
            Some((claim, tgt)) => claim.mark_complete(self.1.rem(&tgt)).await.map_err(|e| {
                format!("没能确认远端版本 {ver} 的完成状态，目录已保留，请重试：{e}")
            })?,
        }
        Ok(mk_ver(lay.dir))
    }
    async fn run_local(self, mut cmd: Command, what: &str) -> StepResult {
        let sc = cmd.as_std();
        let cmdline = std::iter::once(sc.get_program())
            .chain(sc.get_args())
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let cmdline = if what == PnpmStep::Animator.label() {
            what
        } else {
            &cmdline
        };
        tlog!(self, "$ {cmdline}");
        crate::log_debug!("run_streamed_command[{what}]: {cmdline}");
        if let Err(e) = crate::proxy::apply_to_command(&mut cmd) {
            return StepResult::err(e, false);
        }
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);
        let (sh, op, ep, li) = {
            let mut tasks = self.1.tasks().await;
            let Some(t) = tasks
                .get_mut(self.2)
                .filter(|t| t.state == TaskState::Running)
            else {
                return StepResult::err("任务已取消".into(), true);
            };
            let li = t.holds_install_slot() && t.host_id == LOCAL_HOST_ID;
            match cmd.kill_on_drop(true).spawn() {
                Ok(mut c) => {
                    let (o, e) = (c.stdout.take(), c.stderr.take());
                    let sh = Arc::new(Mutex::new(Some(c)));
                    t.child = Some(sh.clone());
                    (sh, o, e, li)
                }
                Err(e) => {
                    drop(tasks);
                    let msg = format!("{what} 启动失败: {e}（请确认已安装 Node.js 与 pnpm）");
                    let diag = if li && e.kind() == ErrorKind::OutOfMemory {
                        Some(
                            save_local_diag(
                                &self.1.data_dir,
                                self.2,
                                &format!("{what} 启动失败：内存不够（{e}）"),
                                &[],
                            )
                            .await,
                        )
                    } else {
                        None
                    };
                    return StepResult(None, vec![], diag, Some(msg), String::new(), false);
                }
            }
        };
        let col = Arc::new(Mutex::new(Vec::<String>::new()));
        let rds = [spawn_pipe(self, op, &col), spawn_pipe(self, ep, &col)];
        let (a, tid, hb) = (self.0.clone(), self.2.to_string(), sh.clone());
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                if !matches!(
                    hb.lock().await.as_mut().map(|c| c.try_wait()),
                    Some(Ok(None))
                ) {
                    break;
                }
                let st = a.state::<AppState>();
                let mut tasks = st.tasks().await;
                let Some(t) = tasks
                    .get_mut(&tid)
                    .filter(|t| t.state == TaskState::Running && t.percent < 99)
                else {
                    break;
                };
                t.percent = if t.percent < 90 {
                    (t.percent + 2).min(90)
                } else {
                    t.percent + 1
                };
                emit_progress(&a, &tid, TaskState::Running, t.percent, None, None);
            }
        });
        let status = loop {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let mut g = sh.lock().await;
            let Some(c) = g.as_mut() else {
                return StepResult::err("任务已取消".into(), true);
            };
            match c.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => continue,
                Err(e) => return StepResult::err(format!("{what} 等待失败: {e}"), false),
            }
        };
        if let Some(t) = self.1.tasks().await.get_mut(self.2) {
            t.child = None;
        }
        for r in rds.into_iter().flatten() {
            let _ = r.await;
        }
        let out = col.lock().await.clone();
        if status.success() {
            crate::log_debug!("run_streamed_command[{what}]: 完成");
            return StepResult(Some(0), out, None, None, String::new(), false);
        }
        let sum = error_tail(
            &out,
            &["err_pnpm", "error", "aborted", "failed", "timeout"],
            3,
            true,
        );
        let sum = if sum.is_empty() {
            format!("{what} 退出码 {status}（子进程未输出任何日志）")
        } else {
            sum
        };
        crate::log_warn!("{what} 失败（{status}）: {sum}");
        let code = status.code();
        let diag = if li && self.running().await {
            let raw = code.map_or_else(|| status.to_string(), |c| format!("退出码 {c}"));
            match exit_diag(&out, code, &raw) {
                Some(r) => Some(
                    save_local_diag(&self.1.data_dir, self.2, &format!("{what} 失败：{r}"), &out)
                        .await,
                ),
                None => None,
            }
        } else {
            None
        };
        StepResult(
            code,
            out,
            diag,
            Some(format!("{what} 失败: {sum}")),
            String::new(),
            false,
        )
    }
}
fn spawn_pipe<R: Runtime, P: tokio::io::AsyncRead + Unpin + Send + 'static>(
    ctx: TCtx<'_, R>,
    p: Option<P>,
    col: &Arc<Mutex<Vec<String>>>,
) -> Option<tauri::async_runtime::JoinHandle<()>> {
    let p = p?;
    let (a, tid, c) = (ctx.0.clone(), ctx.2.to_string(), col.clone());
    Some(tauri::async_runtime::spawn(async move {
        stream_pipe(a, tid, p, c).await
    }))
}
impl<R: Runtime> Runner<'_, R> {
    fn rem(&self) -> bool {
        matches!(self.1, Backend::Remote(..))
    }
    async fn ensure_src(self, ver: &str) -> SRes<()> {
        let path = self.2.dir.join("apps/cli/package.json");
        let lbl = format!(
            "{}源码清单 {}",
            if self.rem() { "远端" } else { "本机" },
            path.display()
        );
        let has = self.read_opt(&path, &lbl).await?.is_some();
        self.0.check().await?;
        if has {
            self.0.log("复用已克隆的源码目录").await;
            Ok(())
        } else {
            self.clone_src(ver).await
        }
    }
    async fn finalize_err(self, e: StepErr) -> String {
        match e {
            StepErr::Confirmed(m) => m,
            StepErr::Cancelled => "任务已取消".into(),
            StepErr::Unconfirmed(m) => format!("{m}。没能确认远端安装状态，未继续清理"),
            StepErr::RebuildVersion(m) => {
                if !self.0.running().await {
                    return "任务已取消".into();
                }
                let (lay, d) = (self.2, self.2.dir.display());
                let res = match self.1 {
                    Backend::Local(_) => {
                        let ok = lay.rebuildable
                            && fs::symlink_metadata(&lay.versions_dir).is_ok_and(|x| x.is_dir())
                            && fs::symlink_metadata(&lay.dir).is_ok_and(|x| x.is_dir());
                        if !ok {
                            return format!("{m}。无法确认版本目录可重建，已保留现场");
                        }
                        fs::remove_dir_all(&lay.dir)
                            .map_err(|e| format!("清理版本目录 {d} 失败：{e}"))
                    }
                    Backend::Remote(tgt, _) => {
                        if !lay.rebuildable {
                            return format!("{m}。无法确认版本目录可重建，已保留现场");
                        }
                        lay.claim(self.0 .2)
                            .remove_version(self.0 .1.rem(tgt))
                            .await
                            .map_err(|e| format!("没能确认远端目录 {d} 已清理：{e}"))
                    }
                };
                match res {
                    Ok(()) => {
                        self.0.log("已清理未完成的版本目录").await;
                        m
                    }
                    Err(e) => format!("{m}。{e}"),
                }
            }
        }
    }
    async fn npm_install(self, ver: &str) -> SRes<()> {
        let (mut att, mut rd, mut appr, mut rds) = (1u32, 0u32, Vec::<String>::new(), 0u32);
        let lay = self.2;
        loop {
            self.0.check().await?;
            rd += 1;
            self.allow_build_scripts(&appr).await?;
            let args = pnpm_install_args(
                &lay.dir,
                &lay.store_dir,
                lay.registry.as_deref(),
                &format!("@deepseek-ai/dsh@{ver}"),
            );
            let run = self
                .run_pnpm(&format!("npm-{rd}"), &args, PnpmStep::NpmInstall)
                .await?;
            if run.5 || !self.0.running().await {
                return Err(StepErr::Cancelled);
            }
            if run.0 == Some(0) {
                break;
            }
            if let Some(err) = self.pnpm_recovery(&run, PnpmStep::NpmInstall) {
                return Err(err);
            }
            let fail = || step_fail_msg(&run, self.rem());
            if !ordinary_exit(run.0) {
                return Err(StepErr::Confirmed(fail()));
            }
            if mentions_ignored_builds(&run.1) {
                if rds >= 2 {
                    let ns = appr.iter().take(6).cloned().collect::<Vec<_>>().join("、");
                    let ap = if ns.is_empty() {
                        "（pnpm 没有报出任何包名）".into()
                    } else {
                        format!("（{ns}）")
                    };
                    return Err(StepErr::Confirmed(format!("pnpm 仍然拒绝运行依赖的构建脚本：已经把它报出的包名{ap}写进 allowBuilds 并重试过 {rds} 轮，结果没有变化。这个版本的 pnpm 的批准方式可能与启动器写入的 allowBuilds 不一致。{}", fail())));
                }
                rds += 1;
                let fresh: Vec<_> = ignored_build_packages(&run.1)
                    .into_iter()
                    .filter(|n| !appr.contains(n))
                    .collect();
                if fresh.is_empty() {
                    self.0
                        .log("pnpm 拦截了构建脚本，正在批准 allowBuilds 后重试…")
                        .await;
                } else {
                    tlog!(self.0, "pnpm 拒绝运行 {} 个依赖的构建脚本（{}），已按它报出的包名写进 allowBuilds，正在重试…", fresh.len(), fresh.join("、"));
                    appr.extend(fresh);
                }
                continue;
            }
            if att >= 3 {
                return Err(StepErr::Confirmed(fail()));
            }
            self.0.check().await?;
            tlog!(self.0, "安装失败，正在重试（第 {att} 次重试）…");
            tokio::time::sleep(Duration::from_secs(3)).await;
            att += 1;
        }
        self.ensure_pending(PnpmStep::NpmInstall).await?;
        self.0.check().await?;
        let args = [
            "exec".into(),
            "node".into(),
            "--input-type=commonjs".into(),
            "-e".into(),
            include_str!("cua-animator.cjs").into(),
            ver.into(),
        ];
        let result = self.run_pnpm("animator", &args, PnpmStep::Animator).await?;
        if result.5 {
            return Err(StepErr::Cancelled);
        }
        if result.0 != Some(0) {
            self.0.log("可选的电脑操作动画构建失败，继续安装 DSH").await;
        }
        self.0.check().await
    }
    async fn clone_src(self, ver: &str) -> SRes<()> {
        let (tag, url) = (
            format!("dsh-v{ver}"),
            format!("https://github.com/{}.git", crate::commands::DSH_REPO),
        );
        let w = if self.rem() { "那台机器上" } else { "" };
        tlog!(
            self.0,
            "该版本仅发布在 GitHub，正在{w}克隆 {tag} 源码（浅克隆）…"
        );
        let ds = pstr(&self.2.dir);
        let args: Vec<String> = ["clone", "--depth", "1", "--branch", &tag, &url, &ds]
            .map(String::from)
            .into();
        match self.1 {
            Backend::Local(_) => {
                let mut cmd = Command::new("git");
                cmd.args(&args)
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("CI", "true");
                let r = self.0.run_local(cmd, "git clone").await;
                match (r.5, r.0, r.2) {
                    (true, _, _) => Err(StepErr::Cancelled),
                    (_, Some(0), _) => Ok(()),
                    (_, _, Some(d)) => Err(StepErr::Confirmed(d)),
                    _ => {
                        let e = r.3.unwrap_or_default();
                        let miss =
                            e.contains("程序") || e.contains("program") || e.contains("not found");
                        Err(StepErr::Confirmed(if miss {
                            format!("源码构建需要安装 Git：{e}")
                        } else {
                            e
                        }))
                    }
                }
            }
            Backend::Remote(tgt, _) => {
                let raw = remote_argv(
                    self.2,
                    &[("GIT_TERMINAL_PROMPT", "0"), ("CI", "true")],
                    "git",
                    &args,
                );
                let r = self
                    .run_remote(
                        tgt,
                        "clone",
                        remote::measured_argv(&raw, &pstr(&self.2.versions_dir)),
                        "git clone",
                    )
                    .await?;
                match (r.5, r.0) {
                    (true, _) => Err(StepErr::Cancelled),
                    (_, Some(0)) => Ok(()),
                    _ => Err(StepErr::Confirmed(remote_fail_msg(&r.1, r.0, &r.4))),
                }
            }
        }
    }
    async fn build_src(self, ver: &str) -> SRes<()> {
        self.0
            .log("安装依赖（pnpm install --frozen-lockfile），首次可能需要几分钟…")
            .await;
        let mut deps = vec!["install".into(), "--frozen-lockfile".into()];
        deps.extend(pnpm_store_flags_with(
            &self.2.store_dir,
            "http",
            self.2.registry.as_deref(),
        ));
        let r1 = self
            .run_pnpm("deps", &deps, PnpmStep::SourceInstall)
            .await?;
        self.check_pnpm(&r1, PnpmStep::SourceInstall)?;
        self.ensure_pending(PnpmStep::SourceInstall).await?;
        self.0.log("构建（pnpm run build）…").await;
        let r2 = self
            .run_pnpm(
                "build",
                &["run".into(), "build".into()],
                PnpmStep::SourceBuild,
            )
            .await?;
        self.check_pnpm(&r2, PnpmStep::SourceBuild)?;
        if let Backend::Remote(tgt, _) = self.1 {
            let inst = self
                .0
                 .1
                .rem(tgt)
                .installed_versions(&pstr(&self.2.versions_dir), &[])
                .await
                .map_err(|e| StepErr::Unconfirmed(e.to_string()))?;
            if !inst.versions.iter().any(|v| v.name == ver && v.bin_ready) {
                return Err(StepErr::Unconfirmed(format!("构建完成后未能确认 CLI 入口 {}/apps/cli/lib/bin.js，请查看任务日志中的构建输出", self.2.dir.display())));
            }
        }
        Ok(())
    }
    async fn ensure_pending(self, st: PnpmStep) -> SRes<()> {
        let pend = self.pending_builds(st).await?;
        if pend.is_empty() {
            return Ok(());
        }
        let shown = pend.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        let w = if self.rem() {
            "在那台机器上运行"
        } else {
            "运行"
        };
        tlog!(
            self.0,
            "检测到 {} 个依赖的构建脚本未执行（{shown}…），{w} pnpm rebuild 补建…",
            pend.len()
        );
        let r = self
            .run_pnpm("rebuild", &["rebuild".into()], PnpmStep::Rebuild)
            .await?;
        self.check_pnpm(&r, PnpmStep::Rebuild)?;
        let still = self.pending_builds(PnpmStep::Rebuild).await?;
        if !still.is_empty() {
            let s = still.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            return Err(StepErr::Confirmed(format!(
                "pnpm rebuild 后仍有 {} 个依赖未完成构建: {s}",
                still.len()
            )));
        }
        self.0.log("依赖构建脚本补建完成").await;
        Ok(())
    }
    async fn pending_builds(self, st: PnpmStep) -> SRes<Vec<String>> {
        let (px, path) = (
            if self.rem() { "远端" } else { "" },
            self.2.dir.join(BUILD_MANIFEST_PATH),
        );
        let lbl = format!("{px}依赖构建清单 {}", path.display());
        if let Some(raw) = self.read_opt(&path, &lbl).await? {
            return parse_pending_builds(&raw)
                .map_err(|e| StepErr::Confirmed(format!("解析{lbl} 失败：{e}")));
        }
        let miss = format!("{} 后缺少{lbl}", st.label());
        if st != PnpmStep::SourceInstall {
            return Err(StepErr::Confirmed(miss));
        }
        let lock = self.2.dir.join("pnpm-lock.yaml");
        let lb = self
            .read_opt(&lock, &format!("{px}源码锁文件 {}", lock.display()))
            .await
            .map_err(|e| match e {
                StepErr::Unconfirmed(m) => StepErr::Unconfirmed(format!("{miss}。{m}")),
                StepErr::Confirmed(m) => StepErr::Confirmed(format!("{miss}。{m}")),
                o => o,
            })?;
        self.0
            .log(
                &explain_source_manifest_absence(&miss, &lock, lb.as_deref())
                    .map_err(StepErr::Confirmed)?,
            )
            .await;
        Ok(vec![])
    }
    async fn read_opt(self, path: &Path, lbl: &str) -> SRes<Option<Vec<u8>>> {
        match self.1 {
            Backend::Local(_) => read_local_file_optional(path)
                .map_err(|e| StepErr::Confirmed(format!("读取{lbl} 失败：{e}"))),
            Backend::Remote(tgt, _) => self
                .0
                 .1
                .rem(tgt)
                .read_file_optional(&pstr(path))
                .await
                .map_err(|e| StepErr::Unconfirmed(format!("读取{lbl} 失败：{e}"))),
        }
    }
    async fn allow_build_scripts(self, approve: &[String]) -> SRes<()> {
        match self.1 {
            Backend::Local(_) => crate::plugins::ensure_build_scripts_allowed(&self.2.dir, approve)
                .map_err(StepErr::Confirmed),
            Backend::Remote(tgt, _) => {
                let (p, r) = (
                    pstr(&self.2.dir.join("pnpm-workspace.yaml")),
                    self.0 .1.rem(tgt),
                );
                let bytes = r.read_file_optional(&p).await.map_err(|e| {
                    StepErr::Unconfirmed(format!("读取远端安装工作区配置 {p} 失败：{e}"))
                })?;
                let raw =
                    std::str::from_utf8(bytes.as_deref().unwrap_or_default()).map_err(|e| {
                        StepErr::Unconfirmed(format!("远端安装工作区配置 {p} 无法解码：{e}"))
                    })?;
                let Some(doc) = crate::plugins::build_scripts_manifest(raw, approve) else {
                    return Ok(());
                };
                let sc =
                    remote::replace_install_workspace_script(&p, bytes.as_deref(), doc.as_bytes());
                let rep = self
                    .2
                    .claim(self.0 .2)
                    .run_owned(r, sc)
                    .await
                    .and_then(|o| remote::decode_file_replacement(&o))
                    .map_err(|e| {
                        StepErr::Unconfirmed(format!("没能确认是否写入远端安装工作区配置 {p}：{e}"))
                    })?;
                if !rep {
                    return Err(StepErr::Unconfirmed(format!(
                        "远端安装工作区配置 {p} 已更改，请重试"
                    )));
                }
                Ok(())
            }
        }
    }
    async fn run_pnpm(self, sid: &str, args: &[String], st: PnpmStep) -> SRes<StepResult> {
        match self.1 {
            Backend::Local(pnpm) => {
                let mut cmd = Command::new(pnpm);
                cmd.args(args).env("CI", "true");
                if st != PnpmStep::NpmInstall {
                    cmd.current_dir(&self.2.dir);
                }
                if st.net() {
                    apply_pnpm_network_env(&mut cmd);
                }
                Ok(self.0.run_local(cmd, st.label()).await)
            }
            Backend::Remote(tgt, pnpm) => {
                let mut env = pnpm_network_env().to_vec();
                env.push(("CI", "true"));
                let raw = remote_argv(self.2, &env, &pstr(pnpm), args);
                self.run_remote(
                    tgt,
                    sid,
                    remote::measured_argv(&raw, &pstr(&self.2.dir)),
                    st.label(),
                )
                .await
            }
        }
    }
    fn check_pnpm(self, r: &StepResult, st: PnpmStep) -> SRes<()> {
        match (r.5, r.0) {
            (true, _) => Err(StepErr::Cancelled),
            (_, Some(0)) => Ok(()),
            _ => Err(self
                .pnpm_recovery(r, st)
                .unwrap_or_else(|| StepErr::Confirmed(step_fail_msg(r, self.rem())))),
        }
    }
    fn pnpm_recovery(self, r: &StepResult, st: PnpmStep) -> Option<StepErr> {
        let (lay, rem) = (self.2, self.rem());
        let mdir = st.net().then(|| lay.dir.join("node_modules"));
        match pnpm_failure_evidence(&r.1, r.0, mdir.as_deref())? {
            PnpmEv::Rebuild(ev) => {
                let tail = if rem {
                    format!("。远端日志：{}", r.4)
                } else {
                    String::new()
                };
                Some(StepErr::RebuildVersion(format!(
                    "pnpm 报告版本目录中的依赖链接位置不匹配：{}{tail}",
                    shorten_line(ev)
                )))
            }
            PnpmEv::Store(ev) => {
                let lp = if rem {
                    r.4.clone()
                } else {
                    pstr(&lay.data_dir.join("logs/latest.log"))
                };
                let diag = if rem {
                    remote_exit_diag(&r.1, r.0, &lp)
                } else {
                    r.2.clone()
                };
                let hint = format!("pnpm 报告包完整性异常（{}）。共享 pnpm 缓存 {} 已保留，请根据日志手动核查涉及的包、registry 和缓存记录。日志：{lp}", shorten_line(ev), lay.store_dir.display());
                Some(StepErr::Confirmed(
                    diag.map_or(hint.clone(), |d| format!("{d}。{hint}")),
                ))
            }
        }
    }
    async fn run_remote(
        self,
        tgt: &RemoteHost,
        sid: &str,
        argv: Vec<String>,
        what: &str,
    ) -> SRes<StepResult> {
        let (ctx, lay) = (self.0, self.2);
        ctx.check().await?;
        let lp = pstr(
            &lay.data_dir
                .join("logs")
                .join(format!("install-{}-{sid}.log", ctx.2)),
        );
        tlog!(ctx, "正在远端执行 {what}…");
        let pid = ctx
            .1
            .tr()
            .spawn_detached(
                tgt,
                &lay.claim(ctx.2).owned_argv(&argv),
                &lp,
                &lay.path_dirs,
            )
            .await
            .map_err(|e| {
                StepErr::Unconfirmed(format!(
                    "没能确认 {what} 是否已在远端启动：{e}。远端日志：{lp}"
                ))
            })?;
        let run = RemoteRun {
            host: tgt.clone(),
            pid,
        };
        if let Some(t) = ctx.1.tasks().await.get_mut(ctx.2) {
            t.remote = Some(run.clone());
        }
        let res = follow_remote(ctx, &run, &lp, what).await;
        if let Some(t) = ctx.1.tasks().await.get_mut(ctx.2) {
            t.remote = None;
        }
        let (code, can, out) = res?;
        Ok(StepResult(code, out, None, None, lp, can))
    }
}
async fn follow_remote<R: Runtime>(
    ctx: TCtx<'_, R>,
    run: &RemoteRun,
    lp: &str,
    what: &str,
) -> SRes<(Option<i32>, bool, Vec<String>)> {
    let (mut off, mut pend, mut disc, mut out, mut tos, mut drain) =
        (0u64, vec![], false, vec![], 0u32, false);
    let r = ctx.1.rem(&run.host);
    loop {
        let page = match r.read_install_log_page(lp, off, run.pid, if drain { 0 } else { 10 }).await {
            Ok(p) => p,
            Err(e) if e.kind == HostErrorKind::Timeout && tos < 2 => {
                tos += 1;
                tlog!(ctx, "{what} 读取日志超时（{e}），正在重新读取…");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(e) => return Err(StepErr::Unconfirmed(format!("{what} 读取远端日志失败：{e}。读不到日志不等于命令失败：那台机器上它可能还在跑。远端日志：{lp}"))),
        };
        off = page.offset;
        let last = drain && page.bytes.len() < MAX_TAIL_BYTES;
        pend.extend_from_slice(&page.bytes);
        if last && !pend.ends_with(b"\n") {
            pend.push(b'\n');
        }
        let mut status = None;
        for (line, cut) in take_byte_lines(&mut pend, &mut disc, false) {
            if let Some(c) = (!cut).then(|| exit_status_of(&line)).flatten() {
                status = Some(c);
            } else if !line.trim().is_empty() {
                ctx.log(&line).await;
                collect_line(&mut out, line);
            }
        }
        if let Some(c) = status {
            return Ok((Some(c), false, out));
        }
        if last {
            return Ok((None, false, out));
        }
        drain |= !page.alive;
        if !ctx.running().await {
            if !drain {
                stop_remote_run(ctx.1, run).await.map_err(|e| {
                    StepErr::Unconfirmed(format!(
                        "任务 {} 取消后，没能确认那台机器上的安装进程已停止：{e}",
                        ctx.2
                    ))
                })?;
            }
            return Ok((None, true, out));
        }
    }
}
fn latest_instance<'a>(cfg: &'a Config, hid: &str) -> Option<&'a DshInstance> {
    cfg.instances
        .iter()
        .filter(|i| {
            i.host_id == hid
                && cfg
                    .homes
                    .iter()
                    .any(|h| h.id == i.home_id && h.host_id == hid)
        })
        .filter_map(|i| {
            let v = &cfg
                .versions
                .iter()
                .find(|v| v.id == i.version_id && v.host_id == hid)?
                .version;
            Some((semver::Version::parse(v).ok(), i))
        })
        .max_by(|(a, _), (b, _)| match (a, b) {
            (Some(a), Some(b)) => a.cmp_precedence(b),
            _ => a.cmp(b),
        })
        .map(|(_, i)| i)
}
async fn commit_instance(
    s: &AppState,
    tid: &str,
    name: &str,
    host: &Host,
    ver: &DshVersion,
    was_reg: bool,
    home: Option<DshHome>,
) -> Res<Option<String>> {
    let _lc = crate::process::lock_lifecycle(s).await?;
    let mut tasks = s.tasks().await;
    let task = tasks
        .get_mut(tid)
        .filter(|t| t.state == TaskState::Running)
        .ok_or("任务已取消")?;
    let mut cfg = s.cfg();
    ensure!(
        resolve_host(&cfg, Some(&host.id))?.same_connection_settings(host),
        "安装期间主机连接设置已更改，请重试"
    );
    let prev = latest_instance(&cfg, &host.id).cloned();
    if prev.is_none() && home.is_none() {
        return Ok(None);
    }
    let id = commit(&s.config_path, &mut cfg, |c| {
        ensure!(!c.has_inst_name(&host.id, name, ""), "同名实例已存在");
        let home_id = match &prev {
            Some(i) => i.home_id.clone(),
            None => {
                let h = home.ok_or("缺少专属数据目录")?;
                match c
                    .homes
                    .iter()
                    .find(|x| x.host_id == host.id && host.paths_equal(&x.path, &h.path))
                {
                    Some(ex) => ex.id.clone(),
                    None => {
                        let id = h.id.clone();
                        c.homes.push(h);
                        id
                    }
                }
            }
        };
        if let Some(cur) = c
            .versions
            .iter()
            .find(|v| v.host_id == host.id && v.version == ver.version)
        {
            ensure!(
                cur.id == ver.id && host.paths_equal(&cur.dir, &ver.dir),
                "安装期间版本记录已更改，请重试"
            );
        } else if was_reg {
            bail!("安装期间版本已被移除，请重试");
        } else {
            c.versions.push(ver.clone());
        }
        let id = new_id("i");
        let (dp, lp, pt) = prev.map_or((None, None, None), |i| {
            (i.default_profile, i.last_profile, i.port)
        });
        c.instances.push(DshInstance {
            id: id.clone(),
            name: name.into(),
            version_id: ver.id.clone(),
            home_id,
            host_id: ver.host_id.clone(),
            env_overrides: Default::default(),
            default_profile: dp,
            last_profile: lp,
            port: pt,
            launch_address_mode: crate::launch_address::LaunchAddressSelection::default_for(
                host.builtin,
            )
            .storage()
            .0,
            launch_address_value: None,
        });
        Ok(id)
    })?;
    task.instance_id = Some(id.clone());
    Ok(Some(id))
}
fn copy_web_template(home: &Path, web: &Path, tpl: &Path) -> Res<()> {
    let stage = home.join(new_id(".profile-template"));
    let res = crate::commands::copy_dir_filtered(web, &stage, false).and_then(|()| {
        crate::profile::scrub_profile_port_pin(&stage);
        fs::rename(&stage, tpl)
    });
    if res.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    res.map_err(err("复制 __temp__ profile 失败"))
}
fn prepare_local_dir(lay: &InstallLayout) -> Res<bool> {
    fs::create_dir_all(&lay.versions_dir).map_err(err("创建版本目录失败"))?;
    match fs::create_dir(&lay.dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists && lay.dir.is_dir() => Ok(false),
        Err(e) => bail!("创建版本目录失败: {e}"),
    }
}
fn step_fail_msg(r: &StepResult, rem: bool) -> String {
    if rem {
        remote_fail_msg(&r.1, r.0, &r.4)
    } else {
        r.2.clone().or_else(|| r.3.clone()).unwrap_or_default()
    }
}
fn remote_argv(
    lay: &InstallLayout,
    env: &[(&str, &str)],
    prog: &str,
    args: &[String],
) -> Vec<String> {
    let mut out = vec!["/usr/bin/env".into()];
    out.extend(lay.extra_env.iter().map(|(k, v)| format!("{k}={v}")));
    out.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
    out.push(prog.into());
    out.extend(args.iter().cloned());
    out
}
fn take_byte_lines(pend: &mut Vec<u8>, disc: &mut bool, flush: bool) -> Vec<(String, bool)> {
    let (mut items, mut used) = (vec![], 0);
    for span in pend.split_inclusive(|b| *b == b'\n') {
        let whole = span.strip_suffix(b"\n");
        if *disc {
            *disc = whole.is_none();
            used += span.len();
            continue;
        }
        let b = whole.unwrap_or(span);
        let cut = b.len() > MAX_LOG_LINE_BYTES;
        if whole.is_none() && !cut && !flush {
            break;
        }
        used += span.len();
        let line = if cut {
            cut_line_prefix(b)
        } else {
            String::from_utf8_lossy(b).trim_end_matches('\r').into()
        };
        items.push((line, cut));
        if cut {
            *disc = whole.is_none();
            items.push((
                format!("输出有一行超过 {MAX_LOG_LINE_BYTES} 字节，已截断"),
                true,
            ));
        }
    }
    pend.drain(..used);
    items
}
async fn stop_remote_run(s: &AppState, run: &RemoteRun) -> Res<()> {
    let pid = run.pid;
    s.tr()
        .stop_group(&run.host, pid)
        .await
        .map_err(|e| format!("没能停掉那台机器上的安装进程（pid {pid}）：{e}"))?;
    let dl = tokio::time::Instant::now() + Duration::from_secs(10);
    while s
        .rem(&run.host)
        .alive(pid)
        .await
        .map_err(|e| format!("没能确认那台机器上的安装进程是否已停止（pid {pid}）：{e}"))?
    {
        ensure!(tokio::time::Instant::now() < dl, "那台机器上的安装进程（pid {pid}）在 10 秒内没有退出，它可能还在跑；请稍后重试，或到那台机器上处理");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}
async fn stream_pipe<R: Runtime, P: tokio::io::AsyncRead + Unpin>(
    app: AppHandle<R>,
    tid: String,
    pipe: P,
    col: Arc<Mutex<Vec<String>>>,
) {
    let st = app.state::<AppState>();
    let (mut r, mut pend, mut disc) = (BufReader::new(pipe), Vec::<u8>::new(), false);
    loop {
        let eof = match r.fill_buf().await {
            Ok(b) if !b.is_empty() => {
                let n = b.len();
                pend.extend_from_slice(b);
                r.consume(n);
                false
            }
            _ => true,
        };
        for (line, _) in take_byte_lines(&mut pend, &mut disc, eof) {
            let l = line.trim_end_matches(['\r', '\n']).to_string();
            if l.is_empty() {
                continue;
            }
            if let Some(t) = st
                .tasks()
                .await
                .get_mut(&tid)
                .filter(|t| t.state == TaskState::Running)
            {
                push_log_locked(t, &l);
                t.percent = (t.percent + 1).min(90);
                emit_log(&app, &tid, t.logs.last().unwrap());
                if t.logs.len() % 20 == 0 {
                    emit_progress(&app, &tid, TaskState::Running, t.percent, None, None);
                }
            }
            collect_line(&mut *col.lock().await, l);
        }
        if eof {
            break;
        }
    }
}
async fn save_local_diag(dir: &Path, tid: &str, fail: &str, out: &[String]) -> String {
    crate::log_warn!("安装任务 {tid}：{fail}");
    let (ld, path) = (
        dir.join("logs"),
        dir.join("logs").join(format!("install-{tid}.log")),
    );
    let saved = async {
        tokio::fs::create_dir_all(&ld).await?;
        let mut opts = tokio::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = tokio::io::BufWriter::new(opts.open(&path).await?);
        f.write_all(fail.as_bytes()).await?;
        for l in out {
            f.write_all(b"\n").await?;
            f.write_all(redact_urls(l).as_bytes()).await?;
        }
        f.write_all(b"\n\n").await?;
        f.flush().await
    }
    .await;
    let d = path.display();
    match saved {
        Ok(()) => format!("{fail}。本机日志：{d}"),
        Err(e) => format!("{fail}。无法写入本机安装日志（{d}）：{e}。请查看任务日志。"),
    }
}
async fn verify_local_install(dir: &Path) -> Res<()> {
    for i in 0..6 {
        if crate::launch::version_bin_ready(dir) {
            return Ok(());
        }
        if i < 5 {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
    bail!(
        "安装后未找到可用的 CLI 入口 {}，请查看任务日志",
        crate::launch::version_bin(dir).display()
    )
}
async fn github_tag_exists(ver: &str) -> Res<bool> {
    let url = crate::native::github_api_url(&format!(
        "/repos/{}/git/ref/tags/dsh-v{ver}",
        crate::commands::DSH_REPO
    ));
    match crate::native::fetch_json(&url, 256 * 1024).await {
        Ok(_) => Ok(true),
        Err(e) if e.contains("HTTP 404") => Ok(false),
        Err(e) if e.contains("HTTP 403") || e.contains("HTTP 429") => {
            bail!("GitHub API 请求被限流，无法确认版本 {ver} 是否存在；请稍后重试{e}")
        }
        Err(e) => Err(e),
    }
}
static OUT_OF_MEMORY: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?i)^(?:(?:Error:\s+)?(?:(?:ERR_PNPM_ENOMEM|\[ERR_PNPM_ENOMEM\])(?:\s|$)|ENOMEM(?::\s|$)|spawn\s+.+\s+ENOMEM(?::\s|$)|(?:out of memory|cannot allocate memory|memory allocation(?: of [0-9]+ bytes)? failed)[.!]?$)|(?:code[:=]|npm (?:ERR!|error) code)\s+['"]?ENOMEM(?:['"]?[\s,}]|$)|FATAL ERROR:\s+(?:(?:[^\r\n]+ )?Allocation failed - |(?:Reached heap limit|Ineffective mark-compacts near heap limit) )?(?:JavaScript heap|process) out of memory\b|(?:kernel:\s+|\[[0-9. ]+\]\s+)?(?:oom-kill:constraint=|(?:Memory cgroup )?Out of memory: Killed process [0-9]+|[A-Za-z0-9_./-]+ invoked oom-killer:)|(?:[^:]+: )?(?:fork: |virtual memory exhausted: )?Cannot allocate memory$|what\(\):\s+std::bad_alloc\b)"#).unwrap()
});
static KILLED_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)^(?:Killed(?:: 9)?$|.+: line [0-9]+:[ \t]+[0-9]+[ \t]+Killed(?:[ \t]|$))",
    )
    .unwrap()
});
pub(crate) fn error_tail(out: &[String], keys: &[&str], n: usize, from_hit: bool) -> String {
    let hit = |l: &String| {
        let s = l.to_lowercase();
        keys.iter().any(|w| s.contains(w))
    };
    let mut pick: Vec<&str> = if from_hit {
        match out.iter().rposition(hit) {
            Some(i) => {
                return out[i..]
                    .iter()
                    .map(String::as_str)
                    .filter(|l| !l.trim().is_empty())
                    .take(n)
                    .collect::<Vec<_>>()
                    .join(" | ")
            }
            None => out
                .iter()
                .rev()
                .map(String::as_str)
                .filter(|l| !l.trim().is_empty())
                .take(n)
                .collect(),
        }
    } else {
        let errs: Vec<&str> = out.iter().filter(|l| hit(l)).map(String::as_str).collect();
        let it = if errs.is_empty() {
            out.iter().map(String::as_str).collect()
        } else {
            errs
        };
        it.into_iter().rev().take(n).collect()
    };
    pick.reverse();
    pick.join(" | ")
}
fn memory_diag(logs: &[String]) -> Option<String> {
    logs.iter().rev().find_map(|l| {
        let l = l.trim();
        if !OUT_OF_MEMORY.is_match(l) {
            return None;
        }
        let l = redact_urls(l);
        let st = l[..OUT_OF_MEMORY.find(&l)?.end()]
            .char_indices()
            .rev()
            .nth(159)
            .map_or(0, |(i, _)| i);
        Some(if st == 0 {
            shorten_line(&l)
        } else {
            format!("…{}", shorten_line(&l[st..]))
        })
    })
}
fn killed_diag(logs: &[String]) -> Option<&str> {
    logs.iter()
        .rev()
        .map(|l| l.trim())
        .find(|l| KILLED_RE.is_match(l))
}
fn ordinary_exit(code: Option<i32>) -> bool {
    matches!(code, Some(1..=127))
}
fn exit_diag(logs: &[String], code: Option<i32>, st: &str) -> Option<String> {
    if let Some(ev) = memory_diag(logs) {
        return Some(format!("内存不够（{ev}；{st}）"));
    }
    let k = killed_diag(logs);
    if ordinary_exit(code) && k.is_none() {
        return None;
    }
    let ev = k.map_or_else(|| last_lines(logs, 3), shorten_line);
    Some(if ev.is_empty() {
        format!("原因待确认（{st}）")
    } else {
        format!("原因待确认（{st}；{ev}）")
    })
}
fn remote_exit_diag(logs: &[String], code: Option<i32>, lp: &str) -> Option<String> {
    let st = code.map_or_else(|| "未记录退出码".into(), |c| format!("退出码 {c}"));
    exit_diag(logs, code, &st).map(|r| format!("安装命令失败：{r}。远端日志：{lp}"))
}
fn remote_fail_msg(logs: &[String], code: Option<i32>, lp: &str) -> String {
    let st = code.map_or_else(|| "未记录退出码".into(), |c| format!("退出码 {c}"));
    let loc = format!("远端日志：{lp}");
    if memory_diag(logs).is_some() || killed_diag(logs).is_some() {
        if let Some(m) = remote_exit_diag(logs, code, lp) {
            return m;
        }
    }
    let find_ev = |pred: fn(&str) -> bool| {
        logs.iter()
            .rev()
            .find(|l| pred(&l.to_ascii_lowercase()))
            .map(|l| shorten_line(&redact_urls(l.trim())))
    };
    if let Some(c) = find_ev(|l| NET_WORDS.split('|').any(|w| l.contains(w))) {
        return format!("pnpm install 失败：远程主机连不上 registry（{c}），{st}。请在远程主机上运行 npm ping，或在主机记录里填写可访问的 registry。{loc}");
    }
    if let Some(c) = find_ev(|l| {
        l.contains("exited with exit status")
            || ((l.contains("postinstall") || l.contains("preinstall"))
                && (l.contains("failed") || l.contains("error")))
    }) {
        return format!("pnpm install 失败：依赖的构建脚本执行失败（{c}），{st}。请检查远程主机的 node 和编译工具链。{loc}");
    }
    remote_exit_diag(logs, code, lp)
        .unwrap_or_else(|| format!("pnpm install 失败（{st}）{}。{loc}", last_lines(logs, 3)))
}
fn last_lines(log: &[String], n: usize) -> String {
    let mut ls: Vec<_> = log
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .rev()
        .take(n)
        .map(|l| shorten_line(&redact_urls(l)))
        .collect();
    ls.reverse();
    ls.join(" | ")
}
fn shorten_line(l: &str) -> String {
    if l.chars().count() <= 160 {
        l.into()
    } else {
        l.chars().take(160).collect::<String>() + "…"
    }
}
fn mentions_ignored_builds(logs: &[String]) -> bool {
    logs.iter()
        .any(|l| l.contains("ERR_PNPM_IGNORED_BUILDS") || l.contains("Ignored build scripts"))
}
fn ignored_build_packages(logs: &[String]) -> Vec<String> {
    const M: &str = "Ignored build scripts:";
    let Some(at) = logs.iter().position(|l| l.contains(M)) else {
        return vec![];
    };
    let mut list = logs[at][logs[at].find(M).unwrap() + M.len()..]
        .trim()
        .to_string();
    for l in &logs[at + 1..] {
        if !list.ends_with(',') {
            break;
        }
        list.push(' ');
        list.push_str(l.trim());
    }
    list.split(',')
        .filter_map(|e| {
            let e = e.trim();
            (!e.is_empty()).then(|| match e.rfind('@') {
                Some(i) if i > 0 => e[..i].into(),
                _ => e.into(),
            })
        })
        .collect()
}
enum PnpmEv<'a> {
    Rebuild(&'a str),
    Store(&'a str),
}
fn pnpm_failure_evidence<'a>(
    logs: &'a [String],
    code: Option<i32>,
    mdir: Option<&Path>,
) -> Option<PnpmEv<'a>> {
    let mut mm = None;
    let mut it = logs
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .peekable();
    while let Some(raw) = it.next() {
        let p = raw.strip_prefix("Error:").map_or(raw, str::trim_start);
        let tok = p.split_whitespace().next().map(|w| {
            w.strip_prefix('[')
                .and_then(|w| w.strip_suffix(']'))
                .unwrap_or_else(|| w.trim_end_matches(':'))
        });
        match tok {
            Some("ERR_PNPM_TARBALL_INTEGRITY" | "ERR_PNPM_UNEXPECTED_PKG_CONTENT_IN_STORE") => {
                return Some(PnpmEv::Store(raw))
            }
            Some("ERR_PNPM_UNEXPECTED_STORE") if mdir.is_some() => {
                let rep = it.peek().and_then(|l| {
                    let (p, st) = l
                        .strip_prefix("The dependencies at \"")?
                        .split_once("\" are currently linked from the store at \"")?;
                    (!st.strip_suffix("\".")?.is_empty()).then(|| Path::new(p))
                });
                if rep == mdir {
                    mm = Some(PnpmEv::Rebuild(raw));
                }
            }
            _ => {}
        }
    }
    mm.filter(|_| ordinary_exit(code) && killed_diag(logs).is_none() && memory_diag(logs).is_none())
}
fn read_local_file_optional(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match fs::metadata(path) {
        Ok(m) if m.is_file() => fs::read(path).map(Some),
        Ok(_) => Err(Error::new(ErrorKind::InvalidData, "该路径不是普通文件")),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            for a in path.ancestors() {
                match fs::symlink_metadata(a) {
                    Ok(m) if m.is_symlink() => {
                        fs::metadata(a)?;
                    }
                    Ok(_) => break,
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
fn parse_pending_builds(raw: &[u8]) -> Res<Vec<String>> {
    let serde_yaml::Value::Mapping(mut m) = serde_json::from_slice(raw)
        .or_else(|_| serde_yaml::from_slice(raw))
        .map_err(ser)?
    else {
        bail!("清单必须是键值映射")
    };
    ensure!(
        m.get("layoutVersion").and_then(serde_yaml::Value::as_u64) == Some(5),
        "清单 layoutVersion 必须为整数 5"
    );
    serde_yaml::from_value(m.remove("pendingBuilds").ok_or("清单缺少 pendingBuilds")?).map_err(ser)
}
fn explain_source_manifest_absence(miss: &str, lock: &Path, bytes: Option<&[u8]>) -> Res<String> {
    let p = lock.display();
    let bytes = bytes.ok_or_else(|| format!("{miss}。找不到源码锁文件 {p}，无法确认缺失原因"))?;
    let doc: serde_yaml::Mapping = serde_yaml::from_slice(bytes)
        .map_err(|e| format!("{miss}。解析源码锁文件 {p} 失败：{e}"))?;
    let ok = doc
        .get("lockfileVersion")
        .is_some_and(|v| v.is_string() || v.is_number())
        && doc
            .get("importers")
            .and_then(|v| v.as_mapping())
            .is_some_and(|m| !m.is_empty())
        && ["packages", "snapshots"].into_iter().all(|k| {
            doc.get(k)
                .is_none_or(|v| v.as_mapping().is_some_and(|m| m.is_empty()))
        });
    ensure!(
        ok,
        "{miss}。源码锁文件 {p} 无法证明没有外部依赖，无法确认缺失原因"
    );
    Ok(format!(
        "{miss}。源码锁文件 {p} 没有外部依赖可补建，继续构建源码"
    ))
}
fn cut_line_prefix(pend: &[u8]) -> String {
    if pend.windows(3).any(|p| p == b"://") {
        return "[含 URL 的超长行已省略]".into();
    }
    let mut end = CUT_LINE_PREFIX_BYTES.min(pend.len());
    while end > 0 && std::str::from_utf8(&pend[..end]).is_err() {
        end -= 1;
    }
    String::from_utf8_lossy(&pend[..end]).into_owned()
}
fn collect_line(lines: &mut Vec<String>, line: String) {
    let rank = |s: &String| {
        if memory_diag(std::slice::from_ref(s)).is_some() {
            2
        } else if killed_diag(std::slice::from_ref(s)).is_some() {
            1
        } else {
            0
        }
    };
    if lines.len() >= MAX_LOG_LINES {
        let f = rank(&lines[0]);
        lines.remove(if f > 0 && f > rank(&lines[1]) { 1 } else { 0 });
    }
    lines.push(line);
}
pub(crate) fn push_log_locked(t: &mut TaskInfo, line: &str) {
    if t.logs.len() >= MAX_LOG_LINES {
        t.logs.remove(0);
    }
    let l = redact_urls(line);
    let mut end = l.len().min(MAX_LOG_LINE_BYTES);
    while !l.is_char_boundary(end) {
        end -= 1;
    }
    t.logs.push(l[..end].into());
}
pub(crate) async fn push_task_log<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    tid: &str,
    line: &str,
) {
    if let Some(t) = state
        .tasks()
        .await
        .get_mut(tid)
        .filter(|t| t.state == TaskState::Running)
    {
        push_log_locked(t, line);
        emit_log(app, tid, t.logs.last().unwrap());
    }
}
pub(crate) async fn finish_task<R: Runtime, T>(
    app: &AppHandle<R>,
    state: &State<'_, AppState>,
    tid: &str,
    result: Res<T>,
    on_done: impl FnOnce(&mut TaskInfo, T),
) {
    let mut tasks = state.tasks().await;
    let term = {
        let Some(t) = tasks.get_mut(tid) else { return };
        (
            t.install_worker_active,
            t.reserved_home_path,
            t.child,
            t.remote,
        ) = (false, None, None, None);
        if t.state == TaskState::Cancelled {
            if let Err(m) = &result {
                if m != "任务已取消" {
                    push_log_locked(t, m);
                    t.message = Some(redact_urls(m).into_owned());
                }
            }
            trim_terminal_log(t);
            prune_finished_tasks(&mut tasks);
            return;
        }
        let term = match result {
            Ok(p) => {
                (t.state, t.percent) = (TaskState::Done, 100);
                on_done(t, p);
                (TaskState::Done, 100, None, t.instance_id.clone())
            }
            Err(m) => {
                let m = redact_urls(&m).into_owned();
                (t.state, t.message) = (TaskState::Error, Some(m.clone()));
                push_log_locked(t, &format!("error: {m}"));
                (TaskState::Error, t.percent, Some(m), None)
            }
        };
        trim_terminal_log(t);
        term
    };
    prune_finished_tasks(&mut tasks);
    drop(tasks);
    emit_progress(app, tid, term.0, term.1, term.2, term.3);
}
fn trim_terminal_log(t: &mut TaskInfo) {
    if t.logs.len() > TERMINAL_LOG_LINES {
        t.logs.drain(..t.logs.len() - TERMINAL_LOG_LINES);
        t.logs.shrink_to_fit();
    }
}
fn prune_finished_tasks(tasks: &mut HashMap<String, TaskInfo>) {
    let mut fin: Vec<_> = tasks
        .values()
        .filter(|t| t.state != TaskState::Running && !t.holds_install_slot())
        .map(|t| (t.created_at, t.id.clone()))
        .collect();
    if fin.len() <= MAX_FINISHED_TASKS {
        return;
    }
    fin.sort_by_key(|(c, _)| *c);
    let n = fin.len() - MAX_FINISHED_TASKS;
    for (_, id) in fin.into_iter().take(n) {
        tasks.remove(&id);
    }
}
pub(crate) fn emit_progress<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    state: TaskState,
    percent: u32,
    message: Option<String>,
    instance_id: Option<String>,
) {
    let _ = app.emit(TASK_PROGRESS_EVENT, serde_json::json!({"id": id, "state": state, "percent": percent, "message": message, "instance_id": instance_id}));
}
fn emit_log<R: Runtime>(app: &AppHandle<R>, id: &str, line: &str) {
    let _ = app.emit(TASK_LOG_EVENT, serde_json::json!({"id": id, "line": line}));
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::testing::{
        environment_stdout, file_stdout, marked, prime_home_answers, remote_tool, FakeAnswer,
        FakeCall, FakeTransport,
    };
    use crate::test_support::{self as ts, TempDir, REMOTE_DATA};

    fn rhost(id: &str) -> Host {
        ts::host(id, "lab", Some(REMOTE_DATA))
    }
    fn rtarget(id: &str) -> RemoteHost {
        RemoteHost {
            id: id.into(),
            target: "lab".into(),
            socket: PathBuf::from("/tmp/lab.sock"),
        }
    }
    fn rstate(id: &str, fake: Arc<FakeTransport>) -> AppState {
        let d = std::env::temp_dir().join(format!("dsh-task-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        ts::state_with(
            d,
            Config {
                hosts: vec![Host::local(), rhost(id)],
                ..Default::default()
            },
            fake,
        )
    }
    fn mk_task(id: &str, hid: &str, ver: &str, home: Option<PathBuf>) -> TaskInfo {
        TaskInfo {
            id: id.into(),
            kind: "install-version".into(),
            label: "t".into(),
            version: ver.into(),
            host_id: hid.into(),
            state: TaskState::Running,
            percent: 0,
            created_at: now_millis(),
            message: None,
            instance_id: None,
            instance_name: Some(ver.into()),
            reserved_home_path: home,
            install_worker_active: true,
            instance_setup: Default::default(),
            logs: vec![],
            child: None,
            remote: None,
        }
    }
    fn ans_tools_and_claim(f: &Arc<FakeTransport>, on_npm: bool, rebuildable: bool) {
        f.answering(FakeAnswer::stdout(environment_stdout(
            remote_tool("/usr/bin/node", "v22.0.0", "system"),
            remote_tool("/usr/bin/pnpm", "10.0.0", "system"),
            &[],
        )))
        .answering(FakeAnswer::stdout(marked(&format!(
            r#"{{"complete":false,"rebuildable":{rebuildable}}}"#
        ))))
        .answering(FakeAnswer::stdout(marked(if on_npm {
            r#"["0.9.9"]"#
        } else {
            r#"[]"#
        })));
    }
    fn ans_round(f: &Arc<FakeTransport>, log: &str) {
        f.answering(FakeAnswer::failed(2, "missing"))
            .answering(FakeAnswer::stdout(marked(r#"{"replaced":true}"#)))
            .answering(FakeAnswer::Pid(900))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"offset":{},"data":"{}","alive":false}}"#,
                log.len(),
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, log.as_bytes())
            ))));
    }
    fn empty_manifest() -> FakeAnswer {
        FakeAnswer::stdout(file_stdout(b"layoutVersion: 5\npendingBuilds: []\n"))
    }
    fn exit_line(code: i32) -> String {
        format!("\n<<<DSH-EXIT>>>{code}<<<DSH-END>>>\n")
    }

    #[test]
    fn validators_pending_builds_and_diagnostics_work() {
        for ok in ["1.2.3", "0.1.3-alpha.2", "0.2.0-rc.8+build.1"] {
            assert!(valid_version_string(ok));
        }
        for bad in [
            "",
            "..",
            "../evil",
            "a/b",
            "a\\b",
            "v1\n",
            "1 ",
            &"1".repeat(65),
        ] {
            assert!(!valid_version_string(bad));
        }
        assert!(
            inside(Path::new("/a/b"), Path::new("/a/b/c"))
                && !inside(Path::new("/a/b"), Path::new("/a/b/../c"))
        );

        let json_raw = serde_json::json!({"hoistedDependencies": { format!("@s/p@1({})", "x".repeat(1000)): {} }, "layoutVersion": 5, "pendingBuilds": ["koffi@3"]}).to_string();
        assert_eq!(
            parse_pending_builds(json_raw.as_bytes()).unwrap(),
            vec!["koffi@3"]
        );
        assert!(
            parse_pending_builds(b"layoutVersion: 5\npendingBuilds: []\n")
                .unwrap()
                .is_empty()
        );
        assert!(parse_pending_builds(b"layoutVersion: 4\npendingBuilds: []\n").is_err());

        let mdir = Path::new("/v/node_modules");
        let mm = vec![
            "ERR_PNPM_UNEXPECTED_STORE  Unexpected store".into(),
            "The dependencies at \"/v/node_modules\" are currently linked from the store at \"/old\".".into(),
        ];
        assert!(matches!(
            pnpm_failure_evidence(&mm, Some(1), Some(mdir)),
            Some(PnpmEv::Rebuild(_))
        ));
        assert!(pnpm_failure_evidence(&mm, Some(137), Some(mdir)).is_none());
        let mut mm_oom = mm.clone();
        mm_oom.push("Killed".into());
        assert!(pnpm_failure_evidence(&mm_oom, Some(1), Some(mdir)).is_none());
        assert!(matches!(
            pnpm_failure_evidence(
                &["ERR_PNPM_TARBALL_INTEGRITY bad".into()],
                Some(1),
                Some(mdir)
            ),
            Some(PnpmEv::Store(_))
        ));

        assert!(memory_diag(&["FATAL ERROR: JavaScript heap out of memory".into()]).is_some());
        assert!(memory_diag(&["ERR_PNPM_FETCH_404 oom-killer".into()]).is_none());
        assert!(
            killed_diag(&["Killed".into()]).is_some() && memory_diag(&["Killed".into()]).is_none()
        );
        assert!(cut_line_prefix(b"https://user:pass@host/long").contains("URL"));
    }

    #[tokio::test]
    async fn task_pruning_truncation_and_cancel_work() {
        let app = tauri::test::mock_app();
        app.manage(rstate("h-pr", FakeTransport::new()));
        let st = app.state::<AppState>();
        for i in 0..25 {
            let mut t = mk_task(&format!("t-{i}"), LOCAL_HOST_ID, "0.1.0", None);
            t.created_at = i;
            for j in 0..80 {
                push_log_locked(&mut t, &format!("line {j}"));
            }
            st.tasks.lock().await.insert(t.id.clone(), t);
            finish_task::<_, ()>(
                app.handle(),
                &st,
                &format!("t-{i}"),
                Err("fail".into()),
                |_, _| {},
            )
            .await;
        }
        assert_eq!(st.tasks.lock().await.len(), MAX_FINISHED_TASKS);
        assert!(st.tasks.lock().await["t-24"].logs.len() <= TERMINAL_LOG_LINES);

        let f = FakeTransport::new()
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::stdout(marked(r#"{"alive":true}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"alive":false}"#)));
        let st2 = rstate("h-can", f.clone());
        let run = RemoteRun {
            host: rtarget("h-can"),
            pid: 4242,
        };
        stop_remote_run(&st2, &run).await.unwrap();
        assert_eq!(f.calls()[0], FakeCall::StopGroup(4242));
        assert!(matches!(&f.calls()[1], FakeCall::Run(sc) if sc.contains("dsh_pid=4242")));

        let mut running = mk_task("t-run", LOCAL_HOST_ID, "0.2.0", None);
        for j in 0..80 {
            push_log_locked(&mut running, &format!("log {j}"));
        }
        let mut finalized = mk_task("t-fin", LOCAL_HOST_ID, "0.2.1", None);
        finalized.instance_id = Some("inst-1".into());
        st.tasks.lock().await.insert("t-run".into(), running);
        st.tasks.lock().await.insert("t-fin".into(), finalized);
        assert!(cancel_task_inner(app.handle(), &st, "missing")
            .await
            .is_err());
        cancel_task_inner(app.handle(), &st, "t-fin").await.unwrap();
        assert_eq!(st.tasks.lock().await["t-fin"].state, TaskState::Running);
        cancel_task_inner(app.handle(), &st, "t-run").await.unwrap();
        let locked = st.tasks.lock().await;
        assert_eq!(locked["t-run"].state, TaskState::Cancelled);
        assert!(locked["t-run"].logs.len() <= TERMINAL_LOG_LINES);
        drop(locked);

        let dir = TempDir::new("web-tpl-symlink");
        let (web, tpl) = (dir.0.join("web"), dir.0.join("__temp__"));
        fs::create_dir_all(&web).unwrap();
        fs::write(web.join("a.txt"), "ok").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/hosts", web.join("link")).unwrap();
        copy_web_template(&dir.0, &web, &tpl).unwrap();
        assert_eq!(fs::read_to_string(tpl.join("a.txt")).unwrap(), "ok");
        assert!(!tpl.join("link").exists());
    }

    #[tokio::test]
    async fn remote_npm_approval_rebuild_and_oom_work() {
        let f = FakeTransport::new();
        ans_tools_and_claim(&f, true, true);
        ans_round(
            &f,
            &format!(
                "ERR_PNPM_IGNORED_BUILDS\nIgnored build scripts: esbuild@0.25.0, sharp@0.33.0\n{}",
                exit_line(1)
            ),
        );
        ans_round(&f, &format!("ok{}", exit_line(0)));
        f.answering(FakeAnswer::stdout(file_stdout(
            b"layoutVersion: 5\npendingBuilds:\n  - koffi@3\n",
        )))
        .answering(FakeAnswer::Pid(901))
        .answering(FakeAnswer::stdout(marked(&format!(
            r#"{{"offset":30,"data":"{}","alive":false}}"#,
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                exit_line(0).as_bytes()
            )
        ))))
        .answering(empty_manifest())
        .answering(FakeAnswer::Pid(902))
        .answering(FakeAnswer::stdout(marked(&format!(
            r#"{{"offset":30,"data":"{}","alive":false}}"#,
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                exit_line(1).as_bytes()
            )
        ))))
        .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)));
        let app = tauri::test::mock_app();
        app.manage(rstate("h-ap", f.clone()));
        let st = app.state::<AppState>();
        let host = rhost("h-ap");
        st.tasks
            .lock()
            .await
            .insert("t1".into(), mk_task("t1", &host.id, "0.9.9", None));
        let v = TCtx(app.handle(), &st, "t1")
            .install_ver(&host, "0.9.9", async |_| Ok(false))
            .await
            .unwrap();
        assert_eq!(v.version, "0.9.9");
        assert!(f
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Run(s) if s.contains("pnpm-workspace.yaml"))));

        let f2 = FakeTransport::new();
        ans_tools_and_claim(&f2, true, true);
        let mdir = format!("{REMOTE_DATA}/versions/0.9.9/node_modules");
        ans_round(&f2, &format!("ERR_PNPM_UNEXPECTED_STORE bad\nThe dependencies at \"{mdir}\" are currently linked from the store at \"/old\".\n{}", exit_line(1)));
        f2.answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)));
        let app2 = tauri::test::mock_app();
        app2.manage(rstate("h-mm", f2.clone()));
        let st2 = app2.state::<AppState>();
        let h2 = rhost("h-mm");
        st2.tasks
            .lock()
            .await
            .insert("t2".into(), mk_task("t2", &h2.id, "0.9.9", None));
        let err = TCtx(app2.handle(), &st2, "t2")
            .install_ver(&h2, "0.9.9", async |_| Ok(false))
            .await
            .unwrap_err();
        assert!(err.contains("链接位置不匹配"));
        assert!(st2.tasks.lock().await["t2"]
            .logs
            .iter()
            .any(|l| l.contains("已清理未完成的版本目录")));

        let f3 = FakeTransport::new();
        ans_tools_and_claim(&f3, true, true);
        ans_round(
            &f3,
            &format!(
                "FATAL ERROR: JavaScript heap out of memory\n{}",
                exit_line(134)
            ),
        );
        let app3 = tauri::test::mock_app();
        app3.manage(rstate("h-oom", f3));
        let st3 = app3.state::<AppState>();
        let h3 = rhost("h-oom");
        st3.tasks
            .lock()
            .await
            .insert("t3".into(), mk_task("t3", &h3.id, "0.9.9", None));
        let err3 = TCtx(app3.handle(), &st3, "t3")
            .install_ver(&h3, "0.9.9", async |_| Ok(false))
            .await
            .unwrap_err();
        assert!(err3.contains("内存不够") && err3.contains("远端日志"));
    }

    #[tokio::test]
    async fn remote_source_install_and_home_setup_work() {
        let f = FakeTransport::new();
        ans_tools_and_claim(&f, false, true);
        f.answering(FakeAnswer::failed(2, "no manifest"))
            .answering(FakeAnswer::Pid(910))
            .answering(FakeAnswer::stdout(marked(&format!(r#"{{"offset":30,"data":"{}","alive":false}}"#, base64::Engine::encode(&base64::engine::general_purpose::STANDARD, exit_line(0).as_bytes())))))
            .answering(FakeAnswer::Pid(911))
            .answering(FakeAnswer::stdout(marked(&format!(r#"{{"offset":30,"data":"{}","alive":false}}"#, base64::Engine::encode(&base64::engine::general_purpose::STANDARD, exit_line(0).as_bytes())))))
            .answering(FakeAnswer::failed(2, "no modules"))
            .answering(FakeAnswer::stdout(file_stdout(b"lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies: {}\n")))
            .answering(FakeAnswer::Pid(912))
            .answering(FakeAnswer::stdout(marked(&format!(r#"{{"offset":30,"data":"{}","alive":false}}"#, base64::Engine::encode(&base64::engine::general_purpose::STANDARD, exit_line(0).as_bytes())))))
            .answering(FakeAnswer::stdout(marked(r#"{"versions":[{"name":"0.9.9","dir":"/x","bin_ready":true}],"link":{"state":"absent","target":""}}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"path":"/home/demo/.local/share/dsh-launcher/homes/0.9.9"}"#)));
        for (i, a) in prime_home_answers("http://127.0.0.1:3080/?token=abc")
            .into_iter()
            .enumerate()
        {
            if i != 2 {
                f.answering(a);
            }
        }

        let app = tauri::test::mock_app();
        app.manage(rstate("h-src", f));
        let st = app.state::<AppState>();
        let host = rhost("h-src");
        let home = host.dedicated_home_path(&st.data_dir, "0.9.9").unwrap();
        st.tasks.lock().await.insert(
            "tsrc".into(),
            mk_task("tsrc", &host.id, "0.9.9", Some(home)),
        );
        run_create_task(
            app.handle(),
            &st,
            "tsrc",
            "0.9.9",
            "0.9.9",
            &host,
            async |_| Ok(true),
        )
        .await;
        let t = st.tasks.lock().await["tsrc"].clone();
        assert_eq!(t.state, TaskState::Done, "{:?}", t.message);
        assert!(t.instance_id.is_some());
    }

    #[tokio::test]
    async fn local_install_diagnostics_and_build_approvals_work() {
        let d = TempDir::new("task-loc");
        let fake_pnpm = d.write_exe(
            "pnpm",
            "#!/bin/sh\ndir=\"$3\"\nif grep -q 'esbuild' \"$dir/pnpm-workspace.yaml\" 2>/dev/null; then\n  mkdir -p \"$dir/node_modules/@deepseek-ai/dsh/lib\"\n  echo 'x' > \"$dir/node_modules/@deepseek-ai/dsh/lib/bin.js\"\n  printf 'layoutVersion: 5\\npendingBuilds: []\\n' > \"$dir/node_modules/.modules.yaml\"\n  exit 0\nfi\necho 'ERR_PNPM_IGNORED_BUILDS'\necho 'Ignored build scripts: esbuild@0.25.0'\nexit 1\n",
        );
        let mut cfg = Config {
            hosts: vec![Host::local()],
            ..Default::default()
        };
        cfg.hosts[0].toolchain.pnpm = Some(crate::config::BoundTool {
            path: fake_pnpm.clone(),
            version: "10.0.0".into(),
        });
        let st = ts::state_with(d.0.clone(), cfg, crate::remote::testing::idle());
        let app = tauri::test::mock_app();
        app.manage(st);
        let s = app.state::<AppState>();
        s.tasks
            .lock()
            .await
            .insert("tloc".into(), mk_task("tloc", LOCAL_HOST_ID, "1.0.0", None));
        let mut layout = install_layout(&Host::local(), &d.0, "1.0.0").unwrap();
        layout.rebuildable = prepare_local_dir(&layout).unwrap();
        Runner(
            TCtx(app.handle(), &s, "tloc"),
            &Backend::Local(fake_pnpm),
            &layout,
        )
        .npm_install("1.0.0")
        .await
        .map_err(StepErr::msg)
        .unwrap();
        verify_local_install(&layout.dir).await.unwrap();

        let oom_pnpm = d.write_exe(
            "pnpm-oom",
            "#!/bin/sh\necho 'FATAL ERROR: JavaScript heap out of memory'\nexit 134\n",
        );
        let mut l2 = install_layout(&Host::local(), &d.0, "2.0.0").unwrap();
        l2.rebuildable = prepare_local_dir(&l2).unwrap();
        let err = Runner(
            TCtx(app.handle(), &s, "tloc"),
            &Backend::Local(oom_pnpm),
            &l2,
        )
        .npm_install("2.0.0")
        .await
        .err()
        .unwrap()
        .msg();
        assert!(err.contains("内存不够") && err.contains("本机日志："));
    }
}
