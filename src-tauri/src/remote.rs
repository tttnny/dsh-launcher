use crate::pstr;
use crate::ssh::{
    HostError, HostErrorKind, HostTransport, RemoteCall, RemoteHost, RemoteOutput, Shell,
    DEFAULT_TIMEOUT,
};
use base64::Engine as _;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value as Val;
use std::path::{Path, PathBuf};
use std::time::Duration;
type T<'a> = &'a dyn HostTransport;
type H<'a> = &'a RemoteHost;
type Res<V> = Result<V, HostError>;
pub const MARK: &str = "<<<DSH-JSON>>>";
pub const END: &str = "<<<DSH-END>>>";
pub const EXIT_MARK: &str = "<<<DSH-EXIT>>>";
pub const MAX_TAIL_BYTES: usize = 256 * 1024;
pub const LOG_TAIL_BYTES: usize = 256 * 1024;
pub(crate) const MAX_LOG_LINE_BYTES: usize = 64 * 1024;
pub(crate) const CUT_LINE_PREFIX_BYTES: usize = 1024;
const NPM_TIMEOUT: Duration = Duration::from_secs(60);
const FALLBACK_BINS: &str = "/home/linuxbrew/.linuxbrew/bin:$HOME/.linuxbrew/bin:$HOME/.nvm/versions/node/*/bin:$HOME/.fnm/aliases/default/bin:$HOME/.fnm/current/bin:$HOME/.fnm/node-versions/*/installation/bin:$HOME/.local/share/fnm/aliases/default/bin:$HOME/.local/share/fnm/current/bin:$HOME/.local/share/fnm/node-versions/*/installation/bin:$HOME/.local/share/pnpm:$HOME/.local/share/pnpm/bin:$HOME/.local/bin:/usr/local/bin";
pub fn quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', "'\\''"))
}
fn b64_enc(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}
fn b64_dec(s: &str, lbl: &str) -> Res<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s.as_bytes())
        .map_err(|e| HostError::remote_command(format!("{lbl}：{e}")))
}
fn qjoin(w: &[String], sep: &str) -> String {
    w.iter().map(|x| quote(x)).collect::<Vec<_>>().join(sep)
}
pub fn parse_marked<V: DeserializeOwned>(out: &RemoteOutput) -> Res<V> {
    let p = out
        .stdout
        .find(MARK)
        .map(|i| i + MARK.len())
        .and_then(|s| {
            out.stdout[s..]
                .find(END)
                .map(|e| out.stdout[s..s + e].trim())
        })
        .ok_or_else(|| failed(out, "远端脚本没有返回结果标记"))?;
    serde_json::from_str(p).map_err(|e| failed(out, &format!("远端脚本的结果无法解析：{e}")))
}
fn failed(out: &RemoteOutput, note: &str) -> HostError {
    let said = match crate::ssh::stderr_tail(&out.stderr) {
        t if t.is_empty() => "远端没有说明原因".into(),
        t => t,
    };
    let code = out.status;
    HostError::remote_command(if code == 0 {
        format!("{note}：{said}")
    } else {
        format!("远端命令失败（退出码 {code}）：{said}")
    })
}
fn field<V: DeserializeOwned>(out: &RemoteOutput, key: &str) -> Res<V> {
    let mut obj: serde_json::Map<String, Val> = parse_marked(out)?;
    serde_json::from_value(obj.remove(key).unwrap_or_default())
        .map_err(|e| failed(out, &format!("远端脚本的结果无法解析：{e}")))
}
fn fill(sc: &str, slots: &[(&str, String)]) -> String {
    let mut out = sc.to_string();
    if out.contains("%%LINK%%") {
        let m = quote(&format!("{} ", crate::pathlink::MARKER.trim()));
        out = out.replace("%%LINK%%", &LINK_STATE.replace("%%MARKER%%", &m));
    }
    for (k, v) in [
        ("%%ESC%%", ESCAPER),
        ("%%ABSENT%%", CHECK_ABSENT),
        ("%%GONE%%", PID_GONE),
        ("%%SETTLE%%", SETTLE_PATH),
    ] {
        if out.contains(k) {
            out = out.replace(k, v);
        }
    }
    for (k, v) in slots {
        out = out.replace(k, v);
    }
    out
}
fn fill_q(sc: &str, slots: &[(&str, &str)]) -> String {
    let owned: Vec<_> = slots.iter().map(|(k, v)| (*k, quote(v))).collect();
    fill(sc, &owned)
}
fn fq(sc: &str, k: &str, v: &str) -> String {
    fill_q(sc, &[(k, v)])
}
fn f1(sc: &str, k: &str, v: impl ToString) -> String {
    fill(sc, &[(k, v.to_string())])
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawTail {
    offset: u64,
    data: String,
    alive: bool,
    ready: String,
    path: Option<String>,
    exists: bool,
    omitted_prefix: bool,
}
#[derive(Clone, Copy)]
pub(crate) struct Rem<'a>(pub T<'a>, pub H<'a>);
impl Rem<'_> {
    async fn json<V: DeserializeOwned>(self, sc: String, to: Duration, sh: Shell) -> Res<V> {
        let mut c = RemoteCall::within(sc, to);
        if sh == Shell::Login {
            c = c.with_login_shell();
        }
        parse_marked(&self.0.run(self.1, c).await?)
    }
    async fn rj<V: DeserializeOwned>(self, sc: String) -> Res<V> {
        self.json(sc, DEFAULT_TIMEOUT, Shell::Plain).await
    }
    async fn ack(self, sc: String) -> Res<()> {
        decode_ack(&self.0.run(self.1, RemoteCall::new(sc)).await?)
    }
    async fn fld<V: DeserializeOwned>(self, sc: String, k: &str) -> Res<V> {
        field(&self.0.run(self.1, RemoteCall::new(sc)).await?, k)
    }
    pub async fn connection_test(self, dd: Option<&str>) -> ConnectionTest {
        #[derive(Deserialize)]
        struct Raw {
            home: String,
            #[serde(flatten)]
            system: RemoteSystem,
            #[serde(flatten)]
            base: ConnectionTest,
        }
        let sc = f1(
            CONNECTION_TEST,
            "%%DATA_DIR%%",
            dd.map(quote).unwrap_or_default(),
        );
        match self.json::<Raw>(sc, DEFAULT_TIMEOUT, Shell::Login).await {
            Ok(mut f) => {
                (f.base.ok, f.base.home, f.base.system) = (true, Some(f.home), Some(f.system));
                f.base
            }
            Err(e) => ConnectionTest::refused(e),
        }
    }
    pub async fn probe_connection(self) -> ConnectionTest {
        let c = RemoteCall::within("true", Duration::from_secs(12));
        match self.0.run(self.1, c).await {
            Ok(o) if o.status == 0 => ConnectionTest {
                ok: true,
                ..Default::default()
            },
            Ok(_) => ConnectionTest::refused(HostError::remote_command("SSH 连接检测命令未成功")),
            Err(e) => ConnectionTest::refused(e),
        }
    }
    pub async fn installed_versions(self, dir: &str, known: &[&str]) -> Res<RemoteVersions> {
        let ks = known.join("\n");
        let sc = fill_q(
            INSTALLED_VERSIONS,
            &[("%%PATH%%", dir), ("%%VERSIONS%%", &ks)],
        );
        self.rj(sc).await
    }
    pub async fn available_versions(self, reg: &str) -> Res<Val> {
        self.json(
            fq(AVAILABLE_VERSIONS, "%%REGISTRY%%", reg),
            NPM_TIMEOUT,
            Shell::Login,
        )
        .await
    }
    async fn read_tail(
        self,
        log: &str,
        off: u64,
        pid: i32,
        wait: u64,
        mode: (bool, bool),
    ) -> Res<(Vec<u8>, u64, bool, Option<String>)> {
        let rdy = if mode.0 {
            READ_INSTANCE_READY
        } else {
            "dsh_ready="
        };
        let slots = [
            ("%%SKIP%%", mode.1.to_string()),
            ("%%LOG%%", quote(log)),
            ("%%OFFSET%%", off.to_string()),
            ("%%PID%%", pid.to_string()),
            ("%%WAIT%%", wait.to_string()),
            ("%%MAX%%", MAX_TAIL_BYTES.to_string()),
            ("%%READ_READY%%", rdy.into()),
        ];
        let c: RawTail = self
            .json(
                fill(TAIL, &slots),
                Duration::from_secs(wait + 30),
                Shell::Plain,
            )
            .await?;
        let bytes = b64_dec(&c.data, "远端日志无法解码")?;
        Ok((bytes, c.offset, c.alive, decode_ready_url(&c.ready)?))
    }
    pub async fn tail(self, log: &str, off: u64, pid: i32, wait: u64, rdy: bool) -> Res<TailChunk> {
        let (bytes, offset, alive, ready_url) =
            self.read_tail(log, off, pid, wait, (rdy, true)).await?;
        Ok(TailChunk {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            offset,
            alive,
            ready_url,
        })
    }
    pub async fn read_install_log_page(
        self,
        log: &str,
        off: u64,
        pid: i32,
        wait: u64,
    ) -> Res<InstallLogPage> {
        let (bytes, _, alive, _) = self.read_tail(log, off, pid, wait, (false, false)).await?;
        let offset = off
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| HostError::remote_command("远端安装日志的读取位置超出范围"))?;
        Ok(InstallLogPage {
            bytes,
            offset,
            alive,
        })
    }
    pub async fn alive(self, pid: i32) -> Res<bool> {
        self.fld(f1(ALIVE, "%%PID%%", pid), "alive").await
    }
    pub async fn port_owner(self, port: u16) -> Res<Option<RemotePortOwner>> {
        #[derive(Deserialize)]
        struct A {
            occupied: bool,
            #[serde(flatten)]
            owner: RemotePortOwner,
            #[serde(default)]
            error: Option<String>,
        }
        let a: A = self.rj(f1(PORT_OWNER, "%%PORT%%", port)).await?;
        if let Some(e) = a.error {
            return Err(HostError::remote_command(format!(
                "在那台机器上探测端口占用失败：{e}"
            )));
        }
        Ok(a.occupied.then_some(a.owner))
    }
    pub async fn mint_headers(self, url: &str) -> Res<RemoteMint> {
        self.rj(fq(MINT_REMOTE, "%%URL%%", url)).await
    }
    pub async fn tailscale_probe(self) -> Res<RemoteOutput> {
        let c = RemoteCall::within(TAILSCALE_PROBE, Duration::from_secs(15)).with_login_shell();
        self.0.run(self.1, c).await
    }
    pub async fn log_size(self, log: &str) -> Res<u64> {
        self.fld(fq(LOG_SIZE, "%%LOG%%", log), "offset").await
    }
    pub async fn process_start_time(self, pid: i32) -> Res<Option<u64>> {
        Ok(self.observe_process_start(pid).await?.started_at)
    }
    pub async fn observe_process_start(self, pid: i32) -> Res<ProcessStart> {
        self.rj(start_time_script(pid)).await
    }
    pub async fn cli_layout(self, dir: &Path) -> Res<(bool, bool)> {
        let p = cli_layout_probe(dir);
        let s = format!("{p}\nprintf '{MARK}{{\"checkout\":%s,\"ready\":%s}}{END}' \"$dsh_checkout\" \"$dsh_ready\"");
        let v: Val = self.rj(s).await?;
        Ok((
            v["checkout"].as_bool().unwrap_or(false),
            v["ready"].as_bool().unwrap_or(false),
        ))
    }
    pub async fn read_file_optional(self, path: &str) -> Res<Option<Vec<u8>>> {
        let o = self
            .0
            .run(self.1, RemoteCall::new(read_file_script(path)))
            .await?;
        if o.status == 2 {
            Ok(None)
        } else {
            decode_blob(&o).map(Some)
        }
    }
    pub async fn remove_dir(self, path: &str) -> Res<()> {
        self.ack(fq(REMOVE_DIR, "%%PATH%%", path)).await
    }
    pub async fn npm_has_version(self, ver: &str, reg: Option<&str>) -> Res<bool> {
        let r = reg
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("--registry {}", quote(s)))
            .unwrap_or_default();
        let sc = f1(NPM_VERSION_LIST, "%%REGISTRY%%", r);
        let list: Vec<String> = self.json(sc, NPM_TIMEOUT, Shell::Login).await?;
        Ok(list.iter().any(|v| v == ver))
    }
    pub async fn environment(
        self,
        node: Option<&str>,
        pnpm: Option<&str>,
    ) -> Res<RemoteEnvironment> {
        let sc = environment_script_with(node, pnpm, &fallback_bins());
        self.json(sc, NPM_TIMEOUT, Shell::Login).await
    }
    pub async fn probe_manual_tool(self, path: &str) -> Res<ManualProbe> {
        let v: Val = self.rj(fq(MANUAL_TOOL, "%%PATH%%", path)).await?;
        Ok(
            match (
                v["exists"].as_bool().unwrap_or(false),
                v["version"].as_str(),
            ) {
                (_, Some(ver)) => ManualProbe::Version(ver.into()),
                (true, None) => ManualProbe::Unusable,
                _ => ManualProbe::Missing,
            },
        )
    }
    pub async fn path_link(self, act: &str, ver: Option<&str>, vers: &[&str]) -> Res<()> {
        let slots = [
            ("%%ACTION%%", act.into()),
            ("%%VERSION%%", ver.map(quote).unwrap_or_default()),
            ("%%VERSIONS%%", quote(&vers.join("\n"))),
        ];
        self.ack(fill(PATH_LINK, &slots)).await
    }
    pub async fn create_profile(self, dir: &str, name: &str, homes: &str, ud: bool) -> Res<String> {
        let slots = [
            ("%%PROFILES%%", quote(dir)),
            ("%%NAME%%", quote(name)),
            ("%%HOMES%%", quote(homes)),
            ("%%USER_DEFAULT%%", ud.to_string()),
        ];
        self.fld(fill(CREATE_PROFILE, &slots), "name").await
    }
    pub async fn ensure_home_path(self, path: &str) -> Res<String> {
        self.fld(fq(HOME_PATH, "%%PATH%%", path), "path").await
    }
    pub async fn user_home(self) -> Res<RemoteUserHome> {
        self.rj(fill(USER_HOME, &[])).await
    }
    pub async fn list_profiles_info(self, dir: &str) -> Res<RemoteProfiles> {
        let mut p: RemoteProfiles = self.rj(profiles_script(dir)).await?;
        p.profiles.sort();
        Ok(p)
    }
    pub async fn list_profiles(self, dir: &str) -> Res<Vec<String>> {
        Ok(self.list_profiles_info(dir).await?.profiles)
    }
    pub async fn copy_profile(self, from: &str, to: &str) -> Res<()> {
        self.ack(transfer_profile(false, from, to)).await
    }
    pub async fn rename_profile(self, from: &str, to: &str) -> Res<()> {
        self.ack(transfer_profile(true, from, to)).await
    }
    pub async fn delete_profile(self, path: &str) -> Res<()> {
        self.ack(fq(DELETE_PROFILE, "%%PATH%%", path)).await
    }
    pub async fn read_files(self, paths: &[String]) -> Res<Vec<Option<Vec<u8>>>> {
        let fs: Vec<Option<String>> = self
            .fld(fq(READ_FILES, "%%PATHS%%", &paths.join("\n")), "files")
            .await?;
        fs.into_iter()
            .map(|v| {
                v.map(|s| b64_dec(&s, "那台机器上的文件内容不是 base64"))
                    .transpose()
            })
            .collect()
    }
    pub async fn profile_packages(self, dir: &str) -> Res<RemoteProfilePackages> {
        let v: Val = self.rj(fq(PROFILE_PACKAGES, "%%PATH%%", dir)).await?;
        let manifest = v["manifest"].as_str().and_then(|d| {
            base64::engine::general_purpose::STANDARD
                .decode(d.as_bytes())
                .ok()
        });
        let installed = v["installed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| {
                let (n, ver) = (
                    r["name"].as_str()?,
                    r["version"].as_str().filter(|s| !s.is_empty())?,
                );
                Some((n.into(), ver.into()))
            })
            .collect();
        Ok(RemoteProfilePackages {
            manifest,
            installed,
        })
    }
    pub async fn stop_run(self, pid: i32, started: Option<u64>, wait: u64) -> Res<StopOutcome> {
        let st = started.map_or_else(|| "null".into(), |v| v.to_string());
        let sc = fill(
            STOP_RUN,
            &[
                ("%%PID%%", pid.to_string()),
                ("%%STARTED%%", st),
                ("%%WAIT%%", wait.to_string()),
            ],
        );
        let v: Val = self
            .json(sc, Duration::from_secs(wait + 30), Shell::Plain)
            .await?;
        Ok(match v["outcome"].as_str().unwrap_or("") {
            "stopped" => StopOutcome::Stopped,
            "gone" => StopOutcome::Gone,
            "reused" => StopOutcome::Reused {
                now: v["started_at"].as_u64(),
                recorded: started,
            },
            "unreadable" => StopOutcome::Unreadable,
            "unprepared" => StopOutcome::Unprepared,
            "refused" => StopOutcome::Refused,
            "lingering" => StopOutcome::Lingering,
            o => {
                return Err(HostError::remote_command(format!(
                    "那台机器给的停止结果是未知的：{o}"
                )))
            }
        })
    }
    pub async fn stdout_tail(self, log: &str, pid: i32, max: usize) -> Res<StdoutTail> {
        let slots = [
            ("%%PID%%", pid.to_string()),
            ("%%BYTES%%", max.to_string()),
            ("%%LOG%%", quote(log)),
            ("%%READ_READY%%", READ_INSTANCE_READY.into()),
        ];
        let a: RawTail = self.rj(fill(STDOUT_TAIL, &slots)).await?;
        let b = b64_dec(&a.data, "远端输出无法解码")?;
        Ok(StdoutTail {
            path: a.path,
            text: String::from_utf8_lossy(&b).into_owned(),
            ready_url: decode_ready_url(&a.ready)?,
        })
    }
    pub async fn log_tail(self, log: &str, max: usize) -> Res<LogTail> {
        let l: RawTail = self
            .rj(fill(
                LOG_TAIL,
                &[("%%LOG%%", quote(log)), ("%%BYTES%%", max.to_string())],
            ))
            .await?;
        let b = b64_dec(&l.data, "远端日志无法解码")?;
        Ok(LogTail {
            text: String::from_utf8_lossy(&b).into_owned(),
            exists: l.exists,
            omitted_prefix: l.omitted_prefix,
        })
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSystem {
    pub os: String,
    pub release: String,
    pub arch: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTool {
    pub path: String,
    pub version: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionTest {
    #[serde(skip_deserializing)]
    pub ok: bool,
    #[serde(skip_deserializing)]
    pub kind: Option<HostErrorKind>,
    #[serde(skip_deserializing)]
    pub message: Option<String>,
    #[serde(skip_deserializing)]
    pub system: Option<RemoteSystem>,
    #[serde(skip_deserializing)]
    pub home: Option<String>,
    pub data_dir: Option<String>,
    pub data_dir_problem: Option<String>,
    pub data_dir_exists: bool,
    pub node: Option<RemoteTool>,
    pub pnpm: Option<RemoteTool>,
}
impl ConnectionTest {
    fn refused(e: HostError) -> Self {
        Self {
            kind: Some(e.kind),
            message: Some(e.message),
            ..Default::default()
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteInstalledVersion {
    pub name: String,
    pub dir: String,
    pub bin_ready: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RemotePathLink {
    pub state: String,
    pub target: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RemoteVersions {
    pub versions: Vec<RemoteInstalledVersion>,
    #[serde(default)]
    pub link: RemotePathLink,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailChunk {
    pub text: String,
    pub offset: u64,
    pub alive: bool,
    pub ready_url: Option<String>,
}
pub(crate) struct InstallLogPage {
    pub bytes: Vec<u8>,
    pub offset: u64,
    pub alive: bool,
}
pub(crate) fn take_log_lines(pend: &mut String, lines: &mut Vec<String>) -> bool {
    while let Some(at) = pend.find('\n') {
        lines.push(pend[..at].trim_end_matches('\r').into());
        pend.drain(..=at);
    }
    if pend.len() <= MAX_LOG_LINE_BYTES {
        return false;
    }
    let end = pend.floor_char_boundary(CUT_LINE_PREFIX_BYTES.min(pend.len()));
    lines.push(pend[..end].into());
    pend.clear();
    true
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RemotePortOwner {
    pub pid: Option<i32>,
    pub command: String,
    #[serde(default)]
    pub args: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RemoteMint {
    pub status: u16,
    pub cookie: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct ProcessStart {
    pub started_at: Option<u64>,
    #[serde(default)]
    pub gone: bool,
}
fn cli_layout_probe(dir: &Path) -> String {
    let q = |p: PathBuf| quote(&pstr(&p));
    let (m, a, b) = (
        q(dir.join("apps/cli/package.json")),
        q(crate::launch::version_bin_for_layout(dir, true)),
        q(crate::launch::version_bin_for_layout(dir, false)),
    );
    format!("dsh_checkout=false; dsh_ready=false; if [ -f {m} ]; then dsh_checkout=true; dsh_bin={a}; else dsh_bin={b}; fi; [ -f \"$dsh_bin\" ] && [ -s \"$dsh_bin\" ] && dsh_ready=true")
}
pub(crate) struct InstallClaim {
    node: String,
    records: String,
    complete: String,
    owner: String,
    bin_probe: String,
    versions_dir: PathBuf,
    version_dir: PathBuf,
}
#[derive(Deserialize)]
pub(crate) struct InstallClaimStatus {
    pub complete: bool,
    #[serde(default)]
    pub rebuildable: bool,
}
impl InstallClaim {
    pub(crate) fn new(node: &Path, dd: &Path, vdir: &Path, ver: &str, tid: &str) -> Self {
        Self {
            node: pstr(node),
            records: pstr(&dd.join(".install-locks").join(format!("{ver}.owners"))),
            complete: pstr(&vdir.join(".dsh-launcher-install-complete")),
            owner: tid.into(),
            bin_probe: cli_layout_probe(vdir),
            versions_dir: dd.join("versions"),
            version_dir: vdir.into(),
        }
    }
    pub(crate) async fn acquire(&self, r: Rem<'_>) -> Res<InstallClaimStatus> {
        parse_marked(&self.run(r, "claim", &[]).await?)
    }
    pub(crate) async fn run_owned(&self, r: Rem<'_>, sc: String) -> Res<RemoteOutput> {
        self.run(r, "run", &["/bin/bash".into(), "-c".into(), sc])
            .await
    }
    pub(crate) async fn mark_complete(&self, r: Rem<'_>) -> Res<()> {
        let sc = format!("{}\n{COMPLETE_INSTALL}", self.bin_probe);
        let args = [
            "/bin/bash",
            "-c",
            &sc,
            "dsh-install-complete",
            &self.complete,
        ]
        .map(String::from);
        decode_ack(&self.run(r, "run", &args).await?)
    }
    pub(crate) async fn remove_version(&self, r: Rem<'_>) -> Res<()> {
        let d = &self.version_dir;
        let bad = d.parent() != Some(self.versions_dir.as_path())
            || d.components().any(|p| p == std::path::Component::ParentDir)
            || !d.is_absolute()
            || self
                .versions_dir
                .parent()
                .is_none_or(|p| p.parent().is_none());
        if bad {
            return Err(HostError::remote_command(format!(
                "拒绝删除远端版本目录之外的路径 {}",
                d.display()
            )));
        }
        let (ds, vq, rm) = (
            pstr(d),
            quote(&pstr(&self.versions_dir)),
            fq(REMOVE_DIR, "%%PATH%%", &pstr(d)),
        );
        let dq = quote(&ds);
        let sc = format!("if [ -L {vq} ] || [ -L {dq} ]; then printf '%s\\n' '版本目录路径含符号链接，已保留现场' >&2; exit 3; fi\n{rm}");
        decode_ack(&self.run_owned(r, sc).await?)
    }
    pub(crate) fn owned_argv(&self, argv: &[String]) -> Vec<String> {
        self.argv("run", argv)
    }
    fn argv(&self, act: &str, argv: &[String]) -> Vec<String> {
        let mut out: Vec<String> = [
            &self.node,
            "-e",
            INSTALL_COORDINATOR,
            "--",
            &self.records,
            &self.complete,
            &self.owner,
            act,
        ]
        .map(String::from)
        .into();
        out.extend_from_slice(argv);
        out
    }
    async fn run(&self, r: Rem<'_>, act: &str, argv: &[String]) -> Res<RemoteOutput> {
        let mut w: Vec<String> = [
            "/bin/bash",
            "-c",
            "setsid \"$@\" & wait \"$!\"",
            "dsh-install",
        ]
        .map(String::from)
        .into();
        w.extend(self.argv(act, argv));
        let o = r.0.run(r.1, RemoteCall::new(qjoin(&w, " "))).await?;
        if o.status != 0 {
            Err(failed(&o, "远端安装占位操作失败"))
        } else {
            Ok(o)
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RemoteSkipped {
    pub path: String,
    #[serde(default)]
    pub version: String,
    pub reason: String,
    #[serde(default)]
    pub major: Option<u64>,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct RemoteToolStatus {
    pub path: Option<String>,
    pub version: Option<String>,
    pub source: Option<String>,
    pub skipped: Vec<RemoteSkipped>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct RemoteEnvironment {
    pub shell: String,
    #[serde(default)]
    pub managers: Vec<String>,
    pub node: RemoteToolStatus,
    pub pnpm: RemoteToolStatus,
}
fn environment_script_with(node: Option<&str>, pnpm: Option<&str>, fb: &[&str]) -> String {
    let slots = [
        (
            "%%NODE_MIN%%",
            crate::runtime::RECOMMENDED_NODE_MAJOR.to_string(),
        ),
        ("%%PNPM_MIN%%", crate::runtime::MIN_PNPM_MAJOR.to_string()),
        ("%%MANUAL_NODE%%", node.map(quote).unwrap_or_default()),
        ("%%MANUAL_PNPM%%", pnpm.map(quote).unwrap_or_default()),
        ("%%FALLBACK%%", fb.join(":")),
    ];
    fill(ENVIRONMENT, &slots)
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManualProbe {
    Version(String),
    Missing,
    Unusable,
}
pub fn fallback_bins() -> Vec<&'static str> {
    FALLBACK_BINS.split(':').collect()
}
pub fn ssh_command(t: &str, recipe: &str) -> String {
    let (st, sh) = (crate::ssh::shell_target(t), crate::ssh::REMOTE_SHELL);
    let q = quote(&format!("{sh} -ilc \"{recipe}\""));
    format!("ssh {st} {q}")
}
pub(crate) fn directory_command(t: &str, path: &str) -> Res<String> {
    crate::ssh::validate_target(t)?;
    let mut r = crate::ssh::script_command(
        r#"case "$1" in "~") set -- "$HOME" ;; "~/"*) set -- "$HOME/${1:2}" ;; esac; ls -la -- "$1""#,
        Shell::Login,
    );
    r.extend(["bash".into(), quote(path)]);
    let (st, q) = (crate::ssh::shell_target(t), quote(&r.join(" ")));
    Ok(format!("ssh {st} {q}"))
}
pub fn node_install_recipe(m: &[String]) -> &'static str {
    let has = |x| m.iter().any(|y| y == x);
    if has("nvm") {
        "nvm install --lts"
    } else if has("fnm") {
        "fnm install --lts"
    } else if has("brew") {
        "brew install node"
    } else {
        "curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.1/install.sh | bash && export NVM_DIR=$HOME/.nvm && . $NVM_DIR/nvm.sh && nvm install --lts"
    }
}
pub fn pnpm_install_recipe() -> &'static str {
    "curl -fsSL https://get.pnpm.io/install.sh | sh -"
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RemoteUserHome {
    pub home: String,
    pub dsh_home: String,
    pub exists: bool,
}
#[derive(Debug, Deserialize)]
pub(crate) struct RemoteProfiles {
    pub profiles: Vec<String>,
    #[serde(default, rename = "user_default")]
    pub is_user_default: bool,
}
fn transfer_profile(ren: bool, from: &str, to: &str) -> String {
    let (op, vb) = if ren {
        ("mv \"$dsh_from\" \"$dsh_to\"", "改名")
    } else {
        (
            "mkdir -p \"$(dirname \"$dsh_to\")\" && cp -R \"$dsh_from\" \"$dsh_to\"",
            "复制",
        )
    };
    fill(
        TRANSFER_PROFILE,
        &[
            ("%%FROM%%", quote(from)),
            ("%%TO%%", quote(to)),
            ("%%OP%%", op.into()),
            ("%%VERB%%", vb.into()),
        ],
    )
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteProfilePackages {
    pub manifest: Option<Vec<u8>>,
    pub installed: std::collections::BTreeMap<String, String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped,
    Gone,
    Reused {
        now: Option<u64>,
        recorded: Option<u64>,
    },
    Unreadable,
    Unprepared,
    Refused,
    Lingering,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StdoutTail {
    pub path: Option<String>,
    pub text: String,
    pub ready_url: Option<String>,
}
fn decode_ready_url(enc: &str) -> Res<Option<String>> {
    if enc.is_empty() {
        return Ok(None);
    }
    base64::engine::general_purpose::STANDARD
        .decode(enc)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(Some)
        .ok_or_else(|| HostError::remote_command("远端实例就绪地址无法解码"))
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogTail {
    pub text: String,
    pub exists: bool,
    pub omitted_prefix: bool,
}
pub fn hello_script() -> String {
    "true".into()
}
pub fn profiles_script(dir: &str) -> String {
    fq(PROFILES, "%%DIR%%", dir)
}
pub fn read_file_script(p: &str) -> String {
    fq(READ_FILE, "%%PATH%%", p)
}
pub fn write_file_script(p: &str, c: &[u8]) -> String {
    fill_q(WRITE_FILE, &[("%%PATH%%", p), ("%%BASE64%%", &b64_enc(c))])
}
pub fn list_dir_script(p: &str) -> String {
    fq(LIST_DIR, "%%PATH%%", p)
}
pub fn stop_pid_script(pid: i32) -> String {
    f1(STOP_PID, "%%PID%%", pid)
}
pub fn stop_group_script(pid: i32) -> String {
    f1(STOP_GROUP, "%%PID%%", pid)
}
pub fn start_time_script(pid: i32) -> String {
    fill(
        START_TIME,
        &[
            ("%%PID%%", pid.to_string()),
            ("%%PROC_ROOT%%", quote("/proc")),
        ],
    )
}
pub(crate) fn replace_file_if_unchanged_script(p: &str, e: Option<&[u8]>, c: &[u8]) -> String {
    replace_file_script(p, e, c, LOCKED_REPLACEMENT_DIR)
}
pub(crate) fn replace_install_workspace_script(p: &str, e: Option<&[u8]>, c: &[u8]) -> String {
    replace_file_script(p, e, c, INSTALL_REPLACEMENT_DIR)
}
fn replace_file_script(p: &str, e: Option<&[u8]>, c: &[u8], st: &str) -> String {
    let exp = quote(&e.map_or_else(|| "missing".into(), b64_enc));
    let slots = [
        ("%%EXPECTED%%", exp),
        ("%%BASE64%%", quote(&b64_enc(c))),
        ("%%STAGING%%", st.into()),
        ("%%PATH%%", quote(p)),
    ];
    fill(REPLACE_FILE_IF_UNCHANGED, &slots)
}
pub fn spawn_script(argv: &[String], log: &str, pdirs: &[String]) -> String {
    let pp = if pdirs.is_empty() {
        String::new()
    } else {
        format!("export PATH={}:\"$PATH\"", qjoin(pdirs, ":"))
    };
    fill(
        SPAWN,
        &[
            ("%%LOG%%", quote(log)),
            ("%%ARGV%%", qjoin(argv, " ")),
            ("%%PATH_PREPEND%%", pp),
        ],
    )
}
pub(crate) fn instance_output_argv(node: &Path, log: &str, argv: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = [
        "/bin/bash",
        "-c",
        INSTANCE_OUTPUT,
        "dsh-instance-output",
        &pstr(node),
        INSTANCE_OUTPUT_FILTER,
        log,
    ]
    .map(String::from)
    .into();
    out.extend(argv);
    out
}
pub fn measured_argv(argv: &[String], cwd: &str) -> Vec<String> {
    let (d, cmd) = (quote(cwd), qjoin(argv, " "));
    vec![
        "/bin/sh".into(),
        "-c".into(),
        format!("mkdir -p {d} && cd {d} && {cmd}; printf '\\n{EXIT_MARK}%s{END}\\n' \"$?\""),
    ]
}
pub fn exit_status_of(l: &str) -> Option<i32> {
    l.trim()
        .strip_prefix(EXIT_MARK)?
        .strip_suffix(END)?
        .trim()
        .parse()
        .ok()
}
pub fn terminal_script(home: &str, env: &[(String, String)], pdirs: &[String]) -> String {
    let mut s = if pdirs.is_empty() {
        String::new()
    } else {
        format!("export PATH={}:\"$PATH\"\n", qjoin(pdirs, ":"))
    };
    for (k, v) in env {
        let qv = quote(v);
        s.push_str(&format!("export {k}={qv}\n"));
    }
    let qh = quote(home);
    s.push_str(&format!(
        "cd {qh}\nclear\nexec \"${{SHELL:-/bin/bash}}\" -l\n"
    ));
    s
}
pub fn terminal_command(t: &str, sc: &str) -> String {
    format!("ssh -t {} {}", crate::ssh::shell_target(t), quote(sc))
}
pub(crate) fn decode_file_replacement(o: &RemoteOutput) -> Res<bool> {
    field(o, "replaced")
}
pub fn decode_blob(o: &RemoteOutput) -> Res<Vec<u8>> {
    b64_dec(&field::<String>(o, "data")?, "远端文件内容无法解码")
}
pub fn decode_names(o: &RemoteOutput) -> Res<Vec<String>> {
    field(o, "entries")
}
pub fn decode_pid(o: &RemoteOutput) -> Res<i32> {
    field(o, "pid")
}
pub fn decode_ack(o: &RemoteOutput) -> Res<()> {
    let v: Val = parse_marked(o)?;
    if v["ok"]
        .as_bool()
        .ok_or_else(|| failed(o, "远端脚本的结果无法解析"))?
    {
        return Ok(());
    }
    let msg = v["error"]
        .as_str()
        .filter(|w| !w.trim().is_empty())
        .unwrap_or("远端拒绝了这次写入");
    Err(HostError::remote_command(msg))
}
const ESCAPER: &str =
    r#"dsh_esc() { printf '%s' "$1" | tr -d '\000-\037' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'; }"#;
const SETTLE_PATH: &str = r#"dsh_settle() { dsh_r=${1#/}; dsh_o=; while [ -n "$dsh_r" ]; do dsh_p=${dsh_r%%/*}; [ "$dsh_r" = "$dsh_p" ] && dsh_r= || dsh_r=${dsh_r#*/}; case "$dsh_p" in ''|.) ;; ..) dsh_o=${dsh_o%/*} ;; *) dsh_o="$dsh_o/$dsh_p" ;; esac; done; printf '%s' "${dsh_o:-/}"; }"#;
const CONNECTION_TEST: &str = r#"set -u; %%ESC%%; %%SETTLE%%
dsh_tool() { dsh_p=$(command -v "$1" 2>/dev/null || true); [ -n "$dsh_p" ] || { printf 'null'; return 0; }; dsh_v=$("$dsh_p" --version 2>/dev/null | head -n 1 || true); printf '{"path":"%s","version":"%s"}' "$(dsh_esc "$dsh_p")" "$(dsh_esc "$dsh_v")"; }; dsh_configured=%%DATA_DIR%%; [ -n "$dsh_configured" ] || dsh_configured='~/.local/share/dsh-launcher'; dsh_prob=; case "$dsh_configured" in '~') dsh_data="${HOME:-}" ;; '~/'*) dsh_data="${HOME:-}/${dsh_configured#\~/}" ;; '~'*) dsh_data=; dsh_prob="不支持 ~用户名 形式的路径：$dsh_configured" ;; /*) dsh_data="$dsh_configured" ;; *) dsh_data=; dsh_prob="请填写绝对路径（以 / 开头），或用 ~ 表示那台机器的家目录：$dsh_configured" ;; esac; if [ -n "$dsh_prob" ]; then dsh_dj='"data_dir":null,"data_dir_problem":"'"$(dsh_esc "$dsh_prob")"'"'; dsh_ex=false; else dsh_data=$(dsh_settle "$dsh_data"); dsh_dj='"data_dir":"'"$(dsh_esc "$dsh_data")"'","data_dir_problem":null'; [ -d "$dsh_data" ] && dsh_ex=true || dsh_ex=false; fi; printf '<<<DSH-JSON>>>{"os":"%s","release":"%s","arch":"%s","home":"%s",%s,"data_dir_exists":%s,"node":%s,"pnpm":%s}<<<DSH-END>>>' "$(dsh_esc "$(uname -s)")" "$(dsh_esc "$(uname -r)")" "$(dsh_esc "$(uname -m)")" "$(dsh_esc "${HOME:-}")" "$dsh_dj" "$dsh_ex" "$(dsh_tool node)" "$(dsh_tool pnpm)""#;
const LINK_STATE: &str = r#"dsh_marker=%%MARKER%%; dsh_link="${HOME:-}/.local/bin/dsh"; dsh_in_v() { [ -n "$2" ] || return 1; dsh_oifs=$IFS; IFS='
'; for dsh_k in $dsh_versions; do if [ "$1" = eq ]; then [ "$dsh_k" = "$2" ] && { IFS=$dsh_oifs; return 0; }; else case "$2" in "$dsh_k"|"$dsh_k"/*) IFS=$dsh_oifs; return 0 ;; esac; fi; done; IFS=$dsh_oifs; return 1; }; dsh_state=absent; dsh_target=; if [ -L "$dsh_link" ]; then dsh_state=symlink; dsh_raw=$(readlink "$dsh_link" 2>/dev/null || true); case "$dsh_raw" in /*) dsh_target="$dsh_raw" ;; *) dsh_target="$(dirname "$dsh_link")/$dsh_raw" ;; esac; elif [ -e "$dsh_link" ]; then dsh_state=foreign; if [ -f "$dsh_link" ]; then dsh_w=$(head -n 3 "$dsh_link" 2>/dev/null | sed -n "s|^$dsh_marker[[:space:]]*\(.*\)$|\1|p" | head -n 1 | tr -d '\r'); [ -n "$dsh_w" ] && dsh_in_v eq "$dsh_w" && { dsh_state=script; dsh_target="$dsh_w"; }; fi; fi; dsh_ours=false; case "$dsh_state" in symlink) dsh_in_v p "$dsh_target" && dsh_ours=true ;; script) dsh_ours=true ;; esac"#;
const INSTALLED_VERSIONS: &str = r#"set -u; %%ESC%%; dsh_versions_dir=%%PATH%%; dsh_versions=%%VERSIONS%%
%%LINK%%
dsh_rows=; dsh_sep=; for dsh_e in "$dsh_versions_dir"/*; do [ -d "$dsh_e" ] || continue; [ -f "$dsh_e/apps/cli/package.json" ] && dsh_b="$dsh_e/apps/cli/lib/bin.js" || dsh_b="$dsh_e/node_modules/@deepseek-ai/dsh/lib/bin.js"; [ -s "$dsh_b" ] && dsh_r=true || dsh_r=false; dsh_rows="$dsh_rows$dsh_sep{\"name\":\"$(dsh_esc "${dsh_e##*/}")\",\"dir\":\"$(dsh_esc "$dsh_e")\",\"bin_ready\":$dsh_r}"; dsh_sep=,; done; printf '<<<DSH-JSON>>>{"versions":[%s],"link":{"state":"%s","target":"%s"}}<<<DSH-END>>>' "$dsh_rows" "$dsh_state" "$(dsh_esc "$dsh_target")""#;
const AVAILABLE_VERSIONS: &str = r#"set -u; dsh_reg=%%REGISTRY%%; dsh_curl=$(command -v curl 2>/dev/null || true); if [ -n "$dsh_curl" ]; then dsh_json=$("$dsh_curl" -fsSL --max-time 15 -H 'Accept: application/vnd.npm.install-v1+json, application/json;q=0.9' "${dsh_reg%/}/@deepseek-ai%2Fdsh" 2>/dev/null || true); case "$dsh_json" in *'"versions"'*) printf '<<<DSH-JSON>>>%s<<<DSH-END>>>' "$dsh_json"; exit 0 ;; esac; fi; dsh_npm=$(command -v npm 2>/dev/null || true); [ -n "$dsh_npm" ] || { printf '这台机器上没有 npm\n' >&2; exit 2; }; dsh_json=$("$dsh_npm" view @deepseek-ai/dsh versions time --json --registry "$dsh_reg" 2>/dev/null) && [ -n "$dsh_json" ] || { printf 'npm view 没有从 %s 拿到版本列表\n' "$dsh_reg" >&2; exit 3; }; printf '<<<DSH-JSON>>>%s<<<DSH-END>>>' "$dsh_json""#;
const ENVIRONMENT: &str = r#"set -u; %%ESC%%; dsh_node_min=%%NODE_MIN%%; dsh_pnpm_min=%%PNPM_MIN%%; dsh_manual_node=%%MANUAL_NODE%%; dsh_manual_pnpm=%%MANUAL_PNPM%%; dsh_fallback=%%FALLBACK%%
dsh_ver() { [ -f "$1" ] || return 1; dsh_s=$("$1" --version 2>/dev/null | head -n 1); [ -n "$dsh_s" ] || return 1; printf '%s' "$dsh_s"; }
dsh_cands() { [ -n "$2" ] && printf 'manual\t%s\n' "$2"; dsh_ifs=$IFS; IFS=:; for d in $PATH; do [ -n "$d" ] && printf 'system\t%s\n' "$d/$1"; done; for d in $dsh_fallback; do IFS=$dsh_ifs; [ -n "$d" ] || { IFS=:; continue; }; case "$d" in *\**) for h in $(ls -d "$d" 2>/dev/null | sort -Vr); do printf 'fallback\t%s\n' "$h/$1"; done ;; *) printf 'fallback\t%s\n' "$d/$1" ;; esac; IFS=:; done; IFS=$dsh_ifs; }
dsh_pick() { dsh_ts=; dsh_tp=; dsh_tv=; dsh_bs=; dsh_bp=; dsh_bv=; dsh_sk=; dsh_sep=; while read -r s p; do case "${p%/*}" in *:*) [ "$s" = manual ] && { dsh_sk="$dsh_sk$dsh_sep{\"path\":\"$(dsh_esc "$p")\",\"version\":\"\",\"reason\":\"invalid-path-directory\"}"; dsh_sep=,; }; continue ;; esac; v=$(dsh_ver "$p") || { [ "$s" = manual ] && { dsh_sk="$dsh_sk$dsh_sep{\"path\":\"$(dsh_esc "$p")\",\"version\":\"\",\"reason\":\"unusable\"}"; dsh_sep=,; }; continue; }; m=$(printf '%s' "$v" | sed -e 's/^v//' | cut -d. -f1 | tr -cd '0-9'); if [ -z "$m" ]; then [ "$5" = yes ] && { dsh_sk="$dsh_sk$dsh_sep{\"path\":\"$(dsh_esc "$p")\",\"version\":\"$(dsh_esc "$v")\",\"reason\":\"unparsable\"}"; dsh_sep=,; continue; }; elif [ "$m" -lt "$2" ]; then dsh_sk="$dsh_sk$dsh_sep{\"path\":\"$(dsh_esc "$p")\",\"version\":\"$(dsh_esc "$v")\",\"reason\":\"below-minimum\",\"major\":$m}"; dsh_sep=,; dsh_bs=$s; dsh_bp=$p; dsh_bv=$v; continue; fi; dsh_ts=$s; dsh_tp=$p; dsh_tv=$v; break; done < <(dsh_cands "$1" "$3"); [ -z "$dsh_tp" ] && [ "$4" = yes ] && [ -n "$dsh_bp" ] && { dsh_ts=$dsh_bs; dsh_tp=$dsh_bp; dsh_tv=$dsh_bv; }; [ -z "$dsh_tp" ] && printf '{"path":null,"version":null,"source":null,"skipped":[%s]}' "$dsh_sk" || printf '{"path":"%s","version":"%s","source":"%s","skipped":[%s]}' "$(dsh_esc "$dsh_tp")" "$(dsh_esc "$dsh_tv")" "$dsh_ts" "$dsh_sk"; }
dsh_mgrs=; dsh_ms=; [ -d "${HOME:-}/.nvm" ] && { dsh_mgrs="${dsh_mgrs}${dsh_ms}\"nvm\""; dsh_ms=,; }; { [ -d "${HOME:-}/.fnm" ] || [ -d "${HOME:-}/.local/share/fnm" ]; } && { dsh_mgrs="${dsh_mgrs}${dsh_ms}\"fnm\""; dsh_ms=,; }; { [ -x /home/linuxbrew/.linuxbrew/bin/brew ] || [ -x /usr/local/bin/brew ]; } && { dsh_mgrs="${dsh_mgrs}${dsh_ms}\"brew\""; dsh_ms=,; }; printf '<<<DSH-JSON>>>{"shell":"%s","managers":[%s],"node":%s,"pnpm":%s}<<<DSH-END>>>' "$(dsh_esc "${BASH:-/bin/bash}")" "$dsh_mgrs" "$(dsh_pick node "$dsh_node_min" "$dsh_manual_node" yes no)" "$(dsh_pick pnpm "$dsh_pnpm_min" "$dsh_manual_pnpm" no yes)""#;
const MANUAL_TOOL: &str = r#"set -u; %%ESC%%; dsh_p=%%PATH%%; dsh_ex=false; dsh_v=; [ -f "$dsh_p" ] && { dsh_ex=true; dsh_v=$("$dsh_p" --version 2>/dev/null | head -n 1); }; [ -n "$dsh_v" ] && dsh_s="\"$(dsh_esc "$dsh_v")\"" || dsh_s=null; printf '<<<DSH-JSON>>>{"exists":%s,"version":%s}<<<DSH-END>>>' "$dsh_ex" "$dsh_s""#;
const HOME_PATH: &str = r#"set -u; %%ESC%%; %%SETTLE%%; dsh_raw=%%PATH%%; case "$dsh_raw" in '~') dsh_req="${HOME:-}" ;; '~/'*) dsh_req="${HOME:-}/${dsh_raw#\~/}" ;; '~'*) printf '不支持 ~用户名 形式的路径：%s\n' "$dsh_raw" >&2; exit 2 ;; *) dsh_req="$dsh_raw" ;; esac; case "$dsh_req" in /*) ;; *) printf '请填写绝对路径（以 / 开头）：%s\n' "$dsh_raw" >&2; exit 3 ;; esac; dsh_path=$(dsh_settle "$dsh_req"); [ -e "$dsh_path" ] && [ ! -d "$dsh_path" ] && { printf '这个路径上已经有一个文件：%s\n' "$dsh_path" >&2; exit 4; }; mkdir -p "$dsh_path" || { printf '不能创建这个目录：%s\n' "$dsh_path" >&2; exit 5; }; [ -w "$dsh_path" ] || { printf '这个目录不可写：%s\n' "$dsh_path" >&2; exit 6; }; printf '<<<DSH-JSON>>>{"path":"%s"}<<<DSH-END>>>' "$(dsh_esc "$dsh_path")""#;
const USER_HOME: &str = r#"set -u; %%ESC%%; dsh_uh=${HOME:-}; dsh_dh=; dsh_ex=false; [ -n "$dsh_uh" ] && [ -d "$dsh_uh/.dsh" ] && { dsh_dh="$dsh_uh/.dsh"; dsh_ex=true; }; printf '<<<DSH-JSON>>>{"home":"%s","dsh_home":"%s","exists":%s}<<<DSH-END>>>' "$(dsh_esc "$dsh_uh")" "$(dsh_esc "$dsh_dh")" "$dsh_ex""#;
const PROFILES: &str = r#"set -u; %%ESC%%; dsh_dir=%%DIR%%; dsh_u() { printf '无法读取远端 Profile 目录：%s\n' "$dsh_dir" >&2; exit 2; }; if [ ! -e "$dsh_dir" ] && [ ! -L "$dsh_dir" ]; then dsh_p=$(dirname "$dsh_dir") || dsh_u; while [ ! -e "$dsh_p" ] && [ ! -L "$dsh_p" ]; do dsh_p=$(dirname "$dsh_p") || dsh_u; done; [ -d "$dsh_p" ] && [ -x "$dsh_p" ] || dsh_u; else [ -d "$dsh_dir" ] && [ -x "$dsh_dir" ] && ls -a "$dsh_dir" >/dev/null || dsh_u; fi; dsh_names=; dsh_sep=; for e in "$dsh_dir"/*/ "$dsh_dir"/.[!.]*/ "$dsh_dir"/..?*/; do [ -d "$e" ] || continue; n=${e%/}; n=${n##*/}; case "$n" in node_modules|__temp__) continue ;; esac; dsh_names="$dsh_names$dsh_sep\"$(dsh_esc "$n")\""; dsh_sep=,; done; dsh_ud=false; if [ "$dsh_dir" = "~/.dsh/profiles" ]; then dsh_ud=true; elif [ -n "${HOME:-}" ]; then if [ "$dsh_dir" = "${HOME%/}/.dsh/profiles" ]; then dsh_ud=true; elif [ -d "${HOME%/}/.dsh" ] && [ -d "$(dirname "$dsh_dir")" ]; then rh=$(cd "$(dirname "$dsh_dir")" 2>/dev/null && pwd -P); rd=$(cd "${HOME%/}/.dsh" 2>/dev/null && pwd -P); [ -n "$rh" ] && [ "$rh" = "$rd" ] && dsh_ud=true; fi; fi; printf '<<<DSH-JSON>>>{"profiles":[%s],"user_default":%s}<<<DSH-END>>>' "$dsh_names" "$dsh_ud""#;
const TRANSFER_PROFILE: &str = r#"set -u; dsh_from=%%FROM%%; dsh_to=%%TO%%; [ -d "$dsh_from" ] || { printf '远端没有这个 Profile 目录：%s\n' "$dsh_from" >&2; exit 2; }; [ ! -e "$dsh_to" ] || { printf '远端已经有这个目录：%s\n' "$dsh_to" >&2; exit 3; }; %%OP%% || { printf '%%VERB%%失败：%s -> %s\n' "$dsh_from" "$dsh_to" >&2; exit 5; }; printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'"#;
const DELETE_PROFILE: &str = r#"set -u; dsh_t=%%PATH%%; [ ! -e "$dsh_t" ] || [ -d "$dsh_t" ] || { printf '远端没有这个 Profile 目录：%s\n' "$dsh_t" >&2; exit 2; }; rm -rf "$dsh_t" || { printf '删除失败：%s\n' "$dsh_t" >&2; exit 3; }; printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'"#;
const CREATE_PROFILE: &str = r#"set -u; %%ESC%%; dsh_profiles=%%PROFILES%%; dsh_name=%%NAME%%; dsh_ud=%%USER_DEFAULT%%; dsh_homes=%%HOMES%%; dsh_refuse() { printf '<<<DSH-JSON>>>{"ok":false,"error":"%s"}<<<DSH-END>>>' "$(dsh_esc "$1")"; exit 3; }; [ -d "$dsh_profiles" ] || mkdir -p "$dsh_profiles" || dsh_refuse "创建 profiles 目录失败：$dsh_profiles"; dsh_target="$dsh_profiles/$dsh_name"; [ ! -e "$dsh_target" ] || dsh_refuse "Profile「$dsh_name」已存在"; dsh_scrub() { p="$1/cordis.patch.yml"; [ -f "$p" ] || return 0; n=$(awk '/^- id:/ { b=($0 ~ /^- id: webserver/); print; next } b && /^[[:space:]]*port:/ { match($0,/^[[:space:]]*/); print substr($0,1,RLENGTH) "port: 0"; next } { print }' "$p"); [ -n "$n" ] && printf '%s\n' "$n" > "$p"; }; dsh_tpl=; [ "$dsh_profiles" = "${HOME:-}/.dsh/profiles" ] && dsh_ud=true; if [ "$dsh_ud" != true ] && [ -d "$dsh_profiles/__temp__" ]; then dsh_tpl="$dsh_profiles/__temp__"; elif [ "$dsh_ud" != true ] && [ -d "$dsh_profiles/web" ]; then dsh_tpl="$dsh_profiles/__temp__"; cp -R "$dsh_profiles/web" "$dsh_tpl" || dsh_refuse '初始化模板失败'; dsh_scrub "$dsh_tpl"; else for c in "$dsh_homes"/*/profiles/__temp__; do [ -d "$c" ] && { dsh_tpl="$c"; break; }; done; [ -n "$dsh_tpl" ] || dsh_refuse '未找到可用的 Profile __temp__ 模板，请先安装至少一个 DSH 版本'; fi; cp -R "$dsh_tpl" "$dsh_target" || dsh_refuse '创建 Profile 失败'; printf '<<<DSH-JSON>>>{"ok":true,"name":"%s"}<<<DSH-END>>>' "$(dsh_esc "$dsh_name")""#;
const PATH_LINK: &str = r#"set -u; dsh_action=%%ACTION%%; dsh_version=%%VERSION%%; dsh_versions=%%VERSIONS%%; [ -n "${HOME:-}" ] || { printf '读不到那台机器的 HOME，无法定位 ~/.local/bin\n' >&2; exit 2; }
%%LINK%%
dsh_rm() { { [ -e "$dsh_link" ] || [ -L "$dsh_link" ]; } || return 0; rm -f "$dsh_link" || { printf '删除 %s 失败\n' "$dsh_link" >&2; exit 6; }; }; dsh_ok() { printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'; }
case "$dsh_action" in
  unregister) [ "$dsh_state" = absent ] && { dsh_ok; exit 0; }; if [ "$dsh_ours" != true ]; then [ "$dsh_state" = symlink ] && printf '~/.local/bin/dsh 指向 %s，不是启动器登记的版本，没有改动它\n' "$dsh_target" >&2 || printf '~/.local/bin/dsh 不是启动器登记的，没有改动它\n' >&2; exit 3; fi; dsh_rm; dsh_ok ;;
  unlink) if [ -n "$dsh_version" ] && [ "$dsh_ours" = true ]; then case "$dsh_target" in "$dsh_version"|"$dsh_version"/*) dsh_rm ;; esac; fi; dsh_ok ;;
  register) if [ "$dsh_state" != absent ] && [ "$dsh_ours" != true ]; then [ "$dsh_state" = symlink ] && printf '~/.local/bin/dsh 已经指向 %s，不是启动器安装的版本；先把它移走再登记\n' "$dsh_target" >&2 || printf '~/.local/bin/dsh 已经存在，而且不是启动器登记的；先把它移走再登记\n' >&2; exit 4; fi; dsh_entry="$dsh_version/node_modules/.bin/dsh"; [ -f "$dsh_version/apps/cli/package.json" ] && dsh_bin="$dsh_version/apps/cli/lib/bin.js" || dsh_bin="$dsh_version/node_modules/@deepseek-ai/dsh/lib/bin.js"; [ -f "$dsh_entry" ] && dsh_target="$dsh_entry" || dsh_target="$dsh_bin"; [ -f "$dsh_target" ] || { printf '这个版本没有 dsh 启动文件（%s），先把它装好再登记\n' "$dsh_target" >&2; exit 5; }; mkdir -p "$HOME/.local/bin" || { printf '建立 %s 失败\n' "$HOME/.local/bin" >&2; exit 6; }; dsh_rm; if [ -x "$dsh_target" ]; then ln -s "$dsh_target" "$dsh_link" || { printf '在 %s 建立 dsh 命令失败\n' "$dsh_link" >&2; exit 7; }; else printf '#!/bin/sh\n%s%s\nexec node %s "$@"\n' "$dsh_marker" "$dsh_version" "$(printf "'%s'" "$(printf '%s' "$dsh_target" | sed "s/'/'\\\\''/g")")" > "$dsh_link" || { printf '在 %s 建立 dsh 命令失败\n' "$dsh_link" >&2; exit 7; }; chmod 755 "$dsh_link" || { printf '设置 %s 的可执行权限失败\n' "$dsh_link" >&2; exit 8; }; fi; dsh_ok ;;
  *) printf '未知的登记操作：%s\n' "$dsh_action" >&2; exit 9 ;;
esac"#;
const PROFILE_PACKAGES: &str = r#"set -u; %%ESC%%; dsh_dir=%%PATH%%; dsh_node=$(command -v node 2>/dev/null || true); if [ -n "$dsh_node" ]; then "$dsh_node" -e 'const fs=require("fs"),p=require("path"),d=process.argv[1];let m=null;try{m=fs.readFileSync(p.join(d,"package.json")).toString("base64")}catch{}const inst=[],nm=p.join(d,"node_modules");const add=(n,dir)=>{try{const v=JSON.parse(fs.readFileSync(p.join(dir,"package.json"),"utf8")).version;inst.push({name:n,version:typeof v==="string"?v:""})}catch{}};try{for(const e of fs.readdirSync(nm,{withFileTypes:true})){if(e.name[0]==="."||(!e.isDirectory()&&!e.isSymbolicLink()))continue;const full=p.join(nm,e.name);if(e.name[0]==="@"){try{for(const s of fs.readdirSync(full,{withFileTypes:true})){if(s.isDirectory()||s.isSymbolicLink())add(e.name+"/"+s.name,p.join(full,s.name))}}catch{}}else add(e.name,full)}}catch{}process.stdout.write("<<<DSH-JSON>>>"+JSON.stringify({manifest:m,installed:inst})+"<<<DSH-END>>>")' "$dsh_dir" && exit 0; fi; dsh_manifest=null; [ -f "$dsh_dir/package.json" ] && dsh_manifest="\"$(base64 < "$dsh_dir/package.json" | tr -d '\n')\""; dsh_row() { p="$2/package.json"; [ -f "$p" ] || return 0; v=$(grep -o '"version"[[:space:]]*:[[:space:]]*"[^"]*"' "$p" 2>/dev/null | head -n 1 || true); [ -n "$v" ] || v=$(tr -d '\n' < "$p" | grep -o '"version"[[:space:]]*:[[:space:]]*"[^"]*"' | head -n 1 || true); v=$(printf '%s' "$v" | cut -d'"' -f4); dsh_rows="$dsh_rows$dsh_sep{\"name\":\"$(dsh_esc "$1")\",\"version\":\"$(dsh_esc "$v")\"}"; dsh_sep=,; }; dsh_rows=; dsh_sep=; dsh_nm="$dsh_dir/node_modules"; if [ -d "$dsh_nm" ]; then for e in "$dsh_nm"/*; do [ -d "$e" ] || continue; l=${e##*/}; case "$l" in .*) ;; @*) for i in "$e"/*; do [ -d "$i" ] && dsh_row "$l/${i##*/}" "$i"; done ;; *) dsh_row "$l" "$e" ;; esac; done; fi; printf '<<<DSH-JSON>>>{"manifest":%s,"installed":[%s]}<<<DSH-END>>>' "$dsh_manifest" "$dsh_rows""#;
const READ_FILES: &str = r#"set -u; set -f; dsh_paths=%%PATHS%%; dsh_rows=; dsh_sep=; dsh_oifs=$IFS; IFS='
'; for p in $dsh_paths; do [ -f "$p" ] && v="\"$(base64 < "$p" | tr -d '\n')\"" || v=null; dsh_rows="$dsh_rows$dsh_sep$v"; dsh_sep=,; done; IFS=$dsh_oifs; printf '<<<DSH-JSON>>>{"files":[%s]}<<<DSH-END>>>' "$dsh_rows""#;
const CHECK_ABSENT: &str = r#"dsh_check_absent() { p=$1; while [ "$p" != / ] && [ "$p" != . ]; do if [ -e "$p" ] || [ -L "$p" ]; then if [ "$p" = "$1" ] || [ ! -d "$p" ] || [ ! -x "$p" ]; then printf '无法读取远端文件：%s\n' "$1" >&2; return 1; fi; fi; p=$(dirname -- "$p") || return 1; done; }"#;
const READ_FILE: &str = r#"set -uo pipefail; %%ABSENT%%; dsh_path=%%PATH%%; if [ ! -f "$dsh_path" ]; then dsh_check_absent "$dsh_path" || exit 3; printf '远端没有这个文件：%s\n' "$dsh_path" >&2; exit 2; fi; dsh_data=$(base64 < "$dsh_path" | tr -d '\n') || exit 3; printf '<<<DSH-JSON>>>{"data":"%s"}<<<DSH-END>>>' "$dsh_data""#;
const REPLACE_FILE_IF_UNCHANGED: &str = r#"set -uo pipefail; %%ABSENT%%; dsh_path=%%PATH%%; dsh_expected=%%EXPECTED%%; umask 077; dsh_dir=$(dirname -- "$dsh_path") || exit 3; mkdir -p -- "$dsh_dir" || exit 3
%%STAGING%%
dsh_tmp="$dsh_stage/${dsh_path##*/}"; trap 'rm -f -- "$dsh_tmp"; rmdir -- "$dsh_stage"' EXIT; trap 'exit 3' HUP INT TERM; if [ -f "$dsh_path" ] && [ ! -L "$dsh_path" ]; then dsh_cur=$(base64 < "$dsh_path" | tr -d '\n') || exit 3; else dsh_check_absent "$dsh_path" || exit 3; dsh_cur=missing; fi; [ "$dsh_cur" = "$dsh_expected" ] || { printf '<<<DSH-JSON>>>{"replaced":false}<<<DSH-END>>>'; exit 0; }; printf %s %%BASE64%% | base64 -d > "$dsh_tmp" || exit 3; mv -f -- "$dsh_tmp" "${dsh_dir%/}/" || exit 3; printf '<<<DSH-JSON>>>{"replaced":true}<<<DSH-END>>>'"#;
const LOCKED_REPLACEMENT_DIR: &str = r#"dsh_lock="$dsh_path.lock.d"; dsh_wait=0; until dsh_err=$(mkdir -- "$dsh_lock" 2>&1); do if [ -L "$dsh_lock" ] || { [ -e "$dsh_lock" ] && [ ! -d "$dsh_lock" ]; }; then printf '远端文件锁不是普通目录：%s\n' "$dsh_lock" >&2; exit 3; fi; if [ "$dsh_wait" -ge 100 ] || [ ! -w "$dsh_dir" ] || [ ! -x "$dsh_dir" ]; then printf '无法锁定远端文件（%s）：%s\n' "$dsh_lock" "$dsh_err" >&2; exit 3; fi; sleep 0.1 || exit 3; dsh_wait=$((dsh_wait + 1)); done; dsh_stage="$dsh_lock""#;
const INSTALL_REPLACEMENT_DIR: &str =
    r#"dsh_stage=$(mktemp -d "$dsh_dir/.dsh-workspace.XXXXXXXX") || exit 3"#;
const TAILSCALE_PROBE: &str = r#"
for b in "$(command -v tailscale 2>/dev/null)" /usr/bin/tailscale /usr/local/bin/tailscale /usr/sbin/tailscale; do
  if [ -n "$b" ] && [ -x "$b" ]; then
    st_out=$("$b" status --json 2>/dev/null | head -c 65536 | tr '\n' ' ')
    ip_out=$("$b" ip -4 2>/dev/null)
    st_txt=$("$b" status 2>&1 | head -n 3 | tr '\n' ' ')
    if [ -n "$st_out" ]; then printf '__DSH_TS_JSON__%s\n' "$st_out"; fi
    if [ -n "$ip_out" ]; then printf '__DSH_TS_IP__%s\n' "$ip_out"; fi
    printf '__DSH_TS_STATUS__%s\n' "$st_txt"
    exit 0
  fi
done
printf '__DSH_TS_MISSING__1\n'
"#;

const WRITE_FILE: &str = r#"set -u; dsh_path=%%PATH%%; mkdir -p "$(dirname "$dsh_path")" || exit 2; printf %s %%BASE64%% | base64 -d > "$dsh_path" || exit 3; printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'"#;
const LIST_DIR: &str = r#"set -u; %%ESC%%; dsh_path=%%PATH%%; [ -d "$dsh_path" ] || { printf '远端没有这个目录：%s\n' "$dsh_path" >&2; exit 2; }; dsh_names=; dsh_sep=; for e in "$dsh_path"/* "$dsh_path"/.[!.]*; do [ -e "$e" ] || continue; dsh_names="$dsh_names$dsh_sep\"$(dsh_esc "${e##*/}")\""; dsh_sep=,; done; printf '<<<DSH-JSON>>>{"entries":[%s]}<<<DSH-END>>>' "$dsh_names""#;
const STOP_PID: &str = r#"set -u; kill -TERM %%PID%% 2>/dev/null || { printf '不能给进程 %s 发信号\n' %%PID%% >&2; exit 3; }; printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'"#;
const STOP_GROUP: &str = r#"set -u; p=%%PID%%; if kill -TERM -- "-$p" 2>/dev/null || kill -TERM "$p" 2>/dev/null; then printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'; elif kill -0 -- "-$p" 2>/dev/null || kill -0 "$p" 2>/dev/null; then printf '进程 %s 还在，但发不了终止信号（权限不足？）\n' "$p" >&2; exit 3; else printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'; fi"#;
const ALIVE: &str = r#"set -u; dsh_pid=%%PID%%; { kill -0 -- "-$dsh_pid" 2>/dev/null || kill -0 "$dsh_pid" 2>/dev/null; } && printf '<<<DSH-JSON>>>{"alive":true}<<<DSH-END>>>' || printf '<<<DSH-JSON>>>{"alive":false}<<<DSH-END>>>'"#;
const PORT_OWNER: &str = r#"set -u; dsh_port=%%PORT%%; dsh_ss=$(command -v ss 2>/dev/null || true); [ -n "$dsh_ss" ] || { [ -x /usr/sbin/ss ] && dsh_ss=/usr/sbin/ss; }; [ -n "$dsh_ss" ] || { [ -x /sbin/ss ] && dsh_ss=/sbin/ss; }; [ -n "$dsh_ss" ] || { printf '<<<DSH-JSON>>>{"occupied":false,"pid":null,"command":"","args":"","error":"ss-not-found"}<<<DSH-END>>>'; exit 0; }; dsh_out=$("$dsh_ss" -ltnp 2>/dev/null) || { printf '<<<DSH-JSON>>>{"occupied":false,"pid":null,"command":"","args":"","error":"ss-failed"}<<<DSH-END>>>'; exit 0; }; dsh_row=$(printf '%s\n' "$dsh_out" | grep -E ":${dsh_port}[[:space:]]" | head -n 1); [ -n "$dsh_row" ] || { printf '<<<DSH-JSON>>>{"occupied":false,"pid":null,"command":"","args":""}<<<DSH-END>>>'; exit 0; }; dsh_pid=$(printf '%s' "$dsh_row" | grep -o 'pid=[0-9]*' | head -n 1 | cut -d= -f2); [ -n "$dsh_pid" ] || { printf '<<<DSH-JSON>>>{"occupied":true,"pid":null,"command":"","args":""}<<<DSH-END>>>'; exit 0; }; printf '<<<DSH-JSON>>>{"occupied":true,"pid":%s,"command":"%s","args":"%s"}<<<DSH-END>>>' "$dsh_pid" "$(ps -p "$dsh_pid" -o comm= 2>/dev/null | head -n 1 | tr -d '\r\n"\\')" "$(ps -p "$dsh_pid" -o args= 2>/dev/null | head -n 1 | tr -d '\r\n"\\')""#;
const PID_GONE: &str = r#"dsh_pid_gone() { [ "$dsh_pid" -gt 0 ] && [ -r "$dsh_proc/$$/stat" ] && [ ! -d "$dsh_proc/$dsh_pid" ] || return 1; pr=$(LC_ALL=C kill -0 "$dsh_pid" 2>&1) && return 1; case "$pr" in *'No such process'*) return 0 ;; *) return 1 ;; esac; }"#;
const STOP_RUN: &str = r#"set -u; dsh_pid=%%PID%%; dsh_proc=/proc; dsh_started=%%STARTED%%; dsh_wait=%%WAIT%%; %%GONE%%; dsh_alive() { kill -0 -- "-$dsh_pid" 2>/dev/null || kill -0 "$dsh_pid" 2>/dev/null; }; dsh_now() { s=$(cat "$dsh_proc/$dsh_pid/stat" 2>/dev/null || true); v=$(printf '%s' "${s##*') '}" | awk '{print $20}' 2>/dev/null || true); case "$v" in ''|*[!0-9]*) printf 'null' ;; *) printf '%s' "$v" ;; esac; }; dsh_ans() { printf '<<<DSH-JSON>>>{"outcome":"%s","started_at":%s}<<<DSH-END>>>' "$1" "$(dsh_now)"; }; dsh_current=$(dsh_now); if [ "$dsh_current" = null ]; then dsh_pid_gone && dsh_ans gone || dsh_ans unreadable; exit 0; fi; [ "$dsh_started" = null ] && { dsh_ans unprepared; exit 0; }; [ "$dsh_current" != "$dsh_started" ] && { dsh_ans reused; exit 0; }; if ! { kill -TERM -- "-$dsh_pid" 2>/dev/null || kill -TERM "$dsh_pid" 2>/dev/null; }; then dsh_alive && dsh_ans refused || dsh_ans gone; exit 0; fi; dsh_ticks=$((dsh_wait * 10)); dsh_i=0; while [ "$dsh_i" -lt "$dsh_ticks" ] && dsh_alive; do sleep 0.1; dsh_i=$((dsh_i + 1)); done; dsh_alive && dsh_ans lingering || dsh_ans stopped"#;
const MINT_REMOTE: &str = r#"set -u; c=$(command -v curl 2>/dev/null || true); [ -n "$c" ] || { printf '<<<DSH-JSON>>>{"status":0,"cookie":null}<<<DSH-END>>>'; exit 0; }; h=$("$c" -s -S -o /dev/null -D - --max-time 10 %%URL%% 2>/dev/null || true); st=$(printf '%s\n' "$h" | awk 'toupper($1) ~ /^HTTP\// {code=$2} END {print code+0}'); ck=$(printf '%s\n' "$h" | awk 'tolower($1) == "set-cookie:" {print $2; exit}' | tr -d '\r'); [ -z "$ck" ] && printf '<<<DSH-JSON>>>{"status":%s,"cookie":null}<<<DSH-END>>>' "$st" || printf '<<<DSH-JSON>>>{"status":%s,"cookie":"%s"}<<<DSH-END>>>' "$st" "$ck""#;
const LOG_SIZE: &str = r#"set -u; b=$(wc -c < %%LOG%% 2>/dev/null | tr -d ' '); printf '<<<DSH-JSON>>>{"offset":%s}<<<DSH-END>>>' "${b:-0}""#;
const READ_INSTANCE_READY: &str = r#"dsh_ready=; rfd="/proc/$dsh_pid/fd/8"; rt=$(readlink -- "$rfd" 2>/dev/null || true); case "$rt" in */"${dsh_log##*/}".ready.*" (deleted)") ld=$(cd -P -- "${dsh_log%/*}" 2>/dev/null && pwd) || ld=; case "$rt" in "$ld/${dsh_log##*/}".ready.*" (deleted)") [ -f "$rfd" ] && IFS= read -r u < <(head -c 65537 -- "$rfd" 2>/dev/null) && dsh_ready=$(printf '%s' "$u" | base64 | tr -d '\n') ;; esac ;; esac"#;
const STDOUT_TAIL: &str = r#"set -u; %%ESC%%; dsh_pid=%%PID%%; dsh_bytes=%%BYTES%%; dsh_log=%%LOG%%
%%READ_READY%%
t=$(readlink "/proc/$dsh_pid/fd/1" 2>/dev/null || true); if [ -z "$t" ] || [ ! -f "$t" ]; then printf '<<<DSH-JSON>>>{"path":null,"data":"","ready":"%s"}<<<DSH-END>>>' "$dsh_ready"; exit 0; fi; printf '<<<DSH-JSON>>>{"path":"%s","data":"%s","ready":"%s"}<<<DSH-END>>>' "$(dsh_esc "$t")" "$(tail -c "$dsh_bytes" "$t" 2>/dev/null | base64 | tr -d '\n')" "$dsh_ready""#;
const START_TIME: &str = r#"set -u; dsh_pid=%%PID%%; dsh_proc=%%PROC_ROOT%%; %%GONE%%; s=$(cat "$dsh_proc/$dsh_pid/stat" 2>/dev/null || true); v=$(printf '%s' "${s##*') '}" | awk '{print $20}' 2>/dev/null || true); case "$v" in ''|*[!0-9]*) dsh_pid_gone && g=true || g=false; printf '<<<DSH-JSON>>>{"started_at":null,"gone":%s}<<<DSH-END>>>' "$g" ;; *) printf '<<<DSH-JSON>>>{"started_at":%s}<<<DSH-END>>>' "$v" ;; esac"#;
const TAIL: &str = r#"set -uo pipefail; dsh_log=%%LOG%%; dsh_offset=%%OFFSET%%; dsh_pid=%%PID%%; dsh_wait=%%WAIT%%; dsh_max=%%MAX%%; dsh_skip=%%SKIP%%; dsh_alive() { [ "$dsh_pid" -le 0 ] && return 0; kill -0 -- "-$dsh_pid" 2>/dev/null || kill -0 "$dsh_pid" 2>/dev/null; }; dsh_size() { [ -f "$dsh_log" ] || { printf '无法读取远端日志：%s\n' "$dsh_log" >&2; return 1; }; wc -c < "$dsh_log" | tr -d ' '; }; dsh_now=$(dsh_size) || exit 3; dsh_ticks=$((dsh_wait * 10)); i=0; while [ "$i" -lt "$dsh_ticks" ] && [ "$dsh_now" -le "$dsh_offset" ] && dsh_alive; do sleep 0.1; i=$((i + 1)); dsh_now=$(dsh_size) || exit 3; done; dsh_end=$(dsh_size) || exit 3; dsh_from=$((dsh_offset + 1)); [ "$dsh_skip" = true ] && [ "$dsh_end" -gt "$dsh_offset" ] && [ $((dsh_end - dsh_offset)) -gt "$dsh_max" ] && dsh_from=$((dsh_end - dsh_max + 1)); dsh_data=$(tail -c "+$dsh_from" -- "$dsh_log" | head -c "$dsh_max" | base64 | tr -d '\n'; c=("${PIPESTATUS[@]}"); { [ "${c[0]}" = 0 ] || [ "${c[0]}" = 141 ]; } && [ "${c[1]}" = 0 ] && [ "${c[2]}" = 0 ] && [ "${c[3]}" = 0 ]) || exit 3; dsh_alive && dsh_living=true || dsh_living=false
%%READ_READY%%
printf '<<<DSH-JSON>>>{"offset":%s,"data":"%s","alive":%s,"ready":"%s"}<<<DSH-END>>>' "$dsh_end" "$dsh_data" "$dsh_living" "$dsh_ready""#;
const REMOVE_DIR: &str = r#"set -u; dsh_path=%%PATH%%; rm -rf -- "$dsh_path" || { printf '删不掉远端目录 %s\n' "$dsh_path" >&2; exit 2; }; printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'"#;
const NPM_VERSION_LIST: &str = r#"set -u; n=$(command -v npm 2>/dev/null || true); [ -n "$n" ] || { printf '这台机器上没有 npm\n' >&2; exit 2; }; v=$("$n" view @deepseek-ai/dsh versions --json %%REGISTRY%%) || exit 3; printf '<<<DSH-JSON>>>%s<<<DSH-END>>>' "$v""#;
const INSTALL_COORDINATOR: &str = r#"const fs=require('node:fs'),path=require('node:path'),{randomUUID}=require('node:crypto'),{spawnSync}=require('node:child_process'),{setTimeout}=require('node:timers/promises');const [records,completePath,owner,action,...argv]=process.argv.slice(1);function latest(){let i=0n;for(const n of fs.readdirSync(records))if(/^[1-9][0-9]*$/.test(n)&&BigInt(n)>i)i=BigInt(n);if(i===0n)return{i,owner:null,group:null};const s=JSON.parse(fs.readFileSync(path.join(records,String(i)),'utf8'));if(typeof s.owner!=='string'||(s.group!==null&&(!Number.isSafeInteger(s.group)||s.group<=1)))throw new Error('远端安装归属记录无法解析，目录已保留。');return{i,owner:s.owner,group:s.group};}function alive(g){if(g===null)return false;try{process.kill(-g,0);return true;}catch(e){if(e.code==='ESRCH')return false;if(e.code==='EPERM')return true;throw e;}}function append(i,group){const tmp=path.join(records,'.'+randomUUID());fs.writeFileSync(tmp,JSON.stringify({owner,group}),{flag:'wx',mode:0o600});try{fs.linkSync(tmp,path.join(records,String(i+1n)));return true;}catch(e){if(e.code==='EEXIST')return false;throw e;}finally{fs.unlinkSync(tmp);}}function done(){const s=fs.lstatSync(completePath,{throwIfNoEntry:false});if(!s)return false;if(s.isDirectory())return true;throw new Error('无法确认远端版本的完成标记，目录已保留。');}(async()=>{fs.mkdirSync(records,{recursive:true,mode:0o700});const end=Date.now()+2000;while(Date.now()<end){const st=latest();if(!alive(st.group)){const fin=done();if(action==='claim'){const rebuildable=!fin&&!fs.lstatSync(path.dirname(completePath),{throwIfNoEntry:false});if(fin||append(st.i,null)){process.stdout.write('<<<DSH-JSON>>>'+JSON.stringify({complete:fin,rebuildable})+'<<<DSH-END>>>');return;}}else{if(fin||st.owner!==owner)throw new Error('远端版本目录已由其他任务接管或安装完成，目录已保留。');if(!alive(process.pid))throw new Error('无法确认远端安装进程组，目录已保留。');if(append(st.i,process.pid)){const c=spawnSync(argv[0],argv.slice(1),{stdio:'inherit'});if(c.error)throw c.error;process.exitCode=c.status??3;return;}}}await setTimeout(50);}throw new Error('无法确认远端安装已结束，目录已保留，请稍后重试。');})().catch(e=>{console.error(e.message);process.exitCode=3;});"#;
const COMPLETE_INSTALL: &str = r#"[ "$dsh_ready" = true ] || { printf '远端安装未生成可用的 CLI 入口：%s\n' "$dsh_bin" >&2; exit 3; }; mkdir -- "$1" || exit "$?"; printf '<<<DSH-JSON>>>{"ok":true}<<<DSH-END>>>'"#;
const SPAWN: &str = r#"set -u; dsh_log=%%LOG%%; mkdir -p "$(dirname "$dsh_log")" || exit 2
%%PATH_PREPEND%%
dsh_mask=$(umask); umask 077; exec 9>> "$dsh_log" || exit 3; umask "$dsh_mask"; nohup setsid %%ARGV%% >&9 2>&1 9>&- < /dev/null & printf '<<<DSH-JSON>>>{"pid":%s}<<<DSH-END>>>' "$!""#;
const INSTANCE_OUTPUT: &str = r#"set -u; dsh_node=$1; dsh_filter=$2; dsh_log=$3; shift 3; dsh_ready=$(mktemp -- "$dsh_log.ready.XXXXXXXX") || exit 3; exec 8<> "$dsh_ready" || { rm -f -- "$dsh_ready"; exit 3; }; rm -- "$dsh_ready" || exit 3; exec "$@" > >("$dsh_node" -e "$dsh_filter") 2>&1"#;
const INSTANCE_OUTPUT_FILTER: &str = r#"const fs=require('node:fs'),max=65536;let p='',b=0,d=false,r=false;function flush(nl){if(d)fs.writeFileSync(1,'[远端输出行超过大小上限，已省略]'+nl);else{const u=!r&&p.match(/dsh web: (https?:\/\/[^\p{White_Space}]+)/u)?.[1];if(u){fs.writeFileSync(8,u+'\n');r=true;}const safe=p.replace(/(?:https?|dsh-launcher):\/\/[^\p{White_Space}<>"'`]+/giu,raw=>{const s=raw.indexOf('://')+3,rest=raw.slice(s),addr=rest.split(/[?#]/,1)[0],ui=addr.split('/',1)[0].lastIndexOf('@');return ui<0&&addr===rest?raw:raw.slice(0,s)+addr.slice(ui+1)+'[已隐藏]';});fs.writeFileSync(1,safe+nl);}p='';b=0;d=false;}process.stdin.setEncoding('utf8');process.stdin.on('data',c=>{const parts=c.split('\n');for(let i=0;i<parts.length;i++){if(!d){b+=Buffer.byteLength(parts[i]);if(b>max){d=true;p='';}else p+=parts[i];}if(i+1<parts.length)flush('\n');}});process.stdin.on('end',()=>{if(p||d)flush('');});"#;
const LOG_TAIL: &str = r#"set -uo pipefail; %%ABSENT%%; dsh_log=%%LOG%%; dsh_bytes=%%BYTES%%; dsh_omitted=false; if [ -f "$dsh_log" ]; then dsh_there=true; dsh_data=$(tail -c "$dsh_bytes" -- "$dsh_log" | base64 | tr -d '\n') || exit 3; dsh_size=$(wc -c < "$dsh_log") || exit 3; [ "$dsh_size" -gt "$dsh_bytes" ] && dsh_omitted=true; else dsh_check_absent "$dsh_log" || exit 3; dsh_there=false; dsh_data=; fi; printf '<<<DSH-JSON>>>{"exists":%s,"omitted_prefix":%s,"data":"%s"}<<<DSH-END>>>' "$dsh_there" "$dsh_omitted" "$dsh_data""#;
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod testing {
    use super::*;
    use crate::ssh::{ForwardError, HostFuture, PortForward};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    pub(crate) const PRIME_PID: i32 = 5150;
    pub(crate) const PRIME_PINNED_PORT: &str = "20017";
    pub(crate) fn marked(payload: &str) -> String {
        format!("{MARK}{payload}{END}")
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum FakeCall {
        Run(String),
        Spawn(String),
        StopPid(i32),
        StopGroup(i32),
        ReadFile(String),
        WriteFile(String, Vec<u8>),
        ListDir(String),
        OpenForward {
            host: RemoteHost,
            forward: PortForward,
        },
        CloseForward {
            host: RemoteHost,
            forward: PortForward,
        },
        CloseConnection(RemoteHost),
    }

    #[derive(Clone, Debug)]
    pub(crate) enum FakeAnswer {
        Output {
            status: i32,
            stdout: String,
            stderr: String,
        },
        Pid(i32),
        Bytes(Vec<u8>),
        Names(Vec<String>),
        Done,
        ForwardOpenedOn(PathBuf),
        Fail(HostError),
        Paused {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            answer: Box<FakeAnswer>,
        },
    }
    impl FakeAnswer {
        pub(crate) fn stdout(s: impl Into<String>) -> Self {
            Self::Output {
                status: 0,
                stdout: s.into(),
                stderr: String::new(),
            }
        }
        pub(crate) fn failed(status: i32, stderr: impl Into<String>) -> Self {
            Self::Output {
                status,
                stdout: String::new(),
                stderr: stderr.into(),
            }
        }
        pub(crate) fn fail(kind: HostErrorKind, msg: &str) -> Self {
            Self::Fail(HostError::new(kind, msg))
        }
    }

    pub(crate) struct FakeTransport {
        calls: Mutex<Vec<FakeCall>>,
        run_targets: Mutex<Vec<String>>,
        answers: Mutex<VecDeque<FakeAnswer>>,
    }
    impl FakeTransport {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Default::default(),
                run_targets: Default::default(),
                answers: Default::default(),
            })
        }
        pub(crate) fn answering(self: &Arc<Self>, a: FakeAnswer) -> Arc<Self> {
            self.answers.lock().unwrap().push_back(a);
            self.clone()
        }
        pub(crate) fn calls(&self) -> Vec<FakeCall> {
            self.calls.lock().unwrap().clone()
        }
        pub(crate) fn run_targets(&self) -> Vec<String> {
            self.run_targets.lock().unwrap().clone()
        }
        pub(crate) fn last_script(&self) -> String {
            match self.calls.lock().unwrap().last() {
                Some(FakeCall::Run(s) | FakeCall::Spawn(s)) => s.clone(),
                _ => String::new(),
            }
        }
        fn push(&self, c: FakeCall) {
            self.calls.lock().unwrap().push(c);
        }
        fn next(&self) -> Res<FakeAnswer> {
            self.answers.lock().unwrap().pop_front().ok_or_else(|| {
                HostError::unreachable("测试没有给这次调用排好应答（FakeTransport）")
            })
        }
        fn answer(&self) -> Res<FakeAnswer> {
            match self.next()? {
                FakeAnswer::Fail(e) => Err(e),
                o => Ok(o),
            }
        }
    }

    fn wrong_shape(a: &FakeAnswer) -> HostError {
        HostError::remote_command(format!("测试给这次调用排错了应答：{a:?}"))
    }
    pub(crate) fn idle() -> Arc<dyn HostTransport> {
        FakeTransport::new()
    }
    pub(crate) fn connection_stdout(
        node: Option<(&str, &str)>,
        pnpm: Option<(&str, &str)>,
    ) -> String {
        connection_stdout_with_dir("/home/demo/.local/share/dsh-launcher", node, pnpm)
    }
    pub(crate) fn connection_stdout_with_dir(
        dir: &str,
        node: Option<(&str, &str)>,
        pnpm: Option<(&str, &str)>,
    ) -> String {
        let tool = |v: Option<(&str, &str)>| {
            v.map_or(
                serde_json::Value::Null,
                |(p, ver)| serde_json::json!({ "path": p, "version": ver }),
            )
        };
        marked(&serde_json::json!({ "os": "Linux", "release": "6.8.0-45-generic", "arch": "x86_64", "home": "/home/demo", "data_dir": dir, "data_dir_problem": null, "data_dir_exists": false, "node": tool(node), "pnpm": tool(pnpm) }).to_string())
    }
    pub(crate) fn file_stdout(b: &[u8]) -> String {
        marked(&format!("{{\"data\":\"{}\"}}", b64_enc(b)))
    }
    pub(crate) fn files_stdout(fs: &[Option<&[u8]>]) -> String {
        marked(
            &serde_json::json!({ "files": fs.iter().map(|f| f.map(b64_enc)).collect::<Vec<_>>() })
                .to_string(),
        )
    }
    pub(crate) fn tail_stdout(t: &str, off: u64) -> String {
        tail_stdout_with(t, off, true)
    }
    pub(crate) fn tail_stdout_after_exit(t: &str, off: u64) -> String {
        tail_stdout_with(t, off, false)
    }
    fn tail_stdout_with(t: &str, off: u64, alive: bool) -> String {
        marked(&format!(
            "{{\"offset\":{off},\"data\":\"{}\",\"alive\":{alive}}}",
            b64_enc(t.as_bytes())
        ))
    }
    pub(crate) fn profile_packages_stdout(m: &str, inst: &[(&str, &str)]) -> String {
        let rows: Vec<_> = inst
            .iter()
            .map(|(n, v)| serde_json::json!({ "name": n, "version": v }))
            .collect();
        marked(
            &serde_json::json!({ "manifest": b64_enc(m.as_bytes()), "installed": rows })
                .to_string(),
        )
    }
    pub(crate) fn prime_home_answers(ready_url: &str) -> Vec<FakeAnswer> {
        vec![
            FakeAnswer::stdout(marked(r#"{"profiles":[]}"#)),
            FakeAnswer::stdout(marked(r#"{"checkout":true,"ready":true}"#)),
            FakeAnswer::stdout(environment_stdout(
                remote_tool("/home/linuxbrew/.linuxbrew/bin/node", "v26.4.0", "system"),
                remote_tool_missing(vec![]),
                &[],
            )),
            FakeAnswer::stdout(marked(r#"{"offset":0}"#)),
            FakeAnswer::Pid(PRIME_PID),
            FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)),
            FakeAnswer::stdout(tail_stdout(&format!("dsh web: {ready_url}\n"), 320)),
            FakeAnswer::stdout(marked(r#"{"outcome":"stopped","started_at":117384720}"#)),
            FakeAnswer::stdout(marked(r#"{"ok":true}"#)),
            FakeAnswer::stdout(file_stdout(b"- id: webserver\n  port: 20017\n")),
            FakeAnswer::Done,
        ]
    }
    pub(crate) fn remote_tool(path: &str, version: &str, source: &str) -> serde_json::Value {
        serde_json::json!({ "path": path, "version": version, "source": source, "skipped": [] })
    }
    pub(crate) fn remote_tool_missing(skipped: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({ "path": null, "version": null, "source": null, "skipped": skipped })
    }
    pub(crate) fn skipped(
        path: &str,
        version: &str,
        reason: &str,
        major: Option<u64>,
    ) -> serde_json::Value {
        serde_json::json!({ "path": path, "version": version, "reason": reason, "major": major })
    }
    pub(crate) fn environment_stdout(
        node: serde_json::Value,
        pnpm: serde_json::Value,
        managers: &[&str],
    ) -> String {
        marked(&serde_json::json!({ "shell": "/bin/bash", "managers": managers, "node": node, "pnpm": pnpm }).to_string())
    }

    async fn resolve_paused(a: FakeAnswer) -> FakeAnswer {
        if let FakeAnswer::Paused {
            entered,
            release,
            answer,
        } = a
        {
            entered.notify_one();
            release.notified().await;
            *answer
        } else {
            a
        }
    }

    impl HostTransport for FakeTransport {
        fn run<'a>(&'a self, host: H<'a>, call: RemoteCall) -> HostFuture<'a, Res<RemoteOutput>> {
            Box::pin(async move {
                self.run_targets.lock().unwrap().push(host.target.clone());
                self.push(FakeCall::Run(call.script));
                match resolve_paused(self.answer()?).await {
                    FakeAnswer::Output {
                        status,
                        stdout,
                        stderr,
                    } => Ok(RemoteOutput {
                        status,
                        stdout,
                        stderr,
                    }),
                    FakeAnswer::Fail(e) => Err(e),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn spawn_detached<'a>(
            &'a self,
            _: H<'a>,
            argv: &'a [String],
            log: &'a str,
            pd: &'a [String],
        ) -> HostFuture<'a, Res<i32>> {
            let s = spawn_script(argv, log, pd);
            Box::pin(async move {
                self.push(FakeCall::Spawn(s));
                match self.answer()? {
                    FakeAnswer::Pid(p) => Ok(p),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn stop_pid<'a>(&'a self, _: H<'a>, pid: i32) -> HostFuture<'a, Res<()>> {
            Box::pin(async move {
                self.push(FakeCall::StopPid(pid));
                match self.answer()? {
                    FakeAnswer::Done => Ok(()),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn stop_group<'a>(&'a self, _: H<'a>, pid: i32) -> HostFuture<'a, Res<()>> {
            Box::pin(async move {
                self.push(FakeCall::StopGroup(pid));
                match self.answer()? {
                    FakeAnswer::Done => Ok(()),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn read_file<'a>(&'a self, _: H<'a>, path: &'a str) -> HostFuture<'a, Res<Vec<u8>>> {
            Box::pin(async move {
                self.push(FakeCall::ReadFile(path.into()));
                match self.answer()? {
                    FakeAnswer::Bytes(b) => Ok(b),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn write_file<'a>(
            &'a self,
            _: H<'a>,
            path: &'a str,
            c: Vec<u8>,
        ) -> HostFuture<'a, Res<()>> {
            Box::pin(async move {
                self.push(FakeCall::WriteFile(path.into(), c));
                match self.answer()? {
                    FakeAnswer::Done => Ok(()),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn list_dir<'a>(&'a self, _: H<'a>, path: &'a str) -> HostFuture<'a, Res<Vec<String>>> {
            Box::pin(async move {
                self.push(FakeCall::ListDir(path.into()));
                match self.answer()? {
                    FakeAnswer::Names(n) => Ok(n),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn replace_file_if_unchanged<'a>(
            &'a self,
            _: H<'a>,
            path: &'a str,
            _: Option<&'a [u8]>,
            c: Vec<u8>,
        ) -> HostFuture<'a, Res<bool>> {
            Box::pin(async move {
                self.push(FakeCall::WriteFile(path.into(), c));
                match self.answer()? {
                    FakeAnswer::Done => Ok(true),
                    FakeAnswer::Output {
                        status,
                        stdout,
                        stderr,
                    } => decode_file_replacement(&RemoteOutput {
                        status,
                        stdout,
                        stderr,
                    }),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn open_forward<'a>(
            &'a self,
            host: H<'a>,
            forward: PortForward,
        ) -> HostFuture<'a, Result<PathBuf, ForwardError>> {
            Box::pin(async move {
                self.push(FakeCall::OpenForward {
                    host: host.clone(),
                    forward,
                });
                match resolve_paused(self.next().map_err(ForwardError::Connect)?).await {
                    FakeAnswer::Done => Ok(host.socket.clone()),
                    FakeAnswer::ForwardOpenedOn(s) => Ok(s),
                    FakeAnswer::Fail(e) => Err(ForwardError::Connect(e)),
                    FakeAnswer::Output {
                        status,
                        stdout,
                        stderr,
                    } => ForwardError::from_control_output(RemoteOutput {
                        status,
                        stdout,
                        stderr,
                    })
                    .map(|()| host.socket.clone()),
                    o => Err(ForwardError::Connect(wrong_shape(&o))),
                }
            })
        }
        fn close_forward<'a>(
            &'a self,
            host: H<'a>,
            forward: PortForward,
        ) -> HostFuture<'a, Res<()>> {
            Box::pin(async move {
                self.push(FakeCall::CloseForward {
                    host: host.clone(),
                    forward,
                });
                match self.answer()? {
                    FakeAnswer::Done => Ok(()),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
        fn close_connection<'a>(&'a self, host: H<'a>) -> HostFuture<'a, Res<()>> {
            Box::pin(async move {
                self.push(FakeCall::CloseConnection(host.clone()));
                match self.answer()? {
                    FakeAnswer::Done => Ok(()),
                    o => Err(wrong_shape(&o)),
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::test_support::TempDir;

    fn host() -> RemoteHost {
        RemoteHost {
            id: "host-lab".into(),
            target: "zjq_aliyun".into(),
            socket: PathBuf::from("/tmp/s"),
        }
    }
    fn sh(script: &str, home: Option<&Path>) -> RemoteOutput {
        let mut cmd = std::process::Command::new("/bin/bash");
        cmd.arg("-c").arg(script);
        if let Some(h) = home {
            cmd.env("HOME", h);
        }
        let out = cmd.output().expect("/bin/bash");
        RemoteOutput {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    #[test]
    fn shell_connection_home_versions_path_link_and_profiles_work() {
        let d = TempDir::new("rem-all");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let c: serde_json::Value = parse_marked(&sh(
            &fill(CONNECTION_TEST, &[("%%DATA_DIR%%", quote("~/sub/../sub"))]),
            Some(&d),
        ))
        .unwrap();
        assert_eq!(
            (c["data_dir"].as_str(), c["data_dir_exists"].as_bool()),
            (Some(d.join("sub").to_str().unwrap()), Some(true))
        );
        let bad: serde_json::Value = parse_marked(&sh(
            &fill(CONNECTION_TEST, &[("%%DATA_DIR%%", quote("rel"))]),
            Some(&d),
        ))
        .unwrap();
        assert!(
            bad["data_dir"].is_null()
                && bad["data_dir_problem"]
                    .as_str()
                    .unwrap()
                    .contains("绝对路径")
        );
        let hv: serde_json::Value = parse_marked(&sh(
            &fill(HOME_PATH, &[("%%PATH%%", quote("~/a/../b/my 'h'"))]),
            Some(&d),
        ))
        .unwrap();
        assert_eq!(hv["path"], d.join("b/my 'h'").to_str().unwrap());

        std::fs::create_dir_all(d.join(".dsh")).unwrap();
        assert!(
            parse_marked::<RemoteUserHome>(&sh(&fill(USER_HOME, &[]), Some(&d)))
                .unwrap()
                .exists
        );

        d.write(
            "versions/0.1.0/node_modules/@deepseek-ai/dsh/lib/bin.js",
            "x",
        );
        d.write("versions/0.2.0/apps/cli/package.json", "{}");
        d.write_exe("versions/0.2.0/apps/cli/lib/bin.js", "#!/bin/sh\necho hi\n");
        let v1 = d.join("versions/0.1.0").to_string_lossy().into_owned();
        let v2 = d.join("versions/0.2.0").to_string_lossy().into_owned();
        let known = format!("{v1}\n{v2}");
        let lv: RemoteVersions = parse_marked(&sh(
            &fill(
                INSTALLED_VERSIONS,
                &[
                    ("%%PATH%%", quote(&d.join("versions").to_string_lossy())),
                    ("%%VERSIONS%%", quote(&known)),
                ],
            ),
            Some(&d),
        ))
        .unwrap();
        assert_eq!(lv.versions.len(), 2);
        let pl = |a: &str, v: Option<&str>| {
            sh(
                &fill(
                    PATH_LINK,
                    &[
                        ("%%ACTION%%", a.into()),
                        ("%%VERSION%%", v.map(quote).unwrap_or_default()),
                        ("%%VERSIONS%%", quote(&known)),
                    ],
                ),
                Some(&d),
            )
        };
        assert!(
            decode_ack(&pl("register", Some(&v1))).is_ok()
                && decode_ack(&pl("register", Some(&v2))).is_ok()
        );
        assert!(decode_ack(&pl("unlink", Some(&v1))).is_ok() && d.join(".local/bin/dsh").exists());
        assert!(decode_ack(&pl("unregister", None)).is_ok() && !d.join(".local/bin/dsh").exists());
        d.write(".local/bin/dsh", "#!/bin/sh\necho u\n");
        assert!(pl("register", Some(&v2)).status != 0 && pl("unregister", None).status != 0);

        let profs = d.join("homes/v1/profiles");
        d.write(
            "homes/v1/profiles/web/cordis.patch.yml",
            "- id: webserver\n  port: 3000\n",
        );
        let cr: serde_json::Value = parse_marked(&sh(
            &fill(
                CREATE_PROFILE,
                &[
                    ("%%PROFILES%%", quote(&profs.to_string_lossy())),
                    ("%%NAME%%", quote("dev")),
                    ("%%HOMES%%", quote(&d.join("homes").to_string_lossy())),
                    ("%%USER_DEFAULT%%", "false".into()),
                ],
            ),
            Some(&d),
        ))
        .unwrap();
        assert_eq!(cr["name"], "dev");
        assert!(std::fs::read_to_string(profs.join("dev/cordis.patch.yml"))
            .unwrap()
            .contains("port: 0"));
        let info: RemoteProfiles =
            parse_marked(&sh(&profiles_script(&profs.to_string_lossy()), Some(&d))).unwrap();
        assert!(info.profiles.contains(&"dev".into()) && !info.is_user_default);
        assert!(decode_ack(&sh(
            &transfer_profile(
                false,
                &profs.join("dev").to_string_lossy(),
                &profs.join("c1").to_string_lossy()
            ),
            Some(&d)
        ))
        .is_ok());
        assert!(decode_ack(&sh(
            &transfer_profile(
                true,
                &profs.join("c1").to_string_lossy(),
                &profs.join("c2").to_string_lossy()
            ),
            Some(&d)
        ))
        .is_ok());
        assert!(decode_ack(&sh(
            &fill(
                DELETE_PROFILE,
                &[("%%PATH%%", quote(&profs.join("c2").to_string_lossy()))]
            ),
            Some(&d)
        ))
        .is_ok());
        assert!(
            parse_marked::<RemoteProfiles>(&sh(
                &profiles_script(&d.join(".dsh/profiles").to_string_lossy()),
                Some(&d)
            ))
            .unwrap()
            .is_user_default
        );
    }

    #[test]
    fn shell_io_env_and_commands_work() {
        let d = TempDir::new("rem-io");
        let f = d.join("rec.json").to_string_lossy().into_owned();
        assert!(decode_file_replacement(&sh(
            &replace_file_if_unchanged_script(&f, None, b"v1"),
            None
        ))
        .unwrap());
        assert!(!decode_file_replacement(&sh(
            &replace_file_if_unchanged_script(&f, None, b"v2"),
            None
        ))
        .unwrap());
        assert!(decode_file_replacement(&sh(
            &replace_file_if_unchanged_script(&f, Some(b"v1"), b"v2"),
            None
        ))
        .unwrap());
        assert_eq!(
            decode_blob(&sh(&read_file_script(&f), None)).unwrap(),
            b"v2"
        );
        assert_eq!(
            sh(
                &read_file_script(&d.join("missing").to_string_lossy()),
                None
            )
            .status,
            2
        );

        let log = d
            .write("app.log", "line1\nline2\n")
            .to_string_lossy()
            .into_owned();
        let lt: serde_json::Value = parse_marked(&sh(
            &fill(
                LOG_TAIL,
                &[("%%LOG%%", quote(&log)), ("%%BYTES%%", "6".into())],
            ),
            None,
        ))
        .unwrap();
        assert_eq!(lt["omitted_prefix"], true);

        let mut pending = "a".repeat(MAX_LOG_LINE_BYTES + 10);
        let mut lines = Vec::new();
        assert!(
            take_log_lines(&mut pending, &mut lines) && lines[0].len() == CUT_LINE_PREFIX_BYTES
        );

        let old = d.write_exe("old/node", "#!/bin/sh\necho v18.0.0\n");
        let new = d.write_exe("new/node", "#!/bin/sh\necho v22.1.0\n");
        let pnpm = d.write_exe("new/pnpm", "#!/bin/sh\necho 11.2.0\n");
        std::fs::create_dir_all(d.join(".nvm")).unwrap();
        let env_s = format!(
            "export PATH={}:{}:/usr/bin:/bin\n{}",
            quote(&d.join("old").to_string_lossy()),
            quote(&d.join("new").to_string_lossy()),
            environment_script_with(None, None, &[])
        );
        let env: RemoteEnvironment = parse_marked(&sh(&env_s, Some(&d))).unwrap();
        assert_eq!(
            (env.node.path.as_deref(), env.pnpm.path.as_deref()),
            (Some(new.to_str().unwrap()), Some(pnpm.to_str().unwrap()))
        );
        assert!(
            env.node.skipped[0].path == old.to_string_lossy()
                && env.managers.contains(&"nvm".into())
        );
        assert!(directory_command("dev@[2001:db8::1] -p 2222", "~")
            .unwrap()
            .starts_with("ssh dev@2001:db8::1 -p 2222 "));
        assert!(
            ssh_command("lab", node_install_recipe(&["nvm".into()])).contains("nvm install --lts")
        );
        assert_eq!(exit_status_of(&format!("{EXIT_MARK}42{END}")), Some(42));
    }

    #[tokio::test]
    async fn transport_wrappers_decode_responses_and_errors() {
        let fake = FakeTransport::new()
            .answering(FakeAnswer::stdout(connection_stdout(
                Some(("/bin/node", "v22")),
                None,
            )))
            .answering(FakeAnswer::fail(HostErrorKind::Auth, "denied"))
            .answering(FakeAnswer::stdout(marked(r#"["0.1.0","0.2.0"]"#)))
            .answering(FakeAnswer::stdout(marked(
                r#"{"occupied":true,"pid":42,"command":"dsh","args":"--profile web"}"#,
            )))
            .answering(FakeAnswer::stdout(marked(
                r#"{"outcome":"reused","started_at":99}"#,
            )));
        let h = host();
        let r = Rem(&*fake, &h);
        assert!(r.connection_test(None).await.ok);
        assert_eq!(
            r.connection_test(None).await.kind,
            Some(HostErrorKind::Auth)
        );
        assert!(r.npm_has_version("0.2.0", None).await.unwrap());
        assert_eq!(r.port_owner(3000).await.unwrap().unwrap().pid, Some(42));
        assert_eq!(
            r.stop_run(42, Some(10), 1).await.unwrap(),
            StopOutcome::Reused {
                now: Some(99),
                recorded: Some(10)
            }
        );
    }
}
