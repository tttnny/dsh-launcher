use crate::config::{
    paths_equal, resolve_host, BoundTool, Config, Host, ToolchainBinding, ToolchainOverrides,
    LOCAL_HOST_ID,
};
use crate::remote::{self, ManualProbe, RemoteEnvironment, RemoteSkipped, RemoteToolStatus};
use crate::ssh::RemoteHost;
use crate::tasks::push_task_log;
use crate::{bail, ensure, err, lossy, pstr, AppState};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Runtime, State};
type Res<T> = Result<T, String>;
type SysEnv = (Vec<PathBuf>, Option<String>, Instant);
type S<'a> = &'a AppState;
pub(crate) const RECOMMENDED_NODE_MAJOR: u64 = 20;
pub(crate) const MIN_PNPM_MAJOR: u32 = 11;
pub(crate) const PNPM_INSTALL_HINT: &str = "npm install -g pnpm";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const ENV_TTL: Duration = Duration::from_secs(300);
const PATH_MARK: &str = "<<<DSH-PATH>>>";
const PATH_END: &str = "<<<DSH-END>>>";
const PATH_SCRIPT: &str = "printf '<<<DSH-PATH>>>%s<<<DSH-END>>>' \"$PATH\"";
static SYS_CACHE: LazyLock<Mutex<HashMap<String, SysEnv>>> = LazyLock::new(Default::default);
static SYS_PROBE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static REM_CACHE: LazyLock<Mutex<HashMap<String, (RemoteEnvironment, Instant)>>> =
    LazyLock::new(Default::default);
