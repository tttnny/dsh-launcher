use crate::applog::{parse_level, redact_urls, set_level};
use crate::config::{
    commit, dedicated_home_path, new_id, normalize_dir_path, paths_equal, resolve_host,
    save_config, user_dsh_home_id, Config, DshHome, DshInstance, Host, HostState, HostStatus,
    InstanceStatus, LauncherSettings, RemoteVersion, SettingsPatch, USER_DSH_HOME_NAME,
};
use crate::doctor::{self, DoctorReport};
use crate::launch::{terminal_env_pairs, terminal_path_dirs, version_bin_dir, version_bin_ready};
use crate::process::{self, lock_lifecycle};
use crate::profile::{self, profile_dir, profiles_dir, scrub_profile_port_pin};
use crate::proxy;
use crate::remote::{self, quote, ConnectionTest};
use crate::runtime::{env_host, forget_host_env, local_npm_command, registry_mirror, EnvHost};
use crate::ssh::{self, RemoteHost, SshAlias};
use crate::{bail, ensure, err, err2, lossy, pathlink, pstr as txt, ser, warn, AppState};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
type Res<T> = Result<T, String>;
type S<'a> = &'a AppState;
pub(crate) const DSH_REPO: &str = "deepseek-ai/deepseek-harness";
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct HostInput {
    pub display_name: String,
    pub ssh_target: String,
    pub registry: Option<String>,
    pub extra_env: BTreeMap<String, String>,
    pub data_dir: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionsSource {
    Local { registry: Option<String> },
    Remote { registry: String },
}
fn merge_json(
    v: impl serde::Serialize,
    extra: impl IntoIterator<Item = (&'static str, Value)>,
) -> Value {
    let mut o = serde_json::to_value(v).unwrap();
    if let Value::Object(m) = &mut o {
        for (k, v) in extra {
            m.insert(k.into(), v);
        }
    }
    o
}
fn clean(v: Option<String>) -> Option<String> {
    v.and_then(|s| (!s.trim().is_empty()).then(|| s.trim().into()))
}
fn check_name(raw: &str, m: &str) -> Res<String> {
    let s = raw.trim();
    ensure!(!s.is_empty(), "{m}");
    Ok(s.into())
}
fn check_target(raw: &str) -> Res<String> {
    let t = raw.trim();
    ssh::validate_target(t).map_err(|e| e.message)?;
    Ok(t.into())
}
fn remote_of(h: &Host, d: &Path) -> Res<RemoteHost> {
    RemoteHost::of(h, d).map_err(|e| e.message)
}
fn host_ssh<'a>(h: &'a Host, local_err: &str) -> Res<&'a str> {
    ensure!(!h.builtin, "{local_err}");
    let t = h.ssh_target.trim();
    let dn = &h.display_name;
    ensure!(!t.is_empty(), "「{dn}」还没有 ssh 目标");
    Ok(t)
}
fn check_unique_target(c: &Config, id: &str, tgt: &str) -> Res<()> {
    if let Some(ex) = c
        .hosts
        .iter()
        .find(|h| h.id != id && h.ssh_target.trim() == tgt)
    {
        let dn = &ex.display_name;
        bail!("已经有一台主机用这个 ssh 目标：{dn}");
    }
    Ok(())
}
fn check_instance_data_dir(c: &Config, h: &Host, next: Option<&Path>) -> Res<()> {
    let blk = !h.builtin
        && h.data_dir.as_deref().is_some_and(Path::is_absolute)
        && h.data_dir.as_deref() != next
        && c.instances.iter().any(|i| i.host_id == h.id);
    if blk {
        bail!("这台主机仍有实例，修改数据目录会丢失停机查证所需的运行记录。请先删除这些实例，再修改数据目录。");
    }
    Ok(())
}
fn sview(s: &LauncherSettings) -> Value {
    merge_json(s, [("proxy_status", proxy::status())])
}
async fn host_install_busy(s: S<'_>, id: &str) -> bool {
    s.tasks()
        .await
        .values()
        .any(|t| t.host_id == id && t.holds_install_slot())
}
#[tauri::command]
pub fn list_hosts(state: State<'_, AppState>) -> Res<Vec<Value>> {
    let c = state.cfg();
    Ok(c.hosts
        .iter()
        .map(|h| {
            merge_json(
                h,
                [
                    ("status", json!(state.host_status(&h.id))),
                    ("auto_connect", json!(!c.paused_host_checks.contains(&h.id))),
                ],
            )
        })
        .collect())
}
#[tauri::command]
pub fn create_host(state: State<'_, AppState>, input: HostInput) -> Res<Host> {
    let host = Host {
        id: new_id("host"),
        display_name: check_name(&input.display_name, "主机的显示名不能为空")?,
        ssh_target: check_target(&input.ssh_target)?,
        registry: clean(input.registry),
        extra_env: input.extra_env,
        data_dir: clean(input.data_dir).map(PathBuf::from),
        ..Default::default()
    };
    state.commit(|c| {
        check_unique_target(c, &host.id, &host.ssh_target)?;
        c.hosts.push(host.clone());
        Ok(host)
    })
}
#[tauri::command]
pub async fn update_host(state: State<'_, AppState>, id: String, input: HostInput) -> Res<Host> {
    let _lc = lock_lifecycle(&state).await?;
    let name = check_name(&input.display_name, "主机的显示名不能为空")?;
    let busy = host_install_busy(&state, &id).await;
    let mut c = state.cfg();
    let pos = c.host_pos(&id)?;
    let old = &c.hosts[pos];
    let mut up = old.clone();
    (up.display_name, up.registry, up.extra_env) = (name, clean(input.registry), input.extra_env);
    if !old.builtin {
        up.ssh_target = check_target(&input.ssh_target)?;
        up.data_dir = clean(input.data_dir).map(PathBuf::from);
    }
    if up.ssh_target != old.ssh_target {
        check_unique_target(&c, &id, &up.ssh_target)?;
        let rep = ssh::is_multiplex_option_repair(&old.ssh_target, &up.ssh_target);
        let has_res = c.versions.iter().any(|v| v.host_id == id)
            || c.homes.iter().any(|h| h.host_id == id)
            || c.instances.iter().any(|i| i.host_id == id)
            || old.toolchain.node.is_some()
            || old.toolchain.pnpm.is_some()
            || old.toolchain_overrides.node.is_some()
            || old.toolchain_overrides.pnpm.is_some();
        if busy || (has_res && !rep) {
            bail!("这台主机已有资源或正在安装。请为新的 SSH 目标添加一台主机。");
        }
    }
    let ch = !old.same_connection_settings(&up);
    ensure!(!(busy && ch), "安装进行中，暂时不能修改主机的连接设置。");
    check_instance_data_dir(&c, old, up.data_dir.as_deref())?;
    commit(&state.config_path, &mut c, |n| {
        n.hosts[pos] = up.clone();
        Ok(())
    })?;
    if ch {
        state.forget_host_status(&id);
        forget_host_env(&id);
    }
    Ok(up)
}
async fn delete_host_core(s: S<'_>, id: &str) -> Res<()> {
    let _lc = lock_lifecycle(s).await?;
    ensure!(
        !host_install_busy(s, id).await,
        "安装进行中，暂时不能删除该主机。"
    );
    s.commit(|c| {
        let pos = c.host_pos(id)?;
        ensure!(!c.hosts[pos].builtin, "本机是内置的，不能删除");
        c.hosts.remove(pos);
        c.paused_host_checks.remove(id);
        let clear = c
            .settings
            .last_instance_id
            .as_ref()
            .is_some_and(|l| c.instances.iter().any(|i| &i.id == l && i.host_id == id));
        if clear {
            c.settings.last_instance_id = None;
        }
        c.instances.retain(|i| i.host_id != id);
        c.homes.retain(|h| h.host_id != id);
        c.versions.retain(|v| v.host_id != id);
        Ok(())
    })?;
    process::release_host_runs(s, id).await;
    crate::tunnel::withdraw_host(s, id).await;
    forget_host_env(id);
    s.forget_host_status(id);
    Ok(())
}
#[tauri::command]
pub async fn delete_host(app: AppHandle, state: State<'_, AppState>, id: String) -> Res<()> {
    delete_host_core(&state, &id).await?;
    crate::tray::rebuild_tray_menu(&app).await;
    Ok(())
}
#[tauri::command]
pub async fn test_host_connection(state: State<'_, AppState>, id: String) -> Res<ConnectionTest> {
    let r = probe_host(&state, &id, true).await?;
    r.ok_or_else(|| "连接检测没有启动".into())
}
async fn run_probe(
    s: S<'_>,
    id: &str,
    host: &Host,
    tgt: &RemoteHost,
    p: &std::sync::Arc<crate::Probe>,
    manual: bool,
) -> Res<ConnectionTest> {
    let _g = p.gate.lock().await;
    ensure!(
        s.connections.is_current(id, p),
        "主机连接设置已更新，请重新测试。"
    );
    if s.host_status(id).is_none() {
        s.set_host_status(id, HostStatus::connecting());
    }
    let conf = host.data_dir.as_ref().map(|d| d.to_string_lossy());
    let r = s.rem(tgt);
    let test = if manual || conf.is_none() {
        r.connection_test(conf.as_deref()).await
    } else {
        r.probe_connection().await
    };
    let _lc = lock_lifecycle(s).await?;
    ensure!(
        s.connections.is_current(id, p),
        "主机连接设置已更新，请重新测试。"
    );
    ensure!(
        manual || !s.cfg().paused_host_checks.contains(id),
        "机器已停用"
    );
    let mut c = s.cfg();
    let cur = resolve_host(&c, Some(&host.id))?;
    ensure!(
        host.same_connection_settings(cur),
        "主机连接设置或状态已更新，请重新测试。"
    );
    let st = if test.ok {
        HostStatus::reachable()
    } else {
        HostStatus::unreachable(test.message.clone().unwrap_or_default())
    };
    s.set_host_status(&host.id, st);
    if test.ok {
        let dir = test
            .data_dir
            .as_deref()
            .map(Path::new)
            .filter(|d| cur.data_dir.as_deref() != Some(*d));
        if let Some(d) = dir {
            check_instance_data_dir(&c, cur, Some(d))?;
            commit(&s.config_path, &mut c, |n| {
                n.host_mut(&host.id)?.data_dir = Some(d.into());
                Ok(())
            })?;
        }
    }
    Ok(test)
}
async fn probe_host(s: S<'_>, id: &str, manual: bool) -> Res<Option<ConnectionTest>> {
    let (host, tgt, probe) = {
        let c = s.cfg();
        let h = resolve_host(&c, Some(id))?.clone();
        ensure!(!h.builtin, "本机就在这台 Mac 上，不需要测试连接");
        if !manual && c.paused_host_checks.contains(id) {
            return Ok(None);
        }
        let t = RemoteHost::of(&h, &s.data_dir).map_err(|e| {
            if !manual {
                s.set_host_status(id, HostStatus::unreachable(e.message.clone()));
            }
            e.message
        })?;
        let Some(p) = s.connections.begin(id, manual) else {
            return Ok(None);
        };
        (h, t, p)
    };
    let res = probe
        .result
        .get_or_init(|| run_probe(s, id, &host, &tgt, &probe, manual))
        .await
        .clone();
    s.connections.finish(id, &probe);
    res.map(Some)
}
#[tauri::command]
pub async fn set_host_auto_connect(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Res<()> {
    let _lc = lock_lifecycle(&state).await?;
    {
        let mut c = state.cfg();
        ensure!(!resolve_host(&c, Some(&id))?.builtin, "本机不需要自动检测");
        if enabled != c.paused_host_checks.contains(&id) {
            return Ok(());
        }
        commit(&state.config_path, &mut c, |n| {
            if enabled {
                n.paused_host_checks.remove(&id);
            } else {
                n.paused_host_checks.insert(id.clone());
            }
            Ok(())
        })?;
        if enabled {
            state.connections.resume(&id);
        }
    }
    drop(_lc);
    let _ = app.emit("host://status", ());
    crate::tray::rebuild_tray_menu(&app).await;
    if enabled {
        tauri::async_runtime::spawn(run_auto_probe(app, id));
    }
    Ok(())
}
async fn run_auto_probe<R: Runtime>(app: AppHandle<R>, id: String) {
    let s = app.state::<AppState>();
    let was = s
        .host_status(&id)
        .is_some_and(|st| st.state == HostState::Reachable);
    let res = probe_host(&s, &id, false).await;
    if !matches!(res, Ok(None)) {
        let _ = app.emit("host://status", ());
    }
    if !was && matches!(res, Ok(Some(t)) if t.ok) {
        process::scan_remote_host(&app, &id).await;
    }
}
pub(crate) async fn watch_host_connections<R: Runtime>(app: &AppHandle<R>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let s = app.state::<AppState>();
        let due: Vec<_> = {
            let c = s.cfg();
            c.hosts
                .iter()
                .filter(|h| {
                    !h.builtin && !c.paused_host_checks.contains(&h.id) && s.connections.due(&h.id)
                })
                .map(|h| h.id.clone())
                .collect()
        };
        for id in due {
            tauri::async_runtime::spawn(run_auto_probe(app.clone(), id));
        }
    }
}
#[tauri::command]
pub fn list_ssh_aliases() -> Res<Vec<SshAlias>> {
    ssh::ssh_aliases()
}
#[tauri::command]
pub async fn list_homes(
    state: State<'_, AppState>,
    host_id: Option<String>,
    registered_only: Option<bool>,
) -> Res<Vec<DshHome>> {
    let hid = host_id.as_deref();
    if !registered_only.unwrap_or(false) {
        let (host, tgt) = env_host(&state, hid)?;
        if let EnvHost::Remote(t) = tgt {
            let uid = user_dsh_home_id(&host);
            let known = state
                .cfg()
                .homes
                .iter()
                .any(|x| x.host_id == host.id && x.id == uid);
            if !known {
                let _ = adopt_user_dsh_home(&state, &host, &t).await;
            }
        }
    }
    let c = state.cfg();
    let h = resolve_host(&c, hid)?;
    Ok(c.homes
        .iter()
        .filter(|x| x.host_id == h.id)
        .cloned()
        .collect())
}
async fn adopt_user_dsh_home(s: S<'_>, host: &Host, tgt: &RemoteHost) -> Res<()> {
    let ans = s.rem(tgt).user_home().await.map_err(ser)?;
    if !ans.exists || ans.dsh_home.is_empty() {
        return Ok(());
    }
    let hm = DshHome {
        id: user_dsh_home_id(host),
        name: USER_DSH_HOME_NAME.into(),
        path: ans.dsh_home.into(),
        host_id: host.id.clone(),
    };
    let _lc = lock_lifecycle(s).await?;
    let mut c = s.cfg();
    let cur = resolve_host(&c, Some(&host.id))?;
    ensure!(
        host.same_connection_settings(cur),
        "主机连接设置已更新，请重新读取 DSH_HOME。"
    );
    if c.homes
        .iter()
        .any(|h| h.host_id == host.id && host.paths_equal(&h.path, &hm.path))
    {
        return Ok(());
    }
    commit(&s.config_path, &mut c, |n| {
        n.homes.push(hm);
        Ok(())
    })
}
#[tauri::command]
pub async fn create_home(
    state: State<'_, AppState>,
    name: String,
    path: String,
    host_id: Option<String>,
) -> Res<DshHome> {
    let name = check_name(&name, "名称不能为空")?;
    let _lc = lock_lifecycle(&state).await?;
    let (host, tgt) = env_host(&state, host_id.as_deref())?;
    let path = match tgt {
        EnvHost::Local => {
            let p = normalize_dir_path(&path)?;
            fs::create_dir_all(&p).map_err(err("创建目录失败"))?;
            p
        }
        EnvHost::Remote(t) => state
            .rem(&t)
            .ensure_home_path(&path)
            .await
            .map_err(ser)?
            .into(),
    };
    let mut c = state.cfg();
    if let Some(ex) = c
        .homes
        .iter()
        .find(|h| h.host_id == host.id && host.paths_equal(&h.path, &path))
    {
        return Ok(ex.clone());
    }
    let home = DshHome {
        id: new_id("h"),
        name,
        path,
        host_id: host.id,
    };
    commit(&state.config_path, &mut c, |n| {
        n.homes.push(home.clone());
        Ok(home)
    })
}
#[tauri::command]
pub fn default_dedicated_home_path(
    state: State<'_, AppState>,
    name: String,
    host_id: Option<String>,
) -> Res<String> {
    let c = state.cfg();
    let p = resolve_host(&c, host_id.as_deref())?.dedicated_home_path(&state.data_dir, &name)?;
    Ok(txt(&p))
}
#[tauri::command]
pub async fn remove_home(
    state: State<'_, AppState>,
    id: String,
    host_id: Option<String>,
) -> Res<()> {
    let _lc = lock_lifecycle(&state).await?;
    state.commit(|c| {
        let hid = resolve_host(c, host_id.as_deref())?.id.clone();
        ensure!(
            !c.instances.iter().any(|i| i.home_id == id),
            "该 DSH_HOME 仍被实例引用，无法删除"
        );
        let n = c.homes.len();
        c.homes.retain(|h| !(h.id == id && h.host_id == hid));
        ensure!(c.homes.len() < n, "该主机下没有这个 DSH_HOME");
        Ok(())
    })
}
fn same_home_for_removal(h: &Host, a: &Path, b: &Path) -> bool {
    if h.paths_equal(a, b) {
        return true;
    }
    #[cfg(unix)]
    if h.builtin {
        use std::os::unix::fs::MetadataExt;
        return matches!((fs::metadata(a), fs::metadata(b)), (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino());
    }
    false
}
fn dedicated_home_users<'a>(
    c: &'a Config,
    h: &'a Host,
    vid: &'a str,
    ded: &'a Path,
) -> Vec<String> {
    let mut out = vec![];
    for i in &c.instances {
        if i.host_id == h.id && i.version_id != vid {
            let hit = c.homes.iter().any(|x| {
                x.host_id == h.id && x.id == i.home_id && same_home_for_removal(h, &x.path, ded)
            });
            if hit {
                out.push(i.name.clone());
            }
        }
    }
    out
}
#[tauri::command]
pub async fn list_versions(state: State<'_, AppState>, host_id: Option<String>) -> Res<Vec<Value>> {
    let hm = pathlink::home_dir().ok();
    list_versions_at(&state, host_id.as_deref(), hm.as_deref()).await
}
async fn list_versions_at(s: S<'_>, host_id: Option<&str>, home: Option<&Path>) -> Res<Vec<Value>> {
    let (host, dd, mut rows) = {
        let c = s.cfg();
        let h = resolve_host(&c, host_id)?.clone();
        let dd = h.data_dir(&s.data_dir)?;
        let rows: Vec<_> = c
            .versions
            .iter()
            .filter(|v| v.host_id == h.id)
            .map(|v| {
                let ded = dedicated_home_path(&dd, &v.version);
                let users = dedicated_home_users(&c, &h, &v.id, &ded);
                (v.clone(), txt(&ded), users)
            })
            .collect();
        (h, dd, rows)
    };
    let mut flags = vec![(false, false); rows.len()];
    if host.builtin {
        let dirs: Vec<&Path> = rows.iter().map(|(v, _, _)| v.dir.as_path()).collect();
        let linked = home.and_then(|h| pathlink::linked_to(&pathlink::inspect(h), &dirs));
        for ((v, _, _), f) in rows.iter().zip(&mut flags) {
            *f = (
                version_bin_ready(&v.dir),
                linked.as_deref().is_some_and(|l| paths_equal(&v.dir, l)),
            );
        }
    } else {
        let tgt = remote_of(&host, &s.data_dir)?;
        let ks: Vec<_> = rows.iter().map(|(v, _, _)| txt(&v.dir)).collect();
        let refs: Vec<&str> = ks.iter().map(String::as_str).collect();
        let on = s
            .rem(&tgt)
            .installed_versions(&txt(&dd.join("versions")), &refs)
            .await
            .map_err(ser)?;
        let linked = matches!(on.link.state.as_str(), "symlink" | "script")
            .then(|| PathBuf::from(&on.link.target));
        for ((v, _, _), f) in rows.iter_mut().zip(&mut flags) {
            if let Some(m) = on.versions.iter().find(|m| m.name == v.version) {
                (v.dir, f.0) = (m.dir.clone().into(), m.bin_ready);
            }
            f.1 = linked.as_deref().is_some_and(|l| {
                host.paths_equal(&v.dir, l)
                    || l.strip_prefix(&v.dir)
                        .is_ok_and(|r| !r.as_os_str().is_empty())
            });
        }
    }
    Ok(rows
        .into_iter()
        .zip(flags)
        .map(|((v, ded, users), (bin_ready, path_linked))| {
            json!({
                "id": v.id, "version": v.version, "dir": v.dir, "dedicated_home": ded,
                "dedicated_home_users": users, "host_id": v.host_id,
                "bin_ready": bin_ready, "path_linked": path_linked,
            })
        })
        .collect())
}
#[tauri::command]
pub async fn set_version_path_link(
    state: State<'_, AppState>,
    id: Option<String>,
    host_id: Option<String>,
) -> Res<()> {
    let hm = pathlink::home_dir().ok();
    set_path_link_at(&state, hm.as_deref(), id, host_id.as_deref()).await
}
async fn set_path_link_at(
    s: S<'_>,
    home: Option<&Path>,
    id: Option<String>,
    host_id: Option<&str>,
) -> Res<()> {
    let _lc = lock_lifecycle(s).await?;
    let (host, vers) = {
        let c = s.cfg();
        let h = resolve_host(&c, host_id)?.clone();
        let vs: Vec<_> = c
            .versions
            .iter()
            .filter(|v| v.host_id == h.id)
            .cloned()
            .collect();
        (h, vs)
    };
    let ver = match &id {
        Some(id) => Some(vers.iter().find(|v| &v.id == id).ok_or("版本不存在")?),
        None => None,
    };
    if host.builtin {
        if let Some(v) = ver {
            let vv = &v.version;
            ensure!(
                version_bin_ready(&v.dir),
                "DSH {vv} 的启动文件不在，先把它装好再登记"
            );
        }
        let h = home.ok_or("读不到本机的 HOME，无法定位 ~/.local/bin")?;
        let ps: Vec<&Path> = vers.iter().map(|v| v.dir.as_path()).collect();
        return match ver {
            Some(v) => pathlink::register(h, &v.dir, &ps),
            None => pathlink::unregister(h, &ps),
        };
    }
    let tgt = remote_of(&host, &s.data_dir)?;
    let ds: Vec<_> = vers.iter().map(|v| txt(&v.dir)).collect();
    let refs: Vec<&str> = ds.iter().map(String::as_str).collect();
    let dir = ver.map(|v| txt(&v.dir));
    let act = if ver.is_some() {
        "register"
    } else {
        "unregister"
    };
    s.rem(&tgt)
        .path_link(act, dir.as_deref(), &refs)
        .await
        .map_err(ser)
}
pub fn versions_source(h: &Host) -> VersionsSource {
    match (h.builtin, clean(h.registry.clone())) {
        (false, Some(registry)) => VersionsSource::Remote { registry },
        (true, registry) => VersionsSource::Local { registry },
        (false, None) => VersionsSource::Local { registry: None },
    }
}
fn versions_from_npm(listings: serde_json::Value) -> Res<Vec<RemoteVersion>> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Vers {
        List(Vec<String>),
        Map(BTreeMap<String, serde_json::Value>),
    }
    #[derive(serde::Deserialize)]
    struct N {
        versions: Vers,
        #[serde(default)]
        time: BTreeMap<String, serde_json::Value>,
    }
    let v = match listings {
        serde_json::Value::Array(mut a) if a.len() == 1 => a.remove(0),
        o => o,
    };
    let N { versions, mut time } =
        serde_json::from_value(v).map_err(err("解析 npm 版本列表失败"))?;
    let list: Vec<String> = match versions {
        Vers::List(l) => l,
        Vers::Map(m) => m.into_keys().collect(),
    };
    let out = list
        .into_iter()
        .map(|version| {
            let released_at = time
                .remove(&version)
                .and_then(|x| x.as_str().map(str::to_owned));
            RemoteVersion {
                version,
                released_at,
                source: None,
            }
        })
        .collect();
    Ok(out)
}
const DEFAULT_NPM_REGISTRY: &str = "https://registry.npmjs.org";
const NPM_CACHE_TTL: Duration = Duration::from_secs(60);
type NpmVerCache = HashMap<String, (Vec<String>, Instant)>;
static NPM_VER_CACHE: LazyLock<Mutex<NpmVerCache>> = LazyLock::new(Default::default);
fn npmrc_registry_and_auth(reg: Option<&str>) -> Option<String> {
    let raw = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|h| fs::read_to_string(h.join(".npmrc")).ok());
    let mut cfg_reg = None;
    let mut scoped_reg = None;
    let mut has_auth = false;
    if let Some(text) = raw {
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let (k, v) = (k.trim(), v.trim().trim_matches(['"', '\'']));
                if k == "@deepseek-ai:registry" && !v.is_empty() {
                    scoped_reg = Some(v.to_string());
                } else if k == "registry" && !v.is_empty() {
                    cfg_reg = Some(v.to_string());
                } else if k.contains(":_auth")
                    || k == "_auth"
                    || k == "_authToken"
                    || k.ends_with(":_authToken")
                {
                    has_auth = true;
                }
            }
        }
    }
    let chosen = reg
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(scoped_reg)
        .or(cfg_reg)
        .unwrap_or_else(|| DEFAULT_NPM_REGISTRY.to_string());
    if has_auth && chosen != DEFAULT_NPM_REGISTRY {
        return None;
    }
    Some(chosen.trim_end_matches('/').to_string())
}
fn cache_npm_versions(reg: Option<&str>, vers: &[RemoteVersion]) {
    let key = reg.unwrap_or("").trim().trim_end_matches('/').to_string();
    let names = vers.iter().map(|v| v.version.clone()).collect();
    NPM_VER_CACHE
        .lock()
        .unwrap()
        .insert(key, (names, Instant::now()));
}
async fn fetch_npm_versions_http(reg: Option<&str>) -> Option<Vec<RemoteVersion>> {
    let base = npmrc_registry_and_auth(reg)?;
    let url = format!("{base}/@deepseek-ai%2Fdsh");
    let cli = crate::native::http_client(15).ok()?;
    let resp = cli
        .get(&url)
        .header(
            reqwest::header::ACCEPT,
            "application/vnd.npm.install-v1+json, application/json;q=0.9",
        )
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = crate::native::read_body(resp, 16 * 1024 * 1024, "npm 响应过大")
        .await
        .ok()?;
    let doc: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let vers = doc.get("versions")?.as_object()?;
    let time = doc.get("time").and_then(|v| v.as_object());
    let out: Vec<RemoteVersion> = vers
        .keys()
        .map(|version| RemoteVersion {
            released_at: time
                .and_then(|t| t.get(version))
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            version: version.clone(),
            source: None,
        })
        .collect();
    Some(out)
}
pub(crate) async fn local_npm_has_version(s: S<'_>, ver: &str, reg: Option<&str>) -> Res<bool> {
    let key = reg.unwrap_or("").trim().trim_end_matches('/').to_string();
    if let Some((names, at)) = NPM_VER_CACHE.lock().unwrap().get(&key) {
        if at.elapsed() < NPM_CACHE_TTL {
            return Ok(names.iter().any(|p| p == ver));
        }
    }
    if let Some(vs) = fetch_npm_versions_http(reg).await {
        cache_npm_versions(reg, &vs);
        return Ok(vs.iter().any(|v| v.version == ver));
    }
    let list = run_npm_view(s, &["versions"], reg).await?;
    let names = npm_version_list(&list)?;
    let found = names.iter().any(|p| p == ver);
    NPM_VER_CACHE
        .lock()
        .unwrap()
        .insert(key, (names, Instant::now()));
    Ok(found)
}
#[tauri::command]
pub async fn fetch_available_versions(
    state: State<'_, AppState>,
    host_id: Option<String>,
) -> Res<Vec<RemoteVersion>> {
    let host = resolve_host(&state.cfg(), host_id.as_deref())?.clone();
    match versions_source(&host) {
        VersionsSource::Local { registry } => {
            let reg = registry.or_else(registry_mirror);
            if let Some(out) = fetch_npm_versions_http(reg.as_deref()).await {
                cache_npm_versions(reg.as_deref(), &out);
                return Ok(out);
            }
            let json = run_npm_view(&state, &["versions", "time"], reg.as_deref()).await?;
            let list: serde_json::Value =
                serde_json::from_str(&json).map_err(err("解析 npm 版本列表失败"))?;
            let out = versions_from_npm(list)?;
            cache_npm_versions(reg.as_deref(), &out);
            Ok(out)
        }
        VersionsSource::Remote { registry } => {
            let tgt = remote_of(&host, &state.data_dir)?;
            let list = state
                .rem(&tgt)
                .available_versions(&registry)
                .await
                .map_err(ser)?;
            versions_from_npm(list)
        }
    }
}
#[tauri::command]
pub async fn fetch_github_versions() -> Res<Vec<RemoteVersion>> {
    let url = crate::native::github_api_url(&format!("/repos/{DSH_REPO}/releases?per_page=100"));
    let res = crate::native::fetch_json(&url, 8 * 1024 * 1024)
        .await
        .map(|d| parse_github_releases(&d));
    if let Err(e) = &res {
        crate::log_warn!("获取 GitHub dsh-v* 标签失败，忽略: {e}");
    }
    res
}
fn parse_github_releases(doc: &serde_json::Value) -> Vec<RemoteVersion> {
    let mut out = vec![];
    for r in doc.as_array().into_iter().flatten() {
        if r["draft"].as_bool().unwrap_or(false) {
            continue;
        }
        let Some(tag) = r["tag_name"].as_str() else {
            continue;
        };
        let Some(ver) = tag.strip_prefix("dsh-v") else {
            continue;
        };
        if !crate::tasks::valid_version_string(ver) {
            crate::log_warn!("忽略格式异常的 GitHub 标签: {tag}");
            continue;
        }
        let released_at = r["published_at"].as_str().map(String::from);
        out.push(RemoteVersion {
            version: ver.into(),
            released_at,
            source: Some("github".into()),
        });
    }
    out
}
pub(crate) async fn run_npm_view(s: S<'_>, fields: &[&str], reg: Option<&str>) -> Res<String> {
    let mut cmd = local_npm_command(s).await?;
    proxy::apply_to_command(&mut cmd)?;
    cmd.args(["view", "@deepseek-ai/dsh"])
        .args(fields)
        .arg("--json");
    if let Some(r) = reg {
        cmd.args(["--registry", r]);
    }
    let r = cmd.kill_on_drop(true).output().await;
    let out = r.map_err(err("npm 执行失败"))?;
    let se = lossy(&out.stderr);
    ensure!(out.status.success(), "npm view 失败: {se}");
    Ok(lossy(&out.stdout))
}
pub(crate) fn npm_version_list(raw: &str) -> Res<Vec<String>> {
    serde_json::from_str(raw).map_err(err("解析版本列表失败"))
}
#[tauri::command]
pub async fn remove_version(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    host_id: Option<String>,
    expected_dedicated_home: Option<String>,
    keep_dedicated_home: Option<bool>,
) -> Res<()> {
    let exp = expected_dedicated_home.as_deref();
    remove_version_in(
        &app,
        &state,
        &id,
        host_id.as_deref(),
        exp,
        keep_dedicated_home.unwrap_or(false),
    )
    .await
}
async fn remove_version_in<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    id: &str,
    host_id: Option<&str>,
    exp_home: Option<&str>,
    keep_home: bool,
) -> Res<()> {
    let _lc = lock_lifecycle(s).await?;
    let (host, dd, ver, vdirs, iids, home) = {
        let c = s.cfg();
        let h = resolve_host(&c, host_id)?.clone();
        let dd = h.data_dir(&s.data_dir)?;
        let v = c
            .versions
            .iter()
            .find(|v| v.id == id && v.host_id == h.id)
            .cloned()
            .ok_or("版本不存在")?;
        let ded = dedicated_home_path(&dd, &v.version);
        if exp_home.is_some_and(|e| Path::new(e) != ded) {
            bail!("版本的专属数据目录路径已改变，请刷新列表后重新确认删除。");
        }
        let hm = (!keep_home && dedicated_home_users(&c, &h, id, &ded).is_empty()).then_some(ded);
        let vdirs: Vec<String> = c
            .versions
            .iter()
            .filter(|x| x.host_id == h.id)
            .map(|x| txt(&x.dir))
            .collect();
        let iids: Vec<_> = c
            .instances
            .iter()
            .filter(|i| i.host_id == h.id && i.version_id == id)
            .map(|i| i.id.clone())
            .collect();
        (h, dd, v, vdirs, iids, hm)
    };
    let conflict = s.tasks().await.values().any(|t| {
        t.holds_install_slot()
            && t.host_id == host.id
            && (t.version == ver.version
                || home
                    .as_ref()
                    .zip(t.reserved_home_path.as_ref())
                    .is_some_and(|(a, b)| same_home_for_removal(&host, a, b)))
    });
    if conflict {
        bail!("有安装任务正在使用这个版本或 DSH_HOME，请等安装任务结束后再删除版本。");
    }
    for iid in &iids {
        let r = process::stop_instance_for_removal(app, s, &host.id, iid).await;
        r.map_err(|e| format!("无法确认实例 {iid} 已停止，保留版本记录：{e}"))?;
    }
    let paths: Vec<&Path> = std::iter::once(ver.dir.as_path())
        .chain(home.as_deref())
        .collect();
    if host.builtin {
        if let Ok(hm) = pathlink::home_dir() {
            pathlink::unlink_version(&hm, &ver.dir)
                .map_err(err2("撤销 dsh 登记失败，保留版本记录，可重试"))?;
        }
        for p in &paths {
            match fs::remove_dir_all(p) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => bail!(
                    "删除版本未完成，保留版本记录，可重试：删除目录 {} 失败: {e}",
                    p.display()
                ),
            }
        }
    } else {
        if let Some(p) = paths.iter().find(|p| !crate::tasks::inside(&dd, p)) {
            let (d1, d2) = (dd.display(), p.display());
            bail!("拒绝删除远端启动器数据目录 {d1} 之外的路径 {d2}");
        }
        let (tgt, d) = (remote_of(&host, &s.data_dir)?, txt(&ver.dir));
        let refs: Vec<&str> = vdirs.iter().map(String::as_str).collect();
        let r = s.rem(&tgt).path_link("unlink", Some(&d), &refs).await;
        r.map_err(|e| {
            format!(
                "撤销 dsh 登记失败，保留版本记录，可重试：删除远端版本 {d} 的 dsh 登记失败：{e}"
            )
        })?;
        for p in &paths {
            let ps = txt(p);
            let r = s.rem(&tgt).remove_dir(&ps).await;
            r.map_err(|e| {
                format!("删除版本未完成，保留版本记录，可重试：删除远端目录 {ps} 失败：{e}")
            })?;
        }
    }
    let res = s.commit(|c| {
        c.instances.retain(|i| !iids.contains(&i.id));
        if c.settings
            .last_instance_id
            .as_ref()
            .is_some_and(|i| iids.contains(i))
        {
            c.settings.last_instance_id = None;
        }
        c.versions
            .retain(|v| v.id != ver.id || v.host_id != host.id);
        if let Some(p) = &home {
            c.homes
                .retain(|h| h.host_id != host.id || !host.paths_equal(&h.path, p));
        }
        Ok(())
    });
    res.map_err(err2("目录已清理，但保存版本删除结果失败，可重试"))?;
    drop(_lc);
    crate::tray::rebuild_tray_menu(app).await;
    Ok(())
}
#[tauri::command]
pub fn list_instances(
    state: State<'_, AppState>,
    host_id: Option<String>,
    all_hosts: Option<bool>,
) -> Res<Vec<Value>> {
    let c = state.cfg();
    let host = (!all_hosts.unwrap_or(false))
        .then(|| resolve_host(&c, host_id.as_deref()))
        .transpose()?;
    Ok(c.instances
        .iter()
        .filter(|i| host.is_none_or(|h| i.host_id == h.id))
        .map(|i| {
            let vn = c
                .versions
                .iter()
                .find(|v| v.id == i.version_id && v.host_id == i.host_id)
                .map(|v| v.version.as_str());
            let la = crate::launch_address::LaunchAddressSelection::from_instance(
                i,
                c.host(Some(i.host_id.as_str()))
                    .or_else(|_| resolve_host(&c, None))
                    .expect("host exists"),
            )
            .storage()
            .0;
            merge_json(
                i,
                [
                    ("version_name", json!(vn)),
                    ("launch_address_mode", json!(la)),
                ],
            )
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
) -> Res<DshInstance> {
    let name = check_name(&name, "实例名称不能为空")?;
    let _lc = lock_lifecycle(&state).await?;
    let (host, ver, home) = {
        let c = state.cfg();
        let h = resolve_host(&c, host_id.as_deref())?.clone();
        ensure!(!c.has_inst_name(&h.id, &name, ""), "同名实例已存在");
        let v = c
            .versions
            .iter()
            .find(|v| v.id == version_id)
            .cloned()
            .ok_or("DSH 版本不存在")?;
        ensure!(v.host_id == h.id, "DSH 版本不属于该主机");
        let hm = c.home(&home_id)?.clone();
        ensure!(hm.host_id == h.id, "DSH_HOME 不属于该主机");
        (h, v, hm)
    };
    if !host.builtin && home.id != user_dsh_home_id(&host) {
        process::ensure_remote_web_profile_template(&state, &host, &ver, &home.path).await?;
    }
    let inst = DshInstance {
        id: new_id("i"),
        name,
        version_id,
        home_id: home_id.clone(),
        host_id: host.id,
        env_overrides: Default::default(),
        default_profile: None,
        last_profile: None,
        port: None,
        launch_address_mode: crate::launch_address::LaunchAddressSelection::default_for(
            host.builtin,
        )
        .storage()
        .0,
        launch_address_value: None,
    };
    state.commit(|c| {
        ensure!(
            !c.has_inst_name(&inst.host_id, &inst.name, ""),
            "同名实例已存在"
        );
        let has = c
            .homes
            .iter()
            .any(|h| h.id == home_id && h.host_id == inst.host_id);
        ensure!(has, "DSH_HOME 不存在");
        c.instances.push(inst.clone());
        Ok(inst)
    })
}
#[tauri::command]
pub async fn delete_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    host_id: Option<String>,
) -> Res<()> {
    delete_instance_in(&app, &state, &id, host_id.as_deref()).await
}
async fn delete_instance_in<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    id: &str,
    host_id: Option<&str>,
) -> Res<()> {
    let _lc = lock_lifecycle(s).await?;
    let hid = {
        let c = s.cfg();
        let h = resolve_host(&c, host_id)?;
        c.inst_pos(id, &h.id)?;
        h.id.clone()
    };
    let r = process::stop_instance_for_removal(app, s, &hid, id).await;
    r.map_err(err2("无法确认实例已停止，保留实例记录"))?;
    s.commit(|c| {
        let pos = c.inst_pos(id, &hid)?;
        c.instances.remove(pos);
        if c.settings.last_instance_id.as_deref() == Some(id) {
            c.settings.last_instance_id = None;
        }
        Ok(())
    })?;
    drop(_lc);
    crate::tray::rebuild_tray_menu(app).await;
    Ok(())
}
#[tauri::command]
pub async fn update_instance(
    state: State<'_, AppState>,
    mut input: DshInstance,
    host_id: Option<String>,
) -> Res<DshInstance> {
    input.name = check_name(&input.name, "实例名称不能为空")?;
    let _lc = lock_lifecycle(&state).await?;
    let (hid, is_local, home_ch) = {
        let c = state.cfg();
        let (h, pos) = validate_inst_update(&c, &input, host_id.as_deref())?;
        (
            h.id.clone(),
            h.builtin,
            c.instances[pos].home_id != input.home_id,
        )
    };
    (input.host_id, input.port) = (hid, input.port.filter(|p| *p > 0));
    let sel = crate::launch_address::LaunchAddressSelection::from_mode(
        input.launch_address_mode.as_deref(),
        is_local,
    );
    (input.launch_address_mode, input.launch_address_value) = sel.storage();
    let (la_ch, port_ch) = {
        let c = state.cfg();
        let old = c.instances.iter().find(|i| i.id == input.id);
        old.map(|o| {
            (
                o.launch_address_mode != input.launch_address_mode
                    || o.launch_address_value != input.launch_address_value,
                o.port != input.port,
            )
        })
        .unwrap_or((false, false))
    };
    if home_ch || la_ch || port_ch {
        let mut parts: Vec<&str> = Vec::new();
        if home_ch {
            parts.push("DSH_HOME");
        }
        if la_ch {
            parts.push("启动地址");
        }
        if port_ch {
            parts.push("监听端口");
        }
        let field = parts.join("和");
        process::ensure_instance_rebindable_for(&state, &input.id, &field).await?;
    }
    state.commit(|c| {
        let (_, pos) = validate_inst_update(c, &input, host_id.as_deref())?;
        c.instances[pos] = input.clone();
        Ok(input)
    })
}
fn validate_inst_update<'a>(
    c: &'a Config,
    up: &DshInstance,
    hid: Option<&str>,
) -> Res<(&'a Host, usize)> {
    let h = resolve_host(c, hid)?;
    let pos = c.inst_pos(&up.id, &h.id)?;
    ensure!(!c.has_inst_name(&h.id, &up.name, &up.id), "同名实例已存在");
    let has_v = c
        .versions
        .iter()
        .any(|v| v.id == up.version_id && v.host_id == h.id);
    ensure!(has_v, "该主机没有这个 DSH 版本");
    let has_h = c
        .homes
        .iter()
        .any(|x| x.id == up.home_id && x.host_id == h.id);
    ensure!(has_h, "该主机没有这个 DSH_HOME");
    Ok((h, pos))
}
struct HomeOn<'a>(S<'a>, DshHome, Option<RemoteHost>);
impl<'a> HomeOn<'a> {
    fn of(s: S<'a>, home_id: &str) -> Res<Self> {
        let home = s.cfg().home(home_id)?.clone();
        let rem = match env_host(s, Some(&home.host_id))?.1 {
            EnvHost::Local => None,
            EnvHost::Remote(t) => Some(t),
        };
        Ok(Self(s, home, rem))
    }
    async fn ensure_mutable(&self, name: &str) -> Res<()> {
        let has_i = self
            .0
            .cfg()
            .instances
            .iter()
            .any(|i| i.home_id == self.1.id);
        let scan = self.2.is_some()
            && has_i
            && self.0.remote_scan.lock().unwrap().contains(&self.1.host_id);
        if scan {
            bail!("正在确认远端实例的运行状态，请稍后再修改 Profile。");
        }
        process::ensure_profile_not_running(self.0, &self.1.id, name).await
    }
    async fn transfer(&self, src: &str, dst: &str, ren: bool) -> Res<()> {
        let (f, t) = (
            profile_dir(&self.1.path, src)?,
            profile_dir(&self.1.path, dst)?,
        );
        match &self.2 {
            None => {
                ensure!(f.is_dir(), "Profile「{src}」不存在");
                ensure!(!t.exists(), "Profile「{dst}」已存在");
                if ren {
                    fs::rename(&f, &t).map_err(err("重命名 Profile 失败"))
                } else {
                    copy_dir_recursive(&f, &t).map_err(err("复制 Profile 失败"))
                }
            }
            Some(r) => {
                let (fs, ts) = (txt(&f), txt(&t));
                let res = if ren {
                    self.0.rem(r).rename_profile(&fs, &ts).await
                } else {
                    self.0.rem(r).copy_profile(&fs, &ts).await
                };
                res.map_err(ser)
            }
        }
    }
    async fn delete(&self, name: &str) -> Res<()> {
        let dir = profile_dir(&self.1.path, name)?;
        if matches!(name, "__temp__" | "node_modules") {
            bail!("「{name}」为保留名称，不能删除");
        }
        match &self.2 {
            None => match fs::remove_dir_all(&dir) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => bail!("删除 Profile 失败: {e}"),
            },
            Some(r) => self.0.rem(r).delete_profile(&txt(&dir)).await.map_err(ser),
        }
    }
}
fn list_profile_dirs(dir: &Path) -> Res<Vec<String>> {
    let fail = |e| format!("读取 Profile 目录 {} 失败: {e}", dir.display());
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(fail(e)),
    };
    fs::metadata(dir.join(".")).map_err(fail)?;
    let mut out = vec![];
    for e in rd {
        let e = e.map_err(fail)?;
        let n = e.file_name().to_string_lossy().into_owned();
        if matches!(n.as_str(), "node_modules" | "__temp__") {
            continue;
        }
        match fs::metadata(e.path()) {
            Ok(m) if m.is_dir() => out.push(n),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(fail(e)),
        }
    }
    out.sort();
    Ok(out)
}
#[tauri::command(rename_all = "snake_case")]
pub async fn list_profiles(state: State<'_, AppState>, home_id: String) -> Res<Vec<String>> {
    list_profiles_for(&state, &home_id).await
}
pub(crate) async fn list_profiles_for(s: S<'_>, home_id: &str) -> Res<Vec<String>> {
    let h = HomeOn::of(s, home_id)?;
    let dir = profiles_dir(&h.1.path);
    match &h.2 {
        None => list_profile_dirs(&dir),
        Some(r) => s.rem(r).list_profiles(&txt(&dir)).await.map_err(ser),
    }
}
#[tauri::command(rename_all = "snake_case")]
pub async fn create_profile(
    state: State<'_, AppState>,
    home_id: String,
    name: String,
) -> Res<String> {
    let name = name.trim().to_string();
    profile::validate_profile_name(&name)?;
    let _lc = lock_lifecycle(&state).await?;
    let (hpath, is_def, host, dd) = {
        let c = state.cfg();
        let hm = c.home(&home_id)?;
        let h = resolve_host(&c, Some(&hm.host_id))?.clone();
        let dd = h.data_dir(&state.data_dir)?;
        let def = hm.id == user_dsh_home_id(&h)
            || (h.builtin
                && std::env::var("HOME").is_ok_and(|x| hm.path == PathBuf::from(x).join(".dsh")));
        (hm.path.clone(), def, h, dd)
    };
    let pdir = profiles_dir(&hpath);
    if !host.builtin {
        let t = remote_of(&host, &state.data_dir)?;
        let (pd, hs) = (txt(&pdir), txt(&dd.join("homes")));
        return state
            .rem(&t)
            .create_profile(&pd, &name, &hs, is_def)
            .await
            .map_err(ser);
    }
    let dst = pdir.join(&name);
    ensure!(!dst.exists(), "Profile「{name}」已存在");
    let tpl = if !is_def && pdir.join("__temp__").is_dir() {
        pdir.join("__temp__")
    } else if !is_def && pdir.join("web").is_dir() {
        let t = pdir.join("__temp__");
        copy_dir_recursive(&pdir.join("web"), &t).map_err(err("初始化模板失败"))?;
        scrub_profile_port_pin(&t);
        t
    } else {
        let rd = fs::read_dir(dd.join("homes")).ok();
        let hit = rd.and_then(|r| {
            r.flatten()
                .map(|e| e.path().join("profiles/__temp__"))
                .find(|p| p.is_dir())
        });
        hit.ok_or("未找到可用的 Profile __temp__ 模板，请先安装至少一个 DSH 版本")?
    };
    if !pdir.is_dir() {
        fs::create_dir_all(&pdir).map_err(err("创建 profiles 目录失败"))?;
    }
    copy_dir_recursive(&tpl, &dst).map_err(err("创建 Profile 失败"))?;
    Ok(name)
}
#[tauri::command(rename_all = "snake_case")]
pub async fn copy_profile(
    state: State<'_, AppState>,
    home_id: String,
    source: String,
    name: String,
) -> Res<String> {
    let name = name.trim().to_string();
    profile::validate_profile_name(&name)?;
    let _lc = lock_lifecycle(&state).await?;
    HomeOn::of(&state, &home_id)?
        .transfer(&source, &name, false)
        .await?;
    Ok(name)
}
#[tauri::command(rename_all = "snake_case")]
pub async fn rename_profile(
    state: State<'_, AppState>,
    home_id: String,
    old_name: String,
    new_name: String,
) -> Res<String> {
    let new_name = new_name.trim().to_string();
    profile::validate_profile_name(&new_name)?;
    let _lc = lock_lifecycle(&state).await?;
    let h = HomeOn::of(&state, &home_id)?;
    h.ensure_mutable(&old_name).await?;
    h.transfer(&old_name, &new_name, true).await?;
    if let Err(e) = update_profile_refs(&state, &home_id, &old_name, Some(&new_name)) {
        if let Err(rb) = h.transfer(&new_name, &old_name, true).await {
            bail!("保存 Profile 改名失败：{e}。恢复原目录名失败：{rb}");
        }
        return Err(e);
    }
    Ok(new_name)
}
#[tauri::command(rename_all = "snake_case")]
pub async fn delete_profile(state: State<'_, AppState>, home_id: String, name: String) -> Res<()> {
    let _lc = lock_lifecycle(&state).await?;
    let h = HomeOn::of(&state, &home_id)?;
    h.ensure_mutable(&name).await?;
    h.delete(&name).await?;
    let r = update_profile_refs(&state, &home_id, &name, None);
    r.map_err(err2("Profile 目录已删除，但保存实例设置失败，可重试删除"))
}
fn update_profile_refs(s: S<'_>, hid: &str, old: &str, new: Option<&str>) -> Res<()> {
    s.commit(|c| {
        for i in c.instances.iter_mut().filter(|i| i.home_id == hid) {
            if i.default_profile.as_deref() == Some(old) {
                i.default_profile = new.map(str::to_owned);
            }
            if i.last_profile.as_deref() == Some(old) {
                i.last_profile = new.map(str::to_owned);
            }
        }
        Ok(())
    })
}
#[cfg(target_os = "macos")]
fn try_clonefile(src: &Path, dst: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
            -> libc::c_int;
    }
    let (Ok(s), Ok(d)) = (
        CString::new(src.as_os_str().as_bytes()),
        CString::new(dst.as_os_str().as_bytes()),
    ) else {
        return false;
    };
    unsafe { clonefile(s.as_ptr(), d.as_ptr(), 0) == 0 }
}
pub(crate) fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    copy_dir_filtered(src, dst, true)
}
pub(crate) fn copy_dir_filtered(src: &Path, dst: &Path, symlinks: bool) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    if symlinks && try_clonefile(src, dst) {
        return Ok(());
    }
    fs::create_dir(dst)?;
    if let Err(e) = copy_dir_contents(src, dst, symlinks) {
        if let Err(c) = fs::remove_dir_all(dst) {
            return Err(std::io::Error::other(format!(
                "{e}；清理未完成的副本失败: {c}"
            )));
        }
        return Err(e);
    }
    Ok(())
}
fn copy_dir_contents(src: &Path, dst: &Path, symlinks: bool) -> std::io::Result<()> {
    for e in fs::read_dir(src)? {
        let e = e?;
        let (ty, from, to) = (e.file_type()?, e.path(), dst.join(e.file_name()));
        if ty.is_dir() {
            fs::create_dir(&to)?;
            copy_dir_contents(&from, &to, symlinks)?;
        } else if ty.is_file() {
            fs::copy(&from, &to)?;
        } else if !symlinks {
            continue;
        } else if ty.is_symlink() {
            let t = fs::read_link(&from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(t, to)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::{symlink_dir, symlink_file, FileTypeExt};
                if ty.is_symlink_dir() {
                    symlink_dir(t, to)?;
                } else {
                    symlink_file(t, to)?;
                }
            }
        } else {
            let fd = from.display();
            return Err(std::io::Error::other(format!("不支持复制文件: {fd}")));
        }
    }
    Ok(())
}
fn inspect_health(s: S<'_>, iid: &str, prof: &str) -> Res<DoctorReport> {
    let (hp, vd, ver) = {
        let c = s.cfg();
        let i = c.inst(iid)?;
        if !resolve_host(&c, Some(&i.host_id))?.builtin {
            return Ok(DoctorReport {
                instance_id: iid.into(),
                profile: prof.into(),
                findings: vec![],
            });
        }
        let (hm, v) = (c.home(&i.home_id)?, c.ver(&i.version_id)?);
        (hm.path.clone(), v.dir.clone(), v.version.clone())
    };
    let rep = doctor::inspect(iid, prof, &vd, &ver, &profile_dir(&hp, prof)?);
    doctor::log_report(&rep);
    Ok(rep)
}
pub(crate) fn startup_health_report(s: S<'_>, id: &str, prof: &str) -> Option<DoctorReport> {
    match inspect_health(s, id, prof) {
        Ok(r) => (!r.findings.is_empty()).then_some(r),
        Err(e) => {
            crate::log_warn!("实例 {id} 的启动预检未完成：{e}");
            None
        }
    }
}
#[tauri::command(rename_all = "snake_case")]
pub fn check_instance_health(
    state: State<'_, AppState>,
    instance_id: String,
    profile: String,
) -> Res<DoctorReport> {
    inspect_health(&state, &instance_id, &profile)
}
#[tauri::command]
pub async fn start_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    profile: String,
) -> Res<()> {
    let (happ, wapp, hid, hprof) = (app.clone(), app.clone(), id.clone(), profile.clone());
    tauri::async_runtime::spawn(async move {
        let rep = tauri::async_runtime::spawn_blocking(move || {
            startup_health_report(&happ.state::<AppState>(), &hid, &hprof)
        })
        .await
        .ok()
        .flatten();
        if let Some(r) = rep {
            crate::window_actions::enqueue(&wapp, crate::window_actions::WindowAction::Health(r));
        }
    });
    process::start_instance_process(&app, &state, &id, &profile).await
}

