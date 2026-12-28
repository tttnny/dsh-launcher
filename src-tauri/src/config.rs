use crate::{bail, ensure, err, ser};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
type Res<T> = Result<T, String>;
pub const LOCAL_HOST_ID: &str = "host-local";
pub const USER_DSH_HOME_ID: &str = "home-user-dsh";
pub const USER_DSH_HOME_NAME: &str = "用户默认 (~/.dsh)";
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DshHome {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub host_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DshVersion {
    pub id: String,
    pub version: String,
    pub dir: PathBuf,
    #[serde(default)]
    pub host_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DshInstance {
    pub id: String,
    pub name: String,
    pub version_id: String,
    pub home_id: String,
    #[serde(default)]
    pub host_id: String,
    #[serde(default)]
    pub env_overrides: BTreeMap<String, String>,
    #[serde(default)]
    pub default_profile: Option<String>,
    #[serde(default)]
    pub last_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_address_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_address_value: Option<String>,
}
pub fn user_dsh_home_id(h: &Host) -> String {
    if h.builtin {
        USER_DSH_HOME_ID.into()
    } else {
        format!("{USER_DSH_HOME_ID}-{}", h.id)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Host {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub ssh_target: String,
    #[serde(default)]
    pub registry: Option<String>,
    #[serde(default)]
    pub extra_env: BTreeMap<String, String>,
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub toolchain: ToolchainBinding,
    #[serde(default)]
    pub toolchain_overrides: ToolchainOverrides,
}
impl Host {
    pub fn local() -> Self {
        Self {
            id: LOCAL_HOST_ID.into(),
            display_name: "本机".into(),
            builtin: true,
            ..Default::default()
        }
    }
    pub fn data_dir(&self, launcher_dir: &Path) -> Res<PathBuf> {
        if self.builtin {
            return Ok(launcher_dir.to_path_buf());
        }
        let dn = &self.display_name;
        let dir = self
            .data_dir
            .clone()
            .ok_or_else(|| format!("主机「{dn}」还没有远端启动器数据目录"))?;
        let d = dir.display();
        if !dir.is_absolute() {
            bail!("主机「{dn}」的远端启动器数据目录还没在那台机器上确定（现在记的是 {d}）：在「机器」页对它点一次「测试连接」，或填一个绝对路径");
        }
        Ok(dir)
    }
    pub fn dedicated_home_path(&self, dir: &Path, ver: &str) -> Res<PathBuf> {
        Ok(dedicated_home_path(&self.data_dir(dir)?, ver))
    }
    pub fn paths_equal(&self, a: &Path, b: &Path) -> bool {
        if self.builtin {
            paths_equal(a, b)
        } else {
            a == b
        }
    }
    pub fn local_paths_only(&self, what: &str) -> Res<()> {
        let dn = &self.display_name;
        ensure!(
            self.builtin,
            "「{dn}」上的{what}不在本机，启动器不会在本机动它"
        );
        Ok(())
    }
    pub fn same_connection_settings(&self, o: &Self) -> bool {
        self.ssh_target == o.ssh_target && self.data_dir == o.data_dir
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostState {
    Connecting,
    Reachable,
    Unreachable,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostStatus {
    pub state: HostState,
    #[serde(default)]
    pub message: Option<String>,
}
impl HostStatus {
    pub fn connecting() -> Self {
        Self {
            state: HostState::Connecting,
            message: None,
        }
    }
    pub fn reachable() -> Self {
        Self {
            state: HostState::Reachable,
            message: None,
        }
    }
    pub fn unreachable(m: impl Into<String>) -> Self {
        Self {
            state: HostState::Unreachable,
            message: Some(m.into()),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherSettings {
    pub minimize_to_tray: bool,
    pub autostart: bool,
    pub last_instance_id: Option<String>,
    pub theme: String,
    pub log_level: String,
    pub proxy_enabled: bool,
    pub proxy_url: String,
    pub proxy_port: u16,
    pub no_proxy: String,
    pub proxy_apply_dsh: bool,
    pub terminal: String,
}
impl Default for LauncherSettings {
    fn default() -> Self {
        Self {
            minimize_to_tray: true,
            autostart: false,
            last_instance_id: None,
            theme: "system".into(),
            log_level: "info".into(),
            proxy_enabled: false,
            proxy_url: "http://127.0.0.1".into(),
            proxy_port: 7890,
            no_proxy: "127.0.0.1,localhost,::1".into(),
            proxy_apply_dsh: false,
            terminal: "system".into(),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolchainOverrides {
    pub node: Option<PathBuf>,
    pub pnpm: Option<PathBuf>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolchainBinding {
    pub node: Option<BoundTool>,
    pub pnpm: Option<BoundTool>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundTool {
    pub path: PathBuf,
    pub version: String,
}
impl ToolchainBinding {
    fn fresh(t: &Option<BoundTool>, man: Option<&Path>) -> bool {
        t.as_ref().is_some_and(|b| {
            man.map_or(b.path.is_file(), |m| paths_equal(&b.path, m) && m.is_file())
        })
    }
    pub fn node_is_fresh(&self, man: Option<&Path>) -> bool {
        Self::fresh(&self.node, man)
    }
    pub fn pnpm_is_fresh(&self, man: Option<&Path>) -> bool {
        Self::fresh(&self.pnpm, man)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub paused_host_checks: BTreeSet<String>,
    pub homes: Vec<DshHome>,
    pub versions: Vec<DshVersion>,
    pub instances: Vec<DshInstance>,
    pub settings: LauncherSettings,
    pub hosts: Vec<Host>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            paused_host_checks: Default::default(),
            homes: vec![],
            versions: vec![],
            instances: vec![],
            settings: Default::default(),
            hosts: vec![Host::local()],
        }
    }
}
impl Config {
    pub fn local_host(&self) -> Option<&Host> {
        self.hosts.iter().find(|h| h.builtin)
    }
    pub fn host(&self, hid: Option<&str>) -> Res<&Host> {
        resolve_host(self, hid)
    }
    pub fn host_pos(&self, id: &str) -> Res<usize> {
        let p = self.hosts.iter().position(|h| h.id == id);
        p.ok_or_else(|| format!("主机不存在: {id}"))
    }
    pub fn host_mut(&mut self, id: &str) -> Res<&mut Host> {
        let p = self.host_pos(id)?;
        Ok(&mut self.hosts[p])
    }
    pub fn inst(&self, id: &str) -> Res<&DshInstance> {
        self.instances
            .iter()
            .find(|i| i.id == id)
            .ok_or_else(|| "实例不存在".into())
    }
    pub fn inst_pos(&self, id: &str, hid: &str) -> Res<usize> {
        let p = self
            .instances
            .iter()
            .position(|i| i.id == id && i.host_id == hid);
        p.ok_or_else(|| "实例不存在".into())
    }
    pub fn home(&self, id: &str) -> Res<&DshHome> {
        self.homes
            .iter()
            .find(|h| h.id == id)
            .ok_or_else(|| "DSH_HOME 不存在".into())
    }
    pub fn ver(&self, id: &str) -> Res<&DshVersion> {
        self.versions
            .iter()
            .find(|v| v.id == id)
            .ok_or_else(|| "版本不存在".into())
    }
    pub fn home_path(&self, id: &str) -> Option<&Path> {
        self.homes
            .iter()
            .find(|h| h.id == id)
            .map(|h| h.path.as_path())
    }
    pub fn has_inst_name(&self, hid: &str, name: &str, skip: &str) -> bool {
        self.instances
            .iter()
            .any(|i| i.host_id == hid && i.name == name && i.id != skip)
    }
}
pub fn resolve_host<'a>(c: &'a Config, hid: Option<&str>) -> Res<&'a Host> {
    match hid.map(str::trim).filter(|id| !id.is_empty()) {
        None => c.local_host().ok_or_else(|| "配置里没有本机记录".into()),
        Some(id) => c
            .hosts
            .iter()
            .find(|h| h.id == id)
            .ok_or_else(|| format!("主机不存在: {id}")),
    }
}
pub fn migrate_hosts(c: &mut Config) -> bool {
    let mut ch = false;
    if !c.hosts.iter().any(|h| h.builtin) {
        match c.hosts.iter_mut().find(|h| h.id == LOCAL_HOST_ID) {
            Some(l) => l.builtin = true,
            None => c.hosts.push(Host::local()),
        }
        ch = true;
    }
    let mut fill = |id: &mut String| {
        if id.is_empty() {
            *id = LOCAL_HOST_ID.into();
            ch = true;
        }
    };
    c.homes.iter_mut().for_each(|h| fill(&mut h.host_id));
    c.versions.iter_mut().for_each(|v| fill(&mut v.host_id));
    c.instances.iter_mut().for_each(|i| fill(&mut i.host_id));
    ch
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteVersion {
    pub version: String,
    pub released_at: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SettingsPatch {
    pub minimize_to_tray: Option<bool>,
    pub autostart: Option<bool>,
    pub last_instance_id: Option<String>,
    pub theme: Option<String>,
    pub log_level: Option<String>,
    pub proxy_enabled: Option<bool>,
    pub proxy_url: Option<String>,
    pub proxy_port: Option<u16>,
    pub no_proxy: Option<String>,
    pub proxy_apply_dsh: Option<bool>,
    pub terminal: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InstanceState {
    Stopped,
    Starting,
    Running,
    Exited,
    Unreachable,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub id: String,
    pub state: InstanceState,
    pub url: Option<String>,
    #[serde(default)]
    pub remote_url: Option<String>,
    pub profile: Option<String>,
    pub exit_code: Option<i32>,
}
pub fn load_config(path: &Path) -> Res<Config> {
    let raw = match fs::read_to_string(path) {
        Ok(r) => Some(r),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => bail!("读取配置失败: {e}"),
    };
    let doc = match &raw {
        Some(r) => match serde_json::from_str::<serde_json::Value>(r) {
            Ok(d) => d,
            Err(_) => return backup_and_reset(path, r, "配置不是合法的 JSON"),
        },
        None => serde_json::Value::Object(Default::default()),
    };
    let mut cfg: Config = match serde_json::from_value(doc.clone()) {
        Ok(c) => c,
        Err(e) => return backup_and_reset(path, raw.as_deref().unwrap_or(""), &e.to_string()),
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut dirty =
        raw.is_none() | migrate_hosts(&mut cfg) | adopt_legacy_toolchain(&doc, &mut cfg);
    for h in cfg.hosts.clone() {
        dirty |= dedupe_homes(&h, &mut cfg);
    }
    let local = cfg.local_host().cloned().unwrap_or_else(Host::local);
    ensure_user_dsh_home(&local, &mut cfg);
    dirty |= migrate_dedicated_homes(dir, &mut cfg);
    if dirty {
        save_config(path, &cfg)?;
    }
    Ok(cfg)
}
fn backup_and_reset(path: &Path, raw: &str, reason: &str) -> Res<Config> {
    use std::io::Write;
    let bak = path.with_extension(format!("json.bak.{}", uuid::Uuid::new_v4()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&bak).map_err(err("备份损坏的配置失败"))?;
    if let Err(e) = f.write_all(raw.as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&bak);
        bail!("备份损坏的配置失败: {e}");
    }
    let bd = bak.display();
    eprintln!("dsh-launcher: 配置已备份到 {bd}：{reason}");
    let cfg = Config::default();
    save_config(path, &cfg)?;
    Ok(cfg)
}
fn adopt_legacy_toolchain(doc: &serde_json::Value, c: &mut Config) -> bool {
    let s = &doc["settings"];
    let b: ToolchainBinding = serde_json::from_value(s["toolchain"].clone()).unwrap_or_default();
    let o: ToolchainOverrides =
        serde_json::from_value(s["toolchain_overrides"].clone()).unwrap_or_default();
    let empty = |b: &ToolchainBinding, o: &ToolchainOverrides| {
        b.node.is_none() && b.pnpm.is_none() && o.node.is_none() && o.pnpm.is_none()
    };
    let Some(local) = c.hosts.iter_mut().find(|h| h.builtin) else {
        return false;
    };
    if empty(&b, &o) || !empty(&local.toolchain, &local.toolchain_overrides) {
        return false;
    }
    (local.toolchain, local.toolchain_overrides) = (b, o);
    true
}
pub fn ensure_user_dsh_home(host: &Host, cfg: &mut Config) {
    if !host.builtin {
        return;
    }
    let Ok(hm) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) else {
        return;
    };
    let dsh = PathBuf::from(hm).join(".dsh");
    let has = cfg
        .homes
        .iter()
        .any(|h| h.host_id == host.id && host.paths_equal(&h.path, &dsh));
    if dsh.exists() && !has {
        cfg.homes.push(DshHome {
            id: USER_DSH_HOME_ID.into(),
            name: USER_DSH_HOME_NAME.into(),
            path: dsh,
            host_id: host.id.clone(),
        });
    }
}
pub fn paths_equal(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        if a.to_string_lossy().to_lowercase() != b.to_string_lossy().to_lowercase() {
            return false;
        }
        a.ancestors().zip(b.ancestors()).all(|(a, b)| {
            a == b || matches!((fs::symlink_metadata(a), fs::symlink_metadata(b)), (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino())
        })
    }
    #[cfg(not(target_os = "macos"))]
    false
}
pub(crate) fn dedicated_home_path(dir: &Path, ver: &str) -> PathBuf {
    dir.join("homes").join(sanitize_name(ver))
}
pub fn dedupe_homes(host: &Host, cfg: &mut Config) -> bool {
    let (mut redir, mut kept): (HashMap<String, String>, Vec<&DshHome>) = Default::default();
    for h in cfg.homes.iter().filter(|h| h.host_id == host.id) {
        match kept.iter().find(|e| host.paths_equal(&e.path, &h.path)) {
            Some(ex) => {
                redir.insert(h.id.clone(), ex.id.clone());
            }
            None => kept.push(h),
        }
    }
    if redir.is_empty() {
        return false;
    }
    for i in cfg.instances.iter_mut().filter(|i| i.host_id == host.id) {
        if let Some(n) = redir.get(&i.home_id) {
            i.home_id = n.clone();
        }
    }
    cfg.homes
        .retain(|h| h.host_id != host.id || !redir.contains_key(&h.id));
    true
}
fn migrate_dedicated_homes(dir: &Path, c: &mut Config) -> bool {
    let old = c.instances.len();
    c.instances
        .retain(|i| c.versions.iter().any(|v| v.id == i.version_id));
    let mut ch = c.instances.len() != old;
    for h in &c.hosts {
        let Ok(dd) = h.data_dir(dir) else { continue };
        for i in c.instances.iter_mut().filter(|i| i.host_id == h.id) {
            if c.homes
                .iter()
                .any(|x| x.id == i.home_id && x.host_id == h.id)
            {
                continue;
            }
            let Some(v) = c
                .versions
                .iter()
                .find(|v| v.id == i.version_id && v.host_id == h.id)
            else {
                continue;
            };
            let exp = dedicated_home_path(&dd, &v.version);
            let ex = c
                .homes
                .iter()
                .find(|x| x.host_id == h.id && h.paths_equal(&x.path, &exp));
            i.home_id = match ex {
                Some(x) => x.id.clone(),
                None => {
                    let id = new_id("h");
                    c.homes.push(DshHome {
                        id: id.clone(),
                        name: v.version.clone(),
                        path: exp,
                        host_id: h.id.clone(),
                    });
                    id
                }
            };
            ch = true;
        }
    }
    ch
}
pub fn save_config(path: &Path, cfg: &Config) -> Res<()> {
    let raw = serde_json::to_string_pretty(cfg).map_err(ser)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, raw).map_err(err("写入配置失败"))?;
    fs::rename(&tmp, path).map_err(err("保存配置失败"))
}
pub fn commit<T>(
    path: &Path,
    cur: &mut Config,
    edit: impl FnOnce(&mut Config) -> Res<T>,
) -> Res<T> {
    let mut next = cur.clone();
    let res = edit(&mut next)?;
    save_config(path, &next)?;
    *cur = next;
    Ok(res)
}
pub fn sanitize_name(name: &str) -> String {
    let clean = |c: char| {
        if c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ') {
            c
        } else {
            '_'
        }
    };
    let out: String = name.chars().map(clean).collect();
    let t = out.trim();
    if t.is_empty() {
        "instance".into()
    } else {
        t.into()
    }
}
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4())
}
pub fn normalize_dir_path(raw: &str) -> Res<PathBuf> {
    let t = raw.trim();
    ensure!(!t.is_empty(), "路径不能为空");
    let home = || {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "无法解析 ~：未设置 HOME".to_string())
    };
    let exp = match t {
        "~" => home()?,
        s if s.starts_with("~/") => home()?.join(&s[2..]),
        s if s.starts_with('~') => bail!("不支持 ~用户名 形式的路径：{t}"),
        _ => PathBuf::from(t),
    };
    let mut out = PathBuf::new();
    for c in exp.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => ensure!(out.pop(), "路径越界：{t}"),
            o => out.push(o.as_os_str()),
        }
    }
    ensure!(out.is_absolute(), "请填写绝对路径（以 / 开头）：{t}");
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{self as ts, TempDir};

    #[test]
    fn migrations_backups_and_path_helpers_work() {
        let d = TempDir::new("cfg");
        let p = d.join("config.json");
        fs::write(&p, r#"{"settings":{"toolchain":{"node":{"path":"/n","version":"v22"}},"toolchain_overrides":{"pnpm":"/p"}},"versions":[{"id":"v1","version":"1.0.0","dir":"/v"}],"homes":[{"id":"h1","name":"a","path":"/a"},{"id":"h2","name":"b","path":"/a"}],"instances":[{"id":"i1","name":"x","version_id":"v1","home_id":"h2"},{"id":"i2","name":"y","version_id":"v1","home_id":"missing"}]}"#).unwrap();
        let cfg = load_config(&p).unwrap();
        assert_eq!(
            cfg.local_host()
                .unwrap()
                .toolchain
                .node
                .as_ref()
                .unwrap()
                .version,
            "v22"
        );
        assert_eq!(
            cfg.local_host()
                .unwrap()
                .toolchain_overrides
                .pnpm
                .as_deref(),
            Some(Path::new("/p"))
        );
        assert_eq!(cfg.instances[0].home_id, "h1");
        assert_eq!(cfg.instances[0].host_id, LOCAL_HOST_ID);
        assert!(cfg.homes.iter().any(|h| h.id == cfg.instances[1].home_id));

        fs::write(&p, "{bad").unwrap();
        let reset = load_config(&p).unwrap();
        assert_eq!(reset.hosts.len(), 1);
        assert!(fs::read_dir(&d.0)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".bak.")));

        assert_eq!(
            normalize_dir_path("/a/b/../c/./").unwrap(),
            PathBuf::from("/a/c")
        );
        assert!(normalize_dir_path("rel/path").is_err() && normalize_dir_path("~bob/x").is_err());
        assert_eq!(
            dedicated_home_path(Path::new("/d"), "0.1/2"),
            PathBuf::from("/d/homes/0.1_2")
        );
        assert!(ts::host("r", "lab", None).local_paths_only("x").is_err());
        assert!(!ts::host("r", "lab", None).paths_equal(Path::new("/A"), Path::new("/a")));
    }
}