static REM_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);
static INHERITED_PATH: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect()
});
pub(crate) fn accepts_pnpm_major(major: u32) -> bool {
    major >= MIN_PNPM_MAJOR
}
pub(crate) fn pnpm_major(out: &str) -> Option<u32> {
    out.trim().split('.').next()?.trim().parse().ok()
}
pub(crate) fn registry_mirror() -> Option<String> {
    let raw = std::env::var("DSH_NPM_REGISTRY").ok()?;
    let t = raw.trim();
    (!t.is_empty()).then(|| t.into())
}
pub(crate) fn registry_for_host(h: &Host) -> Option<String> {
    h.registry
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Into::into)
        .or_else(registry_mirror)
}
pub(crate) fn store_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(".pnpm-store")
}
pub(crate) fn pnpm_network_env() -> [(&'static str, &'static str); 3] {
    [
        ("pnpm_config_fetch_timeout", "300000"),
        ("pnpm_config_fetch_retries", "5"),
        ("pnpm_config_fetch_retry_maxtimeout", "120000"),
    ]
}
pub(crate) fn apply_pnpm_network_env(cmd: &mut tokio::process::Command) {
    cmd.envs(pnpm_network_env());
}
pub(crate) fn pnpm_store_flags_with(store: &Path, lv: &str, reg: Option<&str>) -> Vec<String> {
    let mut a = vec![
        "--store-dir".into(),
        pstr(store),
        format!("--config.loglevel={lv}"),
    ];
    if let Some(r) = reg.map(str::trim).filter(|r| !r.is_empty()) {
        a.extend(["--registry".into(), r.into()]);
    }
    a
}
pub(crate) fn pnpm_install_args(
    dir: &Path,
    store: &Path,
    reg: Option<&str>,
    pkg: &str,
) -> Vec<String> {
    let mut a = vec!["install".into(), "--prefix".into(), pstr(dir)];
    a.extend(pnpm_store_flags_with(store, "http", reg));
    a.push(pkg.into());
    a
}
async fn resolve_pnpm(
    man: Option<&Path>,
    note: &mut (dyn FnMut(String) + Send),
) -> Option<(PathBuf, String)> {
    for (p, src) in tool_candidates("pnpm", man).await {
        let (is_m, d) = (src == "manual", p.display());
        if !p.is_file() {
            if is_m {
                note(format!("你指定的 pnpm 不存在：{d}，已跳过"));
            }
            continue;
        }
        let Some(raw) = probe_version(&p).await else {
            if is_m {
                note(format!("你指定的 pnpm 无法运行：{d}，已跳过"));
            }
            continue;
        };
        let t = raw.trim();
        match pnpm_major(&raw) {
            Some(m) if accepts_pnpm_major(m) => return Some((p, t.into())),
            Some(m) => note(format!(
                "{d}（pnpm {m}）低于所需的 pnpm {MIN_PNPM_MAJOR}，已跳过"
            )),
            None => note(format!("{d} 的版本号无法解析（{t}），已跳过")),
        }
    }
    None
}
pub(crate) async fn ensure_pnpm_for_task<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    tid: &str,
) -> Res<PathBuf> {
    let man = s
        .cfg()
        .local_host()
        .and_then(|h| h.toolchain_overrides.pnpm.clone());
    let mut notes = vec![];
    let res = resolve_pnpm(man.as_deref(), &mut |m| notes.push(m)).await;
    for n in &notes {
        crate::log_warn!("{n}");
        push_task_log(app, s, tid, n).await;
    }
    match res {
        Some((p, v)) => {
            push_task_log(app, s, tid, &format!("使用 pnpm {v}（{}）", p.display())).await;
            Ok(p)
        }
        None => bail!("未找到可用的 pnpm（需要 {MIN_PNPM_MAJOR} 或更高版本）。\n请在终端执行以下命令后，回到「机器 → 运行环境」点重新检测：\n\n  {PNPM_INSTALL_HINT}"),
    }
}
pub(crate) async fn ensure_pnpm_for_task_on<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    tid: &str,
    hid: Option<&str>,
) -> Res<(PathBuf, Option<PathBuf>, Vec<String>)> {
    let h = resolve_host(&s.cfg(), hid)?.clone();
    if h.builtin {
        return Ok((ensure_pnpm_for_task(app, s, tid).await?, None, vec![]));
    }
    let tgt = RemoteHost::of(&h, &s.data_dir).map_err(|e| e.message)?;
    let env = remote_probe(s, &h, &tgt, false).await?;
    for sk in &env.pnpm.skipped {
        push_task_log(app, s, tid, &skipped_candidate_note("pnpm", sk)).await;
    }
    let pnpm = binding_of_remote(&env).pnpm;
    let pdirs = tool_path_dirs(
        env.node.path.as_deref().map(Path::new),
        pnpm.as_ref().map(|b| b.path.as_path()),
    );
    let Some(b) = pnpm else {
        let cmd = remote::ssh_command(&tgt.target, remote::pnpm_install_recipe());
        bail!("「{}」上没有可用的 pnpm（需要 {MIN_PNPM_MAJOR} 或更高版本），所以装不了版本。\n在那台机器上装好之后，回到「机器 → 运行环境」选中该主机点「重新检测」即可继续：\n\n  {cmd}", h.display_name);
    };
    if let Some(n) = env.node.path.as_deref() {
        push_task_log(
            app,
            s,
            tid,
            &format!("依赖构建脚本使用那台机器上的 node（{n}）"),
        )
        .await;
    }
    push_task_log(
        app,
        s,
        tid,
        &format!(
            "使用那台机器上的 pnpm {}（{}）",
            b.version,
            b.path.display()
        ),
    )
    .await;
    Ok((b.path, env.node.path.map(PathBuf::from), pdirs))
}
fn tool_json(
    ver: Option<&str>,
    path: Option<&str>,
    src: Option<&str>,
    man: Option<&Path>,
) -> Value {
    let ok = ver.is_some() && path.is_some();
    json!({
        "installed": ok, "version": ok.then_some(ver).flatten(), "path": ok.then_some(path).flatten(),
        "source": ok.then_some(src).flatten(), "manual_path": man.map(pstr),
    })
}
fn skip_json(tool: &str, path: &str, ver: &str, reason: &str, major: Option<u64>) -> Value {
    let mut m = Map::from_iter([
        ("tool".into(), json!(tool)),
        ("path".into(), json!(path)),
        ("reason".into(), json!(reason)),
    ]);
    if !ver.is_empty() {
        m.insert("version".into(), json!(ver));
    }
    if let Some(n) = major {
        m.insert("major".into(), json!(n));
    }
    Value::Object(m)
}
pub(crate) enum EnvHost {
    Local,
    Remote(RemoteHost),
}
pub(crate) fn env_host(s: S<'_>, hid: Option<&str>) -> Res<(Host, EnvHost)> {
    let h = resolve_host(&s.cfg(), hid)?.clone();
    let e = if h.builtin {
        EnvHost::Local
    } else {
        EnvHost::Remote(RemoteHost::of(&h, &s.data_dir).map_err(|e| e.message)?)
    };
    Ok((h, e))
}
pub(crate) fn forget_host_env(hid: &str) {
    SYS_CACHE.lock().unwrap().remove(hid);
    REM_CACHE.lock().unwrap().remove(hid);
}
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((std::fs::metadata(a), std::fs::metadata(b)), (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino())
    }
    #[cfg(not(unix))]
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}
pub(crate) fn candidates_with(
    prog: &str,
    man: Option<&Path>,
    sys: &[PathBuf],
    fb: &[PathBuf],
) -> Vec<(PathBuf, &'static str)> {
    let exe = |d: &Path| {
        if d.as_os_str().is_empty() {
            PathBuf::from(prog)
        } else {
            d.join(prog)
        }
    };
    let mut out: Vec<_> = man
        .into_iter()
        .map(|m| (m.to_path_buf(), "manual"))
        .collect();
    out.extend(sys.iter().map(|d| (exe(d), "system")));
    for d in fb {
        let p = exe(d);
        match out
            .iter()
            .position(|(x, s)| *s == "system" && same_file(x, &p))
        {
            Some(i) => out[i].0 = p,
            None => out.push((p, "fallback")),
        }
    }
    let mut seen: Vec<PathBuf> = vec![];
    out.retain(|(p, _)| {
        let dup = seen.iter().any(|s| paths_equal(s, p));
        seen.push(p.clone());
        !dup
    });
    out
}
async fn tool_candidates(prog: &str, man: Option<&Path>) -> Vec<(PathBuf, &'static str)> {
    candidates_with(prog, man, &system_env(false).await.0, &fallback_bins())
}
fn source_of(prog: &str, path: &Path, man: Option<&Path>, sys: &[PathBuf]) -> &'static str {
    let list = candidates_with(prog, man, sys, &fallback_bins());
    list.iter()
        .find(|(p, _)| paths_equal(p, path))
        .or_else(|| list.iter().find(|(p, _)| same_file(p, path)))
        .map_or("unknown", |(_, s)| *s)
}
async fn run_probe(
    exe: &Path,
    args: &[&str],
    dir: Option<&str>,
) -> Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed> {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await
}
async fn probe_version(exe: &Path) -> Option<String> {
    let out = run_probe(exe, &["--version"], Some("/")).await.ok()?.ok()?;
    out.status.success().then(|| lossy(&out.stdout))
}
fn cached_system_env() -> Option<SysEnv> {
    SYS_CACHE
        .lock()
        .unwrap()
        .get(LOCAL_HOST_ID)
        .filter(|c| c.2.elapsed() < ENV_TTL)
        .cloned()
}
async fn system_env(force: bool) -> SysEnv {
    if !force {
        if let Some(c) = cached_system_env() {
            return c;
        }
    }
    let _guard = SYS_PROBE_LOCK.lock().await;
    if !force {
        if let Some(c) = cached_system_env() {
            return c;
        }
    }
    let env = match read_shell_path().await {
        Ok((sh, p)) => (
            std::env::split_paths(&p).collect(),
            Some(sh),
            Instant::now(),
        ),
        Err(why) => {
            crate::log_warn!("读取系统环境变量失败（{why}），改用应用继承的 PATH");
            (INHERITED_PATH.clone(), None, Instant::now())
        }
    };
    SYS_CACHE
        .lock()
        .unwrap()
        .insert(LOCAL_HOST_ID.into(), env.clone());
    env
}
async fn read_shell_path() -> Res<(String, String)> {
    let sh = std::env::var("SHELL")
        .ok()
        .map(|s| s.trim().into())
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/bin/zsh"
            } else {
                "/bin/bash"
            }
            .into()
        });
    let out = match run_probe(Path::new(&sh), &["-ilc", PATH_SCRIPT], None).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => bail!("无法启动 {sh}：{e}"),
        Err(_) => bail!("{sh} 没有在 {} 秒内返回", PROBE_TIMEOUT.as_secs()),
    };
    let s = String::from_utf8_lossy(&out.stdout);
    let p = s
        .find(PATH_MARK)
        .and_then(|i| {
            s[i + PATH_MARK.len()..]
                .split_once(PATH_END)
                .map(|(p, _)| p.trim())
        })
        .filter(|x| !x.is_empty())
        .ok_or_else(|| format!("{sh} 的输出里没有 PATH 标记"))?;
    Ok((sh, p.into()))
}
fn check_probe<'a>(
    c: &'a Config,
    hid: &str,
    tgt: Option<&str>,
    ov: &ToolchainOverrides,
) -> Res<&'a Host> {
    let h = resolve_host(c, Some(hid))?;
    ensure!(
        !tgt.is_some_and(|t| h.ssh_target.trim() != t) && &h.toolchain_overrides == ov,
        "主机的 SSH 目标或工具路径已更新，请重新探测。"
    );
    Ok(h)
}
fn cached_remote_env(hid: &str) -> Option<RemoteEnvironment> {
    REM_CACHE
        .lock()
        .unwrap()
        .get(hid)
        .filter(|(_, at)| at.elapsed() < ENV_TTL)
        .map(|(e, _)| e.clone())
}
fn remote_env_lock(hid: &str) -> Arc<tokio::sync::Mutex<()>> {
    REM_LOCKS
        .lock()
        .unwrap()
        .entry(hid.into())
        .or_default()
        .clone()
}
async fn remote_env(
    s: S<'_>,
    h: &RemoteHost,
    ov: &ToolchainOverrides,
    force: bool,
) -> Res<RemoteEnvironment> {
    if !force {
        check_probe(&s.cfg(), &h.id, Some(&h.target), ov)?;
        if let Some(e) = cached_remote_env(&h.id) {
            return Ok(e);
        }
    }
    let lock = remote_env_lock(&h.id);
    let _guard = lock.lock().await;
    if !force {
        check_probe(&s.cfg(), &h.id, Some(&h.target), ov)?;
        if let Some(e) = cached_remote_env(&h.id) {
            return Ok(e);
        }
    }
    let (np, pp) = (ov.node.as_deref().map(pstr), ov.pnpm.as_deref().map(pstr));
    let env = s
        .rem(h)
        .environment(np.as_deref(), pp.as_deref())
        .await
        .map_err(|e| e.message)?;
    check_probe(&s.cfg(), &h.id, Some(&h.target), ov)?;
    REM_CACHE
        .lock()
        .unwrap()
        .insert(h.id.clone(), (env.clone(), Instant::now()));
    Ok(env)
}
fn write_binding(
    s: S<'_>,
    hid: &str,
    tgt: Option<&str>,
    ov: &ToolchainOverrides,
    b: &ToolchainBinding,
) -> Res<()> {
    let eq = |a: &Option<BoundTool>, b: &Option<BoundTool>| match (a, b) {
        (Some(a), Some(b)) => a.path == b.path && a.version == b.version,
        (None, None) => true,
        _ => false,
    };
    let same = {
        let c = s.cfg();
        let h = check_probe(&c, hid, tgt, ov)?;
        eq(&h.toolchain.node, &b.node) && eq(&h.toolchain.pnpm, &b.pnpm)
    };
    if !same {
        crate::warn(
            s.commit(|n| {
                check_probe(n, hid, tgt, ov)?;
                n.host_mut(hid)?.toolchain = b.clone();
                Ok(())
            }),
            "保存工具链绑定失败",
        );
    }
    Ok(())
}
fn local_tc(s: S<'_>) -> (ToolchainBinding, ToolchainOverrides) {
    s.cfg().local_host().map_or_else(Default::default, |h| {
        (h.toolchain.clone(), h.toolchain_overrides.clone())
    })
}
pub async fn refresh_toolchain_binding(s: &State<'_, AppState>, force: bool) -> ToolchainBinding {
    refresh_local(s, force).await
}
async fn refresh_local(s: S<'_>, force: bool) -> ToolchainBinding {
    let (cur, ov) = local_tc(s);
    let (nf, pf) = (
        !force && cur.node_is_fresh(ov.node.as_deref()),
        !force && cur.pnpm_is_fresh(ov.pnpm.as_deref()),
    );
    let node_fut = async {
        if nf {
            return cur.node;
        }
        let mut found = None;
        for (exe, _) in tool_candidates("node", ov.node.as_deref()).await {
            if exe.is_file() {
                if let Some(version) = probe_version(&exe).await {
                    found = Some(BoundTool { path: exe, version });
                    break;
                }
            }
        }
        found
    };
    let pnpm_fut = async {
        if pf {
            return cur.pnpm;
        }
        let mut notes = vec![];
        match resolve_pnpm(ov.pnpm.as_deref(), &mut |m| notes.push(m)).await {
            Some((path, version)) => Some(BoundTool { path, version }),
            None => {
                for m in notes {
                    crate::log_warn!("{m}");
                }
                None
            }
        }
    };
    let (node, pnpm) = tokio::join!(node_fut, pnpm_fut);
    let b = ToolchainBinding { node, pnpm };
    crate::warn(
        write_binding(s, LOCAL_HOST_ID, None, &ov, &b),
        "保存本机工具链探测结果失败",
    );
    b
}
fn binding_of_remote(env: &RemoteEnvironment) -> ToolchainBinding {
    let to = |t: &RemoteToolStatus| {
        Some(BoundTool {
            path: t.path.as_deref()?.into(),
            version: t.version.as_deref()?.into(),
        })
    };
    ToolchainBinding {
        node: to(&env.node),
        pnpm: to(&env.pnpm),
    }
}
async fn remote_probe(s: S<'_>, h: &Host, t: &RemoteHost, force: bool) -> Res<RemoteEnvironment> {
    let env = remote_env(s, t, &h.toolchain_overrides, force).await?;
    write_binding(
        s,
        &h.id,
        Some(&t.target),
        &h.toolchain_overrides,
        &binding_of_remote(&env),
    )?;
    Ok(env)
}
pub(crate) fn skipped_candidate_note(tool: &str, sk: &RemoteSkipped) -> String {
    let (v, p) = (&sk.version, &sk.path);
    let why = match sk.reason.as_str() {
        "below-minimum" => sk.major.map_or_else(
            || format!("版本过低（{v}）"),
            |m| format!("版本过低（{v}，主版本 {m}）"),
        ),
        "unparsable" => format!("版本号读不出来（{v}）"),
        "unusable" => "不是能执行的文件".into(),
        o => o.into(),
    };
    format!("那台机器上的 {tool} 候选 {p} 被跳过：{why}")
}
pub fn node_missing_error() -> String {
    "未找到可用的 Node.js（需要 20 或更高版本）。\n请在终端安装（如 nvm install --lts）后，回到「机器 → 运行环境」点重新检测。".into()
}
pub async fn node_for_spawn_checked(s: &State<'_, AppState>) -> Res<PathBuf> {
    node_for_spawn_checked_for(s, None).await
}
pub(crate) async fn node_for_spawn_checked_for(s: S<'_>, hid: Option<&str>) -> Res<PathBuf> {
    let (h, tgt) = env_host(s, hid)?;
    let found = match tgt {
        EnvHost::Local => {
            let (b, ov) = local_tc(s);
            if b.node_is_fresh(ov.node.as_deref()) {
                return Ok(b
                    .node
                    .filter(|x| x.path.is_file())
                    .map_or_else(|| PathBuf::from("node"), |x| x.path));
            }
            refresh_local(s, false).await.node
        }
        EnvHost::Remote(r) => binding_of_remote(&remote_probe(s, &h, &r, false).await?).node,
    };
    found.map(|b| b.path).ok_or_else(node_missing_error)
}
pub(crate) async fn local_npm_command(s: S<'_>) -> Res<tokio::process::Command> {
    let node = node_for_spawn_checked_for(s, None).await?;
    let npm = match node.parent().map(|d| d.join("npm")).filter(|p| p.is_file()) {
        Some(p) => p,
        None => tool_candidates("npm", None)
            .await
            .into_iter()
            .map(|(p, _)| p)
            .find(|p| p.is_file())
            .ok_or("未找到 npm，请检查 Node.js 安装和环境设置")?,
    };
    let mut cmd = tokio::process::Command::new(npm);
    let cur = std::env::var_os("PATH").unwrap_or_default();
    let mut paths: Vec<_> = node.parent().map(Path::to_path_buf).into_iter().collect();
    paths.extend(std::env::split_paths(&cur));
    cmd.env(
        "PATH",
        std::env::join_paths(paths).map_err(err("无法设置 npm 的 PATH"))?,
    );
    Ok(cmd)
}
pub(crate) async fn remote_spawn_tools(
    s: S<'_>,
    h: &Host,
    t: &RemoteHost,
) -> Res<(PathBuf, Vec<String>)> {
    let b = binding_of_remote(&remote_probe(s, h, t, false).await?);
    let node = b.node.map(|x| x.path).ok_or_else(node_missing_error)?;
    Ok((
        node.clone(),
        tool_path_dirs(Some(&node), b.pnpm.as_ref().map(|x| x.path.as_path())),
    ))
}
pub(crate) fn tool_path_dirs(node: Option<&Path>, pnpm: Option<&Path>) -> Vec<String> {
    let mut dirs = vec![];
    for p in [node, pnpm].into_iter().flatten().filter_map(Path::parent) {
        let s = pstr(p);
        if !s.is_empty() && !s.contains(':') && !dirs.contains(&s) {
            dirs.push(s);
        }
    }
    dirs
}
#[tauri::command]
pub async fn get_runtime_status(
    state: State<'_, AppState>,
    force: Option<bool>,
    host_id: Option<String>,
) -> Res<Value> {
    runtime_status_for(&state, host_id.as_deref(), force.unwrap_or(false)).await
}
#[tauri::command]
pub async fn set_toolchain_override(
    state: State<'_, AppState>,
    tool: String,
    path: Option<String>,
    host_id: Option<String>,
) -> Res<Value> {
    let (host, tgt) = env_host(&state, host_id.as_deref())?;
    let prog = match tool.trim() {
        "node" => "node",
        "pnpm" => "pnpm",
        o => bail!("无法指定「{o}」：这里只能指定 node 或 pnpm。"),
    };
    let manual = match path.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        Some(raw) => Some(match &tgt {
            EnvHost::Local => validate_local_manual(prog, raw).await?,
            EnvHost::Remote(r) => validate_remote_manual(&state, r, prog, raw).await?,
        }),
        None => None,
    };
    state
        .commit(|cfg| {
            let rec = cfg.host_mut(&host.id)?;
            ensure!(
                rec.ssh_target == host.ssh_target,
                "主机的 SSH 目标已更新，请重新设置工具路径。"
            );
            let (slot, bound) = if prog == "node" {
                (&mut rec.toolchain_overrides.node, &mut rec.toolchain.node)
            } else {
                (&mut rec.toolchain_overrides.pnpm, &mut rec.toolchain.pnpm)
            };
            let ch = match (slot.as_deref(), manual.as_deref()) {
                (Some(a), Some(b)) => !host.paths_equal(a, b),
                (None, None) => false,
                _ => true,
            };
            if ch {
                (*slot, *bound) = (manual, None);
            }
            Ok(())
        })
        .map_err(err("保存设置失败"))?;
    forget_host_env(&host.id);
    runtime_status_for(&state, Some(&host.id), false).await
}
async fn runtime_status_for(s: S<'_>, hid: Option<&str>, force: bool) -> Res<Value> {
    let (host, tgt) = env_host(s, hid)?;
    let (host_id, node, pnpm, node_ver, mgrs, pcmd, ncmd, sh, sk) = match tgt {
        EnvHost::Local => {
            if force {
                system_env(true).await;
            }
            let (b, ov) = (refresh_local(s, force).await, local_tc(s).1);
            let env = if !force {
                match cached_system_env() {
                    Some(e) => e,
                    None if b.node.is_some() && b.pnpm.is_some() => {
                        tauri::async_runtime::spawn(async {
                            let _ = system_env(false).await;
                        });
                        (INHERITED_PATH.clone(), None, Instant::now())
                    }
                    None => system_env(false).await,
                }
            } else {
                system_env(false).await
            };
            let mk = |p, t: &Option<BoundTool>, m| match t {
                Some(t) => tool_json(
                    Some(&t.version),
                    Some(&pstr(&t.path)),
                    Some(source_of(p, &t.path, m, &env.0)),
                    m,
                ),
                None => tool_json(None, None, None, m),
            };
            let mgrs = detected_managers();
            let r = remote::node_install_recipe(&mgrs);
            let ncmd = if r.contains("NVM_DIR") {
                "curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.1/install.sh | bash\nnvm install --lts"
            } else {
                r
            };
            let sk: Vec<_> = nvm_bin_dirs(&tool_home()).1.into_iter().collect();
            (
                LOCAL_HOST_ID.into(),
                mk("node", &b.node, ov.node.as_deref()),
                mk("pnpm", &b.pnpm, ov.pnpm.as_deref()),
                b.node.map(|t| t.version),
                mgrs,
                PNPM_INSTALL_HINT.into(),
                ncmd.into(),
                env.1,
                sk,
            )
        }
        EnvHost::Remote(r) => {
            let env = remote_probe(s, &host, &r, force).await?;
            let mk = |t: &RemoteToolStatus, m| {
                let src = t
                    .source
                    .as_deref()
                    .filter(|s| matches!(*s, "manual" | "system" | "fallback"))
                    .unwrap_or("unknown");
                tool_json(t.version.as_deref(), t.path.as_deref(), Some(src), m)
            };
            let ov = &host.toolchain_overrides;
            let sk = [("node", &env.node), ("pnpm", &env.pnpm)]
                .into_iter()
                .flat_map(|(n, t)| {
                    t.skipped
                        .iter()
                        .map(move |x| skip_json(n, &x.path, &x.version, &x.reason, x.major))
                })
                .collect();
            let pcmd = remote::ssh_command(&r.target, remote::pnpm_install_recipe());
            let ncmd = remote::ssh_command(&r.target, remote::node_install_recipe(&env.managers));
            (
                host.id,
                mk(&env.node, ov.node.as_deref()),
                mk(&env.pnpm, ov.pnpm.as_deref()),
                env.node.version,
                env.managers,
                pcmd,
                ncmd,
                Some(env.shell),
                sk,
            )
        }
    };
    let below = node_ver
        .as_deref()
        .and_then(|v| {
            v.trim()
                .trim_start_matches('v')
                .split('.')
                .next()?
                .parse::<u64>()
                .ok()
        })
        .is_some_and(|m| m < RECOMMENDED_NODE_MAJOR);
    Ok(json!({
        "host_id": host_id, "node": node, "pnpm": pnpm, "managers": mgrs,
        "node_below_recommended": below, "system_env_shell": sh, "skipped_candidates": sk,
        "requirements": {
            "min_pnpm_major": MIN_PNPM_MAJOR, "recommended_node_major": RECOMMENDED_NODE_MAJOR,
            "pnpm_install_command": pcmd, "node_install_command": ncmd,
        },
    }))
}
fn check_pnpm_ver(ver: &str, lbl: &str, where_: &str, hint: &str) -> Res<()> {
    match pnpm_major(ver) {
        Some(m) if accepts_pnpm_major(m) => Ok(()),
        Some(m) => bail!("这个 pnpm 版本过低：{lbl} 报告的是 pnpm {m}，需要 {MIN_PNPM_MAJOR} 或更高。{where_}（如 {hint}）后重新指定。"),
        None => bail!("这个文件不是可用的 pnpm：{lbl} 报告的版本号「{ver}」无法识别。"),
    }
}
async fn validate_local_manual(prog: &str, raw: &str) -> Res<PathBuf> {
    let p = std::path::absolute(raw).map_err(|e| format!("无法解析路径「{raw}」：{e}"))?;
    let d = p.display();
    ensure!(
        p.is_file(),
        "这个文件不是可用的 {prog}：{d} 不存在或不是可执行文件。请选择 {prog} 可执行文件本身。"
    );
    let ver = probe_version(&p).await.ok_or_else(|| format!("这个文件不是可用的 {prog}：{d} 无法运行（执行 --version 失败）。请选择 {prog} 可执行文件本身。"))?;
    if prog == "pnpm" {
        check_pnpm_ver(&ver, &d.to_string(), "请在终端升级", PNPM_INSTALL_HINT)?;
    }
    Ok(p)
}
async fn validate_remote_manual(s: S<'_>, h: &RemoteHost, prog: &str, raw: &str) -> Res<PathBuf> {
    let p = raw.trim();
    ensure!(
        p.starts_with('/'),
        "远端路径要从 / 写起：{p}。远端没有本机文件选择器，请填那台机器上的绝对路径。"
    );
    let bad = Path::new(p)
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .is_none_or(|d| d.to_string_lossy().contains(':'));
    ensure!(!bad, "无法绑定远端 {prog}「{p}」：其所在目录无法作为单个 PATH 条目。请选择其他目录中的可执行文件。");
    match s.rem(h).probe_manual_tool(p).await.map_err(|e| e.message)? {
        ManualProbe::Missing => bail!("这个文件不是可用的 {prog}：远端 {p} 不存在。请确认这是那台机器上的路径，并且指向 {prog} 可执行文件本身。"),
        ManualProbe::Unusable => bail!("这个文件不是可用的 {prog}：远端 {p} 无法运行（在那台机器上执行 --version 失败）。请确认它是那台机器上能执行的 {prog}。"),
        ManualProbe::Version(ver) => {
            if prog == "pnpm" {
                let hint = remote::ssh_command(&h.target, remote::pnpm_install_recipe());
                check_pnpm_ver(&ver, &format!("远端 {p}"), "请在那台机器上升级", &hint)?;
            }
            Ok(p.into())
        }
    }
}
fn push_dir(dirs: &mut Vec<PathBuf>, p: PathBuf) {
    if p.is_dir() && !dirs.contains(&p) {
        dirs.push(p);
    }
}
fn sorted_node_dirs(dir: PathBuf, sub: &str) -> Vec<(semver::Version, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut out: Vec<_> = rd
        .flatten()
        .filter_map(|e| {
            let v = semver::Version::parse(e.file_name().to_str()?.strip_prefix('v')?).ok()?;
            let b = e.path().join(sub);
            b.is_dir().then_some((v, b))
        })
        .collect();
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out
}
fn detected_managers() -> Vec<String> {
    let h = tool_home();
    let has_brew =
        Path::new("/opt/homebrew/bin/brew").is_file() || Path::new("/usr/local/bin/brew").is_file();
    [
        ("nvm", h.join(".nvm").is_dir()),
        (
            "fnm",
            !fnm_bin_dirs(&h).is_empty() || h.join(".fnm").is_dir(),
        ),
        ("brew", has_brew),
    ]
    .into_iter()
    .filter(|x| x.1)
    .map(|x| x.0.into())
    .collect()
}
fn fnm_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![];
    for r in [home.join(".fnm"), home.join(".local/share/fnm")] {
        for sub in ["aliases/default/bin", "current/bin"] {
            push_dir(&mut dirs, r.join(sub));
        }
        for (_, b) in sorted_node_dirs(r.join("node-versions"), "installation/bin") {
            push_dir(&mut dirs, b);
        }
    }
    dirs
}
fn nvm_bin_dirs(home: &Path) -> (Vec<PathBuf>, Option<Value>) {
    let root = home.join(".nvm");
    let mut vers = sorted_node_dirs(root.join("versions/node"), "bin");
    let (aliases, def) = (root.join("alias"), root.join("alias/default"));
    let skip = || skip_json("node", &pstr(&def), "", "nvm-alias-unresolved", None);
    let mut skipped = None;
    match read_nvm_alias(&def) {
        Ok(a) => match resolve_nvm_alias(&aliases, a, &vers) {
            Some(i) => vers[..=i].rotate_right(1),
            None => skipped = Some(skip()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => skipped = Some(skip()),
    }
    (vers.into_iter().map(|(_, b)| b).collect(), skipped)
}
fn resolve_nvm_alias(
    aliases: &Path,
    mut target: String,
    vers: &[(semver::Version, PathBuf)],
) -> Option<usize> {
    let mut seen = HashSet::new();
    let ok_node = |bin: &Path| {
        let Ok(m) = bin.join("node").metadata() else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            m.is_file() && m.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        m.is_file()
    };
    loop {
        let name = target.trim();
        let leaf = name.strip_prefix("lts/").unwrap_or(name);
        if !seen.insert(name.to_owned())
            || leaf.is_empty()
            || leaf.contains(['/', '#'])
            || matches!(leaf, "." | "..")
        {
            return None;
        }
        match read_nvm_alias(&aliases.join(name)) {
            Ok(a) => {
                target = a;
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let s = name.strip_prefix('v').unwrap_or(name);
        let ex = semver::Version::parse(s).ok();
        let req = (name != "node" && ex.is_none())
            .then(|| semver::VersionReq::parse(&format!("={s}")).ok())
            .flatten();
        if name != "node" && ex.is_none() && req.is_none() {
            return None;
        }
        return vers.iter().position(|(v, b)| {
            ok_node(b)
                && match (&ex, &req) {
                    (Some(e), _) => v == e,
                    (_, Some(r)) => r.matches(v),
                    _ => v.pre.is_empty(),
                }
        });
    }
}
fn read_nvm_alias(p: &Path) -> std::io::Result<String> {
    if !p.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    std::fs::read_to_string(p)
}
fn tool_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}
fn fallback_bins() -> Vec<PathBuf> {
    let h = tool_home();
    let mut dirs = fnm_bin_dirs(&h);
    for d in nvm_bin_dirs(&h).0 {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    let mut proots = vec![];
    for (k, sub) in [("PNPM_HOME", None), ("XDG_DATA_HOME", Some("pnpm"))] {
        if let Some(v) = std::env::var_os(k).filter(|v| !v.is_empty()) {
            let p = PathBuf::from(v);
            proots.push(sub.map_or(p.clone(), |s| p.join(s)));
        }
    }
    proots.extend([h.join("Library/pnpm"), h.join(".local/share/pnpm")]);
    for r in proots {
        push_dir(&mut dirs, r.join("bin"));
        push_dir(&mut dirs, r);
    }
    for s in [".bun/bin", ".cargo/bin", ".local/bin"] {
        push_dir(&mut dirs, h.join(s));
    }
    for s in ["/opt/homebrew/bin", "/usr/local/bin"] {
        push_dir(&mut dirs, s.into());
    }
    dirs
}
pub fn ensure_macos_paths() {
    let (mut parts, h) = (INHERITED_PATH.clone(), tool_home());
    let mut extra = fallback_bins();
    extra.extend("/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/local/sbin:/usr/bin:/bin:/usr/sbin:/sbin".split(':').map(PathBuf::from));
    if !h.as_os_str().is_empty() {
        extra.extend([h.join(".local/bin"), h.join(".cargo/bin")]);
    }
    for p in extra {
        push_dir(&mut parts, p);
    }
    if let Ok(j) = std::env::join_paths(parts) {
        std::env::set_var("PATH", j);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::testing::{
        environment_stdout, marked, remote_tool, remote_tool_missing, skipped, FakeAnswer,
        FakeTransport,
    };
    use crate::test_support::{self as ts, TempDir, REMOTE_DATA};
    use tauri::Manager;

    #[test]
    fn candidates_nvm_aliases_and_path_dirs_work() {
        let d = TempDir::new("rt-cand");
        let (sys, fb) = (d.join("sys"), d.join("fb"));
        std::fs::create_dir_all(&sys).unwrap();
        std::fs::create_dir_all(&fb).unwrap();
        let real = fb.join("node");
        std::fs::write(&real, "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, sys.join("node")).unwrap();
        let list = candidates_with("node", Some(&d.join("man/node")), &[sys], &[fb]);
        assert_eq!(list[0].1, "manual");
        assert_eq!(list[1].1, "system");
        #[cfg(unix)]
        assert_eq!(list[1].0, real);

        let nvm = d.join(".nvm");
        for v in ["v18.20.0", "v20.11.0", "v22.5.0"] {
            let b = nvm.join(format!("versions/node/{v}/bin"));
            std::fs::create_dir_all(&b).unwrap();
            let exe = b.join("node");
            std::fs::write(&exe, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        std::fs::create_dir_all(nvm.join("alias/lts")).unwrap();
        std::fs::write(nvm.join("alias/default"), "lts/*\n").unwrap();
        std::fs::write(nvm.join("alias/lts/*"), "lts/iron\n").unwrap();
        std::fs::write(nvm.join("alias/lts/iron"), "v20.11.0\n").unwrap();
        let (dirs, sk) = nvm_bin_dirs(&d.0);
        assert!(sk.is_none() && dirs[0].to_string_lossy().contains("v20.11.0"));

        std::fs::write(nvm.join("alias/default"), "missing-alias\n").unwrap();
        assert!(nvm_bin_dirs(&d.0).1.is_some());

        assert_eq!(
            tool_path_dirs(Some(Path::new("/a/node")), Some(Path::new("/a/pnpm"))),
            vec!["/a"]
        );
        assert!(tool_path_dirs(Some(Path::new("/bad:dir/node")), None).is_empty());
    }

    #[tokio::test]
    async fn remote_status_and_manual_overrides_work() {
        let d = TempDir::new("rt-rem");
        let f = FakeTransport::new()
            .answering(FakeAnswer::stdout(environment_stdout(
                remote_tool("/usr/bin/node", "v18.0.0", "system"),
                remote_tool_missing(vec![skipped(
                    "/usr/bin/pnpm",
                    "10.0.0",
                    "below-minimum",
                    Some(10),
                )]),
                &["nvm"],
            )))
            .answering(FakeAnswer::stdout(marked(
                r#"{"exists":true,"usable":true,"version":"11.2.0"}"#,
            )))
            .answering(FakeAnswer::stdout(environment_stdout(
                remote_tool("/usr/bin/node", "v22.0.0", "system"),
                remote_tool("/opt/pnpm/pnpm", "11.2.0", "manual"),
                &["nvm"],
            )));
        let cfg = Config {
            hosts: vec![Host::local(), ts::host("h-rt", "lab", Some(REMOTE_DATA))],
            ..Default::default()
        };
        let app = tauri::test::mock_app();
        app.manage(ts::state_with(d.0.clone(), cfg, f));
        let st = app.state::<AppState>();

        let r = get_runtime_status(st.clone(), Some(true), Some("h-rt".into()))
            .await
            .unwrap();
        assert!(
            r["node_below_recommended"] == true
                && r["pnpm"]["installed"] == false
                && r["skipped_candidates"].as_array().unwrap().len() == 1
        );
        assert!(skipped_candidate_note(
            "pnpm",
            &RemoteSkipped {
                path: "/p".into(),
                version: "10".into(),
                reason: "below-minimum".into(),
                major: Some(10)
            }
        )
        .contains("主版本 10"));

        let r2 = set_toolchain_override(
            st.clone(),
            "pnpm".into(),
            Some("/opt/pnpm/pnpm".into()),
            Some("h-rt".into()),
        )
        .await
        .unwrap();
        assert!(r2["pnpm"]["installed"] == true && r2["pnpm"]["source"] == "manual");
        assert!(
            set_toolchain_override(st, "bad".into(), None, Some("h-rt".into()))
                .await
                .is_err()
        );
    }

    #[test]
    fn pnpm_parsing_and_flags_work() {
        assert_eq!(pnpm_major("11.2.3-beta.1\n"), Some(11));
        assert!(accepts_pnpm_major(11) && !accepts_pnpm_major(10));
        let args = pnpm_install_args(
            Path::new("/v"),
            Path::new("/s"),
            Some(" https://r "),
            "@deepseek-ai/dsh@1.0.0",
        );
        assert!(
            args.contains(&"--registry".into())
                && args.contains(&"https://r".into())
                && args.contains(&"/s".into())
        );
    }
}