#[tauri::command]
pub async fn preview_launch_address(
    state: State<'_, AppState>,
    host_id: Option<String>,
    mode: String,
    value: Option<String>,
    port: Option<u16>,
) -> Res<crate::launch_address::LaunchAddressPreview> {
    let _ = value;
    let host = {
        let c = state.cfg();
        resolve_host(&c, host_id.as_deref())?.clone()
    };
    let sel = crate::launch_address::LaunchAddressSelection::for_host(Some(&mode), &host);
    let mut out = crate::launch_address::LaunchAddressPreview {
        mode: sel.storage().0.unwrap_or_default(),
        ..Default::default()
    };
    out.listen_port = port.filter(|p| *p > 0);
    if sel == crate::launch_address::LaunchAddressSelection::PortForward {
        out.access_host = Some("127.0.0.1".into());
        out.address_kind = Some("回环地址".into());
        return Ok(out);
    }
    match crate::launch_address::resolve_selection_target(&state, &host, sel).await {
        Ok((Some(ip), kind)) => {
            let ip_s = ip.to_string();
            out.access_host = Some(ip_s.clone());
            out.bind_host = Some(ip_s);
            out.address_kind = Some(kind);
        }
        Ok((None, _)) => {
            out.access_host = Some("127.0.0.1".into());
            out.address_kind = Some("回环地址".into());
        }
        Err(e) => out.error = Some(e),
    }
    Ok(out)
}

#[tauri::command]
pub async fn stop_instance(app: AppHandle, state: State<'_, AppState>, id: String) -> Res<()> {
    process::stop_instance_process(&app, &state, &id).await
}
#[tauri::command]
pub async fn restart_instance(app: AppHandle, state: State<'_, AppState>, id: String) -> Res<()> {
    process::restart_instance_process(&app, &state, &id).await
}
#[tauri::command]
pub async fn list_instance_status(state: State<'_, AppState>) -> Res<Vec<InstanceStatus>> {
    Ok(process::list_statuses(&state).await)
}
#[tauri::command]
pub async fn refresh_instance_status(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Res<()> {
    let (inst, host) = {
        let c = state.cfg();
        let i = c.inst(&id)?.clone();
        (i.clone(), resolve_host(&c, Some(&i.host_id))?.clone())
    };
    if host.builtin {
        return Ok(());
    }
    if state.host_unreachable_reason(&host.id).is_some() {
        let ok = probe_host(&state, &host.id, true)
            .await?
            .ok_or("连接检测没有启动")?
            .ok;
        if !ok {
            return Ok(());
        }
    }
    if let Some(_g) = state.monitor_host(&host.id) {
        process::settle_remote_instance(&app, &state, &inst, &host).await;
    }
    Ok(())
}
#[tauri::command]
pub async fn get_instance_address(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Res<String> {
    process::reachable_url_and_emit(&app, &state, &id).await
}
#[tauri::command]
pub async fn open_instance_window(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Res<()> {
    open_external(process::reachable_url_and_emit(&app, &state, &id).await?)
}
#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Res<Value> {
    Ok(sview(&state.cfg().settings))
}
#[tauri::command]
pub fn get_launcher_directory(state: State<'_, AppState>) -> Res<String> {
    Ok(txt(&state.data_dir))
}
#[tauri::command]
pub fn update_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: SettingsPatch,
) -> Res<Value> {
    let mut c = state.cfg();
    let mut next = c.settings.clone();
    let log_ch = settings.log_level.is_some();
    macro_rules! set { ($($f:ident),+) => { $(if let Some(v) = settings.$f { next.$f = v; })+ }; }
    set!(minimize_to_tray, proxy_enabled, proxy_port, proxy_apply_dsh);
    if let Some(v) = settings.last_instance_id {
        next.last_instance_id = Some(v);
    }
    if let Some(v) = settings.no_proxy {
        next.no_proxy = v.trim().into();
    }
    if let Some(v) = settings.theme {
        ensure!(
            matches!(v.as_str(), "light" | "dark" | "system"),
            "无效的主题: {v}"
        );
        next.theme = v;
    }
    if let Some(v) = settings.log_level {
        parse_level(&v).ok_or_else(|| format!("无效的日志等级: {v}"))?;
        next.log_level = v.trim().to_ascii_lowercase();
    }
    if let Some(v) = settings.proxy_url.filter(|v| *v != next.proxy_url) {
        next.proxy_url = v.trim().into();
    }
    if let Some(v) = settings.terminal {
        ensure!(
            matches!(v.as_str(), "system" | "ghostty"),
            "无效的终端: {v}"
        );
        next.terminal = v;
    }
    let px_cur = (
        c.settings.proxy_enabled,
        &c.settings.proxy_url,
        c.settings.proxy_port,
    );
    if (next.proxy_enabled, &next.proxy_url, next.proxy_port) != px_cur {
        proxy::validate_settings(&next)?;
    }
    let auto_ch = settings.autostart.filter(|v| *v != c.settings.autostart);
    if let Some(v) = settings.autostart {
        next.autostart = v;
    }
    let prev = std::mem::replace(&mut c.settings, next);
    if let Err(e) = save_config(&state.config_path, &c) {
        c.settings = prev;
        return Err(e);
    }
    proxy::sync_from_settings(&c.settings);
    if let Some(v) = auto_ch {
        use tauri_plugin_autostart::ManagerExt;
        let m = app.autolaunch();
        if let Err(e) = if v { m.enable() } else { m.disable() } {
            c.settings.autostart = prev.autostart;
            let _ = save_config(&state.config_path, &c);
            bail!("设置开机自启失败: {e}");
        }
    }
    if log_ch {
        if let Some(lv) = parse_level(&c.settings.log_level) {
            set_level(lv);
            crate::log_info!("日志等级已切换为 {}", lv.as_str());
        }
    }
    crate::log_debug!("设置已更新并保存");
    Ok(sview(&c.settings))
}
#[tauri::command]
pub fn open_external(url: String) -> Res<()> {
    let u = url.trim();
    ensure!(
        u.starts_with("https://") || u.starts_with("http://"),
        "仅允许打开 http(s) 链接"
    );
    crate::log_info!("在系统浏览器打开链接");
    open::that(u).map_err(|e| redact_urls(&format!("打开链接失败: {e}")).into_owned())
}
#[tauri::command]
pub async fn open_instance_terminal(
    state: State<'_, AppState>,
    instance_id: String,
) -> Res<String> {
    let (home, inst, ver, host, term) = {
        let c = state.cfg();
        let i = c.inst(&instance_id)?.clone();
        let hm = c.home(&i.home_id)?.clone();
        let v = c.versions.iter().find(|v| v.id == i.version_id).cloned();
        let h = resolve_host(&c, Some(&hm.host_id))?.clone();
        (hm, i, v, h, c.settings.terminal.clone())
    };
    let hs = txt(&home.path);
    if !host.builtin {
        let rem = remote_of(&host, &state.data_dir)?;
        let dn = &host.display_name;
        state
            .tr()
            .list_dir(&rem, &hs)
            .await
            .map_err(|e| format!("无法在「{dn}」上打开终端：{e}"))?;
        let pdirs = ver
            .map(|v| vec![txt(&version_bin_dir(&v.dir))])
            .unwrap_or_default();
        let env = terminal_env_pairs(&home.path, &inst.name, &inst.env_overrides);
        let sc = remote::terminal_script(&hs, &env, &pdirs);
        let lbl = format!("DSH {} ({dn} → {hs})", inst.name);
        let cmd = remote::terminal_command(host.ssh_target.trim(), &sc);
        return tokio::task::spawn_blocking(move || open_terminal_with(&term, &lbl, &cmd))
            .await
            .map_err(err("打开终端失败"))?;
    }
    fs::create_dir_all(&home.path).map_err(err("创建 HOME 目录失败"))?;
    let pdirs = terminal_path_dirs(ver.as_ref().map(|v| v.dir.as_path()));
    let pref = if pdirs.is_empty() {
        String::new()
    } else {
        let joined = pdirs.iter().map(|p| txt(p)).collect::<Vec<_>>().join(":");
        format!("export PATH={}:$PATH\n", quote(&joined))
    };
    let env = terminal_env_pairs(&home.path, &inst.name, &inst.env_overrides);
    let exp: String = env
        .iter()
        .map(|(k, v)| format!("export {k}={}\n", quote(v)))
        .collect();
    let sh = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let (qh, qs) = (quote(&hs), quote(&sh));
    let sc = format!("#!/bin/sh\n{pref}{exp}cd {qh} || exit 1\nclear\nexec {qs} -l\n");
    let lbl = format!("DSH {} ({hs})", inst.name);
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        launch_local_terminal(&data_dir, sc, |line| open_terminal_with(&term, &lbl, line))
    })
    .await
    .map_err(err("打开终端失败"))?
}
#[cfg(unix)]
struct TerminalPipe(Option<PathBuf>);
#[cfg(unix)]
impl Drop for TerminalPipe {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}
#[cfg(unix)]
impl TerminalPipe {
    async fn send(mut self, script: String) -> std::io::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let path = self.0.as_ref().unwrap();
        let file = loop {
            let mut o = fs::OpenOptions::new();
            o.write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
            match o.open(path) {
                Ok(f) => break f,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                    tokio::time::sleep(Duration::from_millis(5)).await
                }
                Err(e) => return Err(e),
            }
        };
        fs::remove_file(path)?;
        self.0 = None;
        let (file, mut rem) = (tokio::io::unix::AsyncFd::new(file)?, script.as_bytes());
        while !rem.is_empty() {
            match file.writable().await?.try_io(|f| f.get_ref().write(rem)) {
                Ok(Ok(0)) => return Err(ErrorKind::WriteZero.into()),
                Ok(Ok(n)) => rem = &rem[n..],
                Ok(Err(e)) => return Err(e),
                Err(_) => {}
            }
        }
        Ok(())
    }
}
fn run_cmd(bin: &str, args: &[&str], msg: &'static str) -> Res<()> {
    let out = Command::new(bin).args(args).output().map_err(err(msg))?;
    let se = lossy(&out.stderr);
    ensure!(out.status.success(), "{msg}: {se}");
    Ok(())
}
#[cfg(unix)]
fn launch_local_terminal<T>(
    dir: &Path,
    mut script: String,
    open: impl FnOnce(&str) -> Res<T>,
) -> Res<T> {
    let sdir = dir.join("scripts");
    fs::create_dir_all(&sdir).map_err(err("创建终端脚本目录失败"))?;
    let md = fs::symlink_metadata(&sdir).map_err(err("检查终端脚本目录失败"))?;
    ensure!(md.is_dir(), "终端脚本路径必须是启动器自己的目录");
    let path = sdir.join(format!("term_{}.pipe", uuid::Uuid::new_v4()));
    let ps = txt(&path);
    run_cmd("/usr/bin/mkfifo", &["-m", "600", &ps], "创建终端管道失败")?;
    script.push_str("\n: DSH_TERMINAL_COMPLETE\n");
    let rd = "unset dsh_terminal_payload; dsh_terminal_payload=$(/bin/cat \"$1\") || exit 1; case \"$dsh_terminal_payload\" in *': DSH_TERMINAL_COMPLETE') ;; *) exit 1 ;; esac; eval \"unset dsh_terminal_payload; $dsh_terminal_payload\"";
    let (qr, qp) = (quote(rd), quote(&ps));
    let line = format!("exec /bin/sh -c {qr} sh {qp}");
    let pipe = TerminalPipe(Some(path));
    let res = open(&line)?;
    tauri::async_runtime::spawn(async move {
        match tokio::time::timeout(Duration::from_secs(60), pipe.send(script)).await {
            Ok(r) => warn(r, "发送终端会话失败"),
            Err(_) => crate::log_warn!("终端没有及时读取会话设置"),
        }
    });
    Ok(res)
}
#[cfg(not(unix))]
fn launch_local_terminal<T>(_d: &Path, _s: String, _o: impl FnOnce(&str) -> Res<T>) -> Res<T> {
    Err("当前系统不支持打开实例终端".into())
}
fn open_terminal_with(term: &str, lbl: &str, line: &str) -> Res<String> {
    if term == "ghostty" {
        let (t, c) = (
            format!("--title={lbl}"),
            format!("--command={}", quote(line)),
        );
        let st = Command::new("open")
            .args(["-na", "Ghostty", "--args", &t, &c])
            .spawn()
            .and_then(|mut c| c.wait());
        let _ = Command::new("osascript")
            .args(["-e", "tell application \"Ghostty\" to activate"])
            .output();
        return st.map(|_| lbl.into()).map_err(err("打开 Ghostty 失败"));
    }
    let esc = line.replace('\\', "\\\\").replace('"', "\\\"");
    let sc = format!("tell application \"Terminal\"\nset wasRunning to running\nif not wasRunning then\nactivate\nrepeat 20 times\nif (count of windows) > 0 then exit repeat\ndelay 0.1\nend repeat\nif (count of windows) > 0 then\ndo script \"{esc}\" in tab 1 of front window\nreturn\nend if\nend if\ndo script \"{esc}\"\nactivate\nend tell");
    run_cmd("osascript", &["-e", &sc], "打开终端失败")?;
    Ok(lbl.into())
}
fn open_folder_in_file_manager(dir: &Path) -> Res<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(dir)
            .spawn()
            .map(drop)
            .map_err(err("打开目录失败"))
    }
    #[cfg(not(target_os = "macos"))]
    open::that(dir).map_err(err("打开目录失败"))
}
fn reveal_log_with(
    log: PathBuf,
    rev: impl FnOnce(&Path) -> std::io::Result<std::process::ExitStatus>,
    opn: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Res<String> {
    let s = txt(&log);
    if log.exists() {
        crate::log_info!("在访达中定位日志文件 {s}");
        if rev(&log).is_ok_and(|st| st.success()) {
            return Ok(s);
        }
        crate::log_warn!("open -R 失败，改用默认打开方式");
        opn(&log).map_err(err("打开日志文件失败"))?;
        Ok(s)
    } else {
        let dir = log.parent().map(Path::to_path_buf).unwrap_or_default();
        let dd = dir.display();
        crate::log_info!("日志文件不存在，打开日志目录 {dd}");
        opn(&dir).map_err(err("打开日志目录失败"))?;
        Ok(txt(&dir))
    }
}
pub(crate) fn reveal_log(log: PathBuf) -> Res<String> {
    reveal_log_with(
        log,
        |p| Command::new("open").arg("-R").arg(p).status(),
        |p| open::that(p),
    )
}
fn open_local_dir(dir: &Path, mkdir_err: &'static str, note: &str) -> Res<String> {
    if !dir.is_dir() {
        fs::create_dir_all(dir).map_err(err(mkdir_err))?;
    }
    let d = dir.display();
    crate::log_info!("{note} {d}");
    open_folder_in_file_manager(dir)?;
    Ok(txt(dir))
}
fn open_local_log(data_dir: &Path, file: &str) -> Res<String> {
    let d = data_dir.join("logs");
    fs::create_dir_all(&d).map_err(err("创建日志目录失败"))?;
    reveal_log(d.join(file))
}
#[tauri::command]
pub fn open_launcher_directory(state: State<'_, AppState>) -> Res<String> {
    open_local_dir(
        &state.data_dir,
        "创建数据目录失败",
        "在文件管理器中打开启动器数据目录",
    )
}
#[tauri::command]
pub fn open_launcher_log(_app: AppHandle, state: State<'_, AppState>) -> Res<String> {
    open_local_log(&state.data_dir, "latest.log")
}
#[tauri::command]
pub async fn open_instance_log(
    _app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
) -> Res<String> {
    let host = {
        let c = state.cfg();
        let hm = c.home(&c.inst(&instance_id)?.home_id)?;
        resolve_host(&c, Some(&hm.host_id))?.clone()
    };
    if host.builtin {
        return open_local_log(&state.data_dir, &format!("{instance_id}.log"));
    }
    let dd = host.data_dir(&state.data_dir)?;
    let run = state.run().await;
    let cur = run
        .get(&instance_id)
        .and_then(|e| e.remote.as_ref())
        .map(|r| r.log_path.clone());
    drop(run);
    let lp = cur.unwrap_or_else(|| process::remote_instance_log_path(&dd, &instance_id));
    reveal_log(fetch_remote_log(&state, &host, &lp, &instance_id).await?)
}
async fn fetch_remote_log(s: S<'_>, h: &Host, lp: &str, iid: &str) -> Res<PathBuf> {
    let (rem, dn) = (remote_of(h, &s.data_dir)?, &h.display_name);
    let r = s.rem(&rem).log_tail(lp, remote::LOG_TAIL_BYTES).await;
    let tail = r.map_err(|e| {
        format!(
            "读取「{dn}」上的日志失败（{lp}）：{}",
            redact_urls(&e.to_string())
        )
    })?;
    ensure!(tail.exists, "「{dn}」上没有这个实例的日志（{lp}）");
    let local = s.data_dir.join("logs").join(format!("{iid}.remote.log"));
    if let Some(d) = local.parent() {
        fs::create_dir_all(d).map_err(err("创建日志目录失败"))?;
    }
    let body = if tail.omitted_prefix {
        tail.text.split_once('\n').map_or("", |(_, r)| r)
    } else {
        &tail.text
    };
    fs::write(&local, redact_urls(body).as_bytes()).map_err(err("写入日志副本失败"))?;
    Ok(local)
}
#[tauri::command]
pub fn instance_remote_location(state: State<'_, AppState>, instance_id: String) -> Res<Value> {
    let c = state.cfg();
    let hm = c.home(&c.inst(&instance_id)?.home_id)?;
    let h = resolve_host(&c, Some(&hm.host_id))?;
    let tgt = host_ssh(h, "本机实例的目录就在这台 Mac 上，用「打开目录」")?;
    let path = txt(&hm.path);
    let command = remote::directory_command(tgt, &path).map_err(|e| e.message)?;
    Ok(json!({
        "host_id": h.id, "host_name": h.display_name, "ssh_target": tgt,
        "path": path, "command": command,
    }))
}
#[tauri::command]
pub fn host_directory_command(
    state: State<'_, AppState>,
    host_id: Option<String>,
    path: String,
) -> Res<String> {
    let c = state.cfg();
    let h = resolve_host(&c, host_id.as_deref())?;
    let tgt = host_ssh(h, "本机的目录就在这台 Mac 上")?;
    remote::directory_command(tgt, &path).map_err(|e| e.message)
}
fn open_home_path(s: S<'_>, home_id: &str, note: &str) -> Res<String> {
    let path = {
        let c = s.cfg();
        let hm = c.home(home_id)?;
        resolve_host(&c, Some(&hm.host_id))?.local_paths_only("DSH_HOME 目录")?;
        hm.path.clone()
    };
    open_local_dir(&path, "创建目录失败", note)
}
#[tauri::command]
pub fn open_instance_directory(state: State<'_, AppState>, instance_id: String) -> Res<String> {
    let hid = state.cfg().inst(&instance_id)?.home_id.clone();
    let note = format!("在文件管理器中打开实例 {instance_id} 的 DSH_HOME");
    open_home_path(&state, &hid, &note)
}
#[tauri::command]
pub fn open_home_directory(state: State<'_, AppState>, home_id: String) -> Res<String> {
    open_home_path(&state, &home_id, "在文件管理器中打开 DSH_HOME")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LOCAL_HOST_ID;
    use crate::remote::testing::{connection_stdout, marked, FakeAnswer, FakeCall, FakeTransport};
    use crate::test_support::{self as ts, TempDir, REMOTE_DATA};

    fn mk_app(s: AppState) -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_app();
        app.manage(s);
        app
    }
    fn h_input(name: &str, target: &str, reg: Option<&str>, dir: Option<&str>) -> HostInput {
        HostInput {
            display_name: name.into(),
            ssh_target: target.into(),
            registry: reg.map(Into::into),
            extra_env: Default::default(),
            data_dir: dir.map(Into::into),
        }
    }

    #[tokio::test]
    async fn host_crud_validation_probe_and_delete_work() {
        let d = TempDir::new("cmd-host");
        let f = FakeTransport::new().answering(FakeAnswer::stdout(connection_stdout(
            Some(("/usr/bin/node", "v22.0.0")),
            Some(("/usr/bin/pnpm", "11.0.0")),
        )));
        let app = mk_app(ts::state_with(d.0.clone(), Config::default(), f));
        let st = app.state::<AppState>();

        assert_eq!(list_hosts(st.clone()).unwrap().len(), 1);
        assert!(create_host(st.clone(), h_input("", "lab", None, None)).is_err());
        let h = create_host(st.clone(), h_input("Lab", "lab", Some(" https://r "), None)).unwrap();
        assert_eq!(h.registry.as_deref(), Some("https://r"));
        assert!(create_host(st.clone(), h_input("Dup", "lab", None, None)).is_err());

        let res = test_host_connection(st.clone(), h.id.clone())
            .await
            .unwrap();
        assert!(res.ok);
        assert_eq!(
            st.config.lock().unwrap().hosts[1].data_dir,
            Some(PathBuf::from(REMOTE_DATA))
        );
        assert_eq!(st.host_status(&h.id).unwrap().state, HostState::Reachable);

        let up = update_host(
            st.clone(),
            h.id.clone(),
            h_input("Lab2", "lab2", None, Some(REMOTE_DATA)),
        )
        .await
        .unwrap();
        assert_eq!(up.display_name, "Lab2");
        assert!(st.host_status(&h.id).is_none());

        assert!(delete_host_core(&st, LOCAL_HOST_ID).await.is_err());
        delete_host_core(&st, &h.id).await.unwrap();
        assert_eq!(list_hosts(st).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn homes_and_versions_crud_and_removal_work() {
        let d = TempDir::new("cmd-hv");
        let f = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(r#"{"home":"/home/demo","exists":true,"dsh_home":"/home/demo/.dsh"}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"versions":[{"name":"1.0.0","dir":"/home/demo/.local/share/dsh-launcher/versions/1.0.0","bin_ready":true}],"link":{"state":"symlink","target":"/home/demo/.local/share/dsh-launcher/versions/1.0.0/node_modules/@deepseek-ai/dsh/lib/bin.js"}}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)))
            .answering(FakeAnswer::failed(2, "missing"))
            .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"ok":true}"#)));
        let rhost = ts::host("h1", "lab", Some(REMOTE_DATA));
        let rv = ts::version("v1", "1.0.0", "h1", format!("{REMOTE_DATA}/versions/1.0.0"));
        let rhm = ts::home("hm1", "h1", format!("{REMOTE_DATA}/homes/1.0.0"));
        let ri = ts::instance("i1", "h1", "v1", "hm1");
        let cfg = Config {
            hosts: vec![Host::local(), rhost],
            versions: vec![rv],
            homes: vec![rhm],
            instances: vec![ri],
            ..Default::default()
        };
        let app = mk_app(ts::state_with(d.0.clone(), cfg, f.clone()));
        let st = app.state::<AppState>();

        let hms = list_homes(st.clone(), Some("h1".into()), None)
            .await
            .unwrap();
        assert_eq!(hms.len(), 2);
        assert!(remove_home(st.clone(), "hm1".into(), Some("h1".into()))
            .await
            .is_err());

        let vs = list_versions_at(&st, Some("h1"), None).await.unwrap();
        assert_eq!(vs.len(), 1);
        assert!(vs[0]["bin_ready"] == true && vs[0]["path_linked"] == true);
        assert!(f
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Run(s) if s.contains("dsh_versions_dir="))));

        set_path_link_at(&st, None, Some("v1".into()), Some("h1"))
            .await
            .unwrap();
        remove_version_in(
            app.handle(),
            &st,
            "v1",
            Some("h1"),
            vs[0]["dedicated_home"].as_str(),
            false,
        )
        .await
        .unwrap();
        assert!(st.config.lock().unwrap().versions.is_empty());
        assert!(st.config.lock().unwrap().instances.is_empty());
        assert!(f.calls().iter().any(|c| matches!(c, FakeCall::Run(s) if s.contains("dsh_path=") && s.contains("rm -rf -- \"$dsh_path\""))));
    }

    #[tokio::test]
    async fn profiles_instances_logs_and_locations_work() {
        let d = TempDir::new("cmd-pi");
        let hdir = d.0.join("homes/a");
        let vdir = d.0.join("versions/1.0.0");
        std::fs::create_dir_all(hdir.join("profiles/__temp__")).unwrap();
        std::fs::write(hdir.join("profiles/__temp__/cfg.yml"), "port: 1").unwrap();
        std::fs::create_dir_all(vdir.join("node_modules/@deepseek-ai/dsh/lib")).unwrap();
        std::fs::write(vdir.join("node_modules/@deepseek-ai/dsh/lib/bin.js"), "x").unwrap();

        let cfg = Config {
            hosts: vec![Host::local(), ts::host("h1", "lab", Some(REMOTE_DATA))],
            homes: vec![
                ts::home("hm", LOCAL_HOST_ID, txt(&hdir)),
                ts::home("rhm", "h1", "/srv/home"),
            ],
            versions: vec![ts::version("v", "1.0.0", LOCAL_HOST_ID, txt(&vdir))],
            instances: vec![ts::instance("ri", "h1", "v", "rhm")],
            ..Default::default()
        };
        let f = FakeTransport::new().answering(FakeAnswer::stdout(marked(
            r#"{"exists":true,"omitted":true,"data":"cGFydApodHRwOi8vdTpwQGgvcA=="}"#,
        )));
        let app = mk_app(ts::state_with(d.0.clone(), cfg, f));
        let st = app.state::<AppState>();

        let inst = create_instance(st.clone(), "dev".into(), "v".into(), "hm".into(), None)
            .await
            .unwrap();
        assert_eq!(inst.launch_address_mode.as_deref(), Some("loopback"));
        for (legacy, expected) in [
            ("default", "loopback"),
            ("custom", "loopback"),
            ("unknown", "loopback"),
            ("loopback", "loopback"),
            ("direct", "lan"),
            ("tailscale", "lan"),
            ("lan", "lan"),
            ("public", "public"),
            ("forward", "loopback"),
        ] {
            let mut legacy_in = inst.clone();
            legacy_in.launch_address_mode = Some(legacy.into());
            legacy_in.launch_address_value = Some("https://example.com/dsh".into());
            let saved = update_instance(st.clone(), legacy_in, None).await.unwrap();
            assert_eq!(
                saved.launch_address_mode.as_deref(),
                Some(expected),
                "local {legacy}"
            );
            assert_eq!(saved.launch_address_value, None);
        }
        let mut unset_local = inst.clone();
        unset_local.launch_address_mode = None;
        let saved_ul = update_instance(st.clone(), unset_local, None)
            .await
            .unwrap();
        assert_eq!(saved_ul.launch_address_mode.as_deref(), Some("loopback"));

        let mut direct_in = inst.clone();
        direct_in.launch_address_mode = Some("lan".into());
        let saved_d = update_instance(st.clone(), direct_in, None).await.unwrap();
        assert_eq!(saved_d.launch_address_mode.as_deref(), Some("lan"));
        let on_disk: Config = serde_json::from_str(
            &std::fs::read_to_string(&app.state::<AppState>().config_path).unwrap(),
        )
        .unwrap();
        let found = on_disk
            .instances
            .iter()
            .find(|i| i.id == saved_d.id)
            .unwrap();
        assert_eq!(found.launch_address_mode.as_deref(), Some("lan"));
        assert_eq!(found.launch_address_value, None);

        assert_eq!(
            list_instances(st.clone(), None, Some(true)).unwrap().len(),
            2
        );
        let mut edited = inst.clone();
        edited.name = "dev2".into();
        edited.default_profile = Some("p1".into());
        update_instance(st.clone(), edited, None).await.unwrap();

        create_profile(st.clone(), "hm".into(), "p1".into())
            .await
            .unwrap();
        copy_profile(st.clone(), "hm".into(), "p1".into(), "p2".into())
            .await
            .unwrap();
        rename_profile(st.clone(), "hm".into(), "p1".into(), "p3".into())
            .await
            .unwrap();
        assert_eq!(
            list_profiles(st.clone(), "hm".into()).await.unwrap(),
            vec!["p2", "p3"]
        );
        assert_eq!(
            st.config.lock().unwrap().instances[1]
                .default_profile
                .as_deref(),
            Some("p3")
        );
        delete_profile(st.clone(), "hm".into(), "p3".into())
            .await
            .unwrap();
        assert!(st.config.lock().unwrap().instances[1]
            .default_profile
            .is_none());
        delete_instance_in(app.handle(), &st, &inst.id, None)
            .await
            .unwrap();

        let loc = instance_remote_location(st.clone(), "ri".into()).unwrap();
        assert!(loc["command"].as_str().unwrap().contains("ssh") && loc["path"] == "/srv/home");
        let cmd = host_directory_command(st.clone(), Some("h1".into()), "/srv".into()).unwrap();
        assert!(cmd.contains("lab"));
        let log_copy = fetch_remote_log(
            &st,
            &ts::host("h1", "lab", Some(REMOTE_DATA)),
            "/x.log",
            "ri",
        )
        .await
        .unwrap();
        assert!(std::fs::read_to_string(log_copy)
            .unwrap()
            .contains("[已隐藏]"));
    }

    #[tokio::test]
    async fn remote_launch_address_defaults_and_legacy_migration() {
        let d = TempDir::new("cmd-remote-la");
        let rh = ts::host("h1", "lab", Some(REMOTE_DATA));
        let rhm_id = crate::config::user_dsh_home_id(&rh);
        let cfg = Config {
            hosts: vec![Host::local(), rh],
            homes: vec![ts::home(&rhm_id, "h1", "/srv/home")],
            versions: vec![ts::version("rv", "1.0.0", "h1", "/srv/v")],
            ..Default::default()
        };
        let f = FakeTransport::new();
        for _ in 0..12 {
            f.clone().answering(FakeAnswer::failed(2, "missing"));
        }
        let app = mk_app(ts::state_with(d.0.clone(), cfg, f));
        let st = app.state::<AppState>();
        let ri = create_instance(
            st.clone(),
            "rdev".into(),
            "rv".into(),
            rhm_id.clone(),
            Some("h1".into()),
        )
        .await
        .unwrap();
        assert_eq!(ri.launch_address_mode.as_deref(), Some("direct"));
        for (legacy, expected) in [
            ("default", "forward"),
            ("forward", "forward"),
            ("custom", "forward"),
            ("tailscale", "direct"),
            ("direct", "direct"),
            ("lan", "direct"),
            ("loopback", "forward"),
        ] {
            let mut legacy_in = ri.clone();
            legacy_in.launch_address_mode = Some(legacy.into());
            legacy_in.launch_address_value = Some("100.64.1.2".into());
            let saved = update_instance(st.clone(), legacy_in, Some("h1".into()))
                .await
                .unwrap();
            assert_eq!(
                saved.launch_address_mode.as_deref(),
                Some(expected),
                "remote {legacy}"
            );
            assert_eq!(saved.launch_address_value, None);
        }
        let mut unset_remote = ri.clone();
        unset_remote.launch_address_mode = None;
        let saved_ur = update_instance(st.clone(), unset_remote, Some("h1".into()))
            .await
            .unwrap();
        assert_eq!(saved_ur.launch_address_mode.as_deref(), Some("direct"));

        let mut legacy_disk = st.cfg().instances[0].clone();
        legacy_disk.launch_address_mode = None;
        st.config.lock().unwrap().instances[0] = legacy_disk;
        let listed = list_instances(st.clone(), None, Some(true)).unwrap();
        let item = listed
            .iter()
            .find(|v| v["id"] == json!(ri.id))
            .expect("listed remote instance");
        assert_eq!(item["launch_address_mode"], json!("direct"));
    }

    #[test]
    fn versions_sources_parsers_and_reveal_work() {
        assert_eq!(
            versions_source(&Host::local()),
            VersionsSource::Local { registry: None }
        );
        let mut rh = ts::host("h", "lab", None);
        assert_eq!(
            versions_source(&rh),
            VersionsSource::Local { registry: None }
        );
        rh.registry = Some("https://r".into());
        assert_eq!(
            versions_source(&rh),
            VersionsSource::Remote {
                registry: "https://r".into()
            }
        );

        let vs = versions_from_npm(
            serde_json::json!({"versions": ["1.0.0"], "time": {"1.0.0": "2026-01-01"}}),
        )
        .unwrap();
        assert_eq!(vs[0].released_at.as_deref(), Some("2026-01-01"));
        let gh = parse_github_releases(&serde_json::json!([
            {"tag_name": "dsh-v1.2.3", "published_at": "2026-02-01", "draft": false},
            {"tag_name": "dsh-v../bad", "draft": false},
            {"tag_name": "dsh-v9.9.9", "draft": true}
        ]));
        assert_eq!(gh.len(), 1);
        assert_eq!(gh[0].version, "1.2.3");

        let d = TempDir::new("cmd-rev");
        let f = d.write("a.log", "hi");
        let mut opened = false;
        let out = reveal_log_with(
            f.clone(),
            |_| Err(std::io::Error::other("no")),
            |_| {
                opened = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(opened && out.ends_with("a.log"));
    }

    #[tokio::test]
    async fn running_update_rejects_with_specific_field_names() {
        let d = TempDir::new("cmd-run-fields");
        let inst = ts::instance("ri-f", LOCAL_HOST_ID, "v1", "h1");
        let mut cfg = Config {
            homes: vec![
                ts::home("h1", LOCAL_HOST_ID, "/tmp/h1"),
                ts::home("h2", LOCAL_HOST_ID, "/tmp/h2"),
            ],
            versions: vec![ts::version("v1", "1.0.0", LOCAL_HOST_ID, "/tmp/v1")],
            instances: vec![inst.clone()],
            ..Default::default()
        };
        cfg.instances[0].port = Some(3080);
        cfg.instances[0].launch_address_mode = Some("loopback".into());
        let app = mk_app(ts::state_with(d.0.clone(), cfg, FakeTransport::new()));
        let st = app.state::<AppState>();
        st.run().await.insert(
            inst.id.clone(),
            crate::process::RunningInstance {
                home_id: "h1".into(),
                ..Default::default()
            },
        );

        let mut la = inst.clone();
        la.launch_address_mode = Some("lan".into());
        let err = update_instance(st.clone(), la, None).await.unwrap_err();
        assert!(
            err.contains("启动地址") && !err.contains("DSH_HOME"),
            "{err}"
        );

        let mut pt = inst.clone();
        pt.port = Some(3090);
        let err = update_instance(st.clone(), pt, None).await.unwrap_err();
        assert!(
            err.contains("监听端口") && !err.contains("启动地址") && !err.contains("DSH_HOME"),
            "{err}"
        );

        let mut hm = inst.clone();
        hm.home_id = "h2".into();
        let err = update_instance(st.clone(), hm, None).await.unwrap_err();
        assert!(
            err.contains("DSH_HOME") && !err.contains("启动地址"),
            "{err}"
        );
    }
}
