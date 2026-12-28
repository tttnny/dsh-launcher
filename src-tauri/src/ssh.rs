use crate::config::Host;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;
pub const SSH_BIN: &str = "/usr/bin/ssh";
pub const REMOTE_SHELL: &str = "/bin/bash";
const CONNECT_TIMEOUT_SECS: u64 = 10;
const CONTROL_PERSIST_SECS: u64 = 600;
const SSH_FAILURE_STATUS: i32 = 255;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const FORWARD_BIND_HOST: &str = "127.0.0.1";
const CONTROL_SOCKET_ENV: &str = "DSH_LAUNCHER_CONTROL_SOCKET";
const CONTROL_SOCKET_ARG: &str = "${DSH_LAUNCHER_CONTROL_SOCKET}";
const SHORT_SOCKET_DIR: &str = ".dsh-launcher-ssh";
const MAX_SOCKET_PATH: usize = 86;
const TARGET_HELP: &str = "SSH 目标只接受 SSH 别名、主机名或 user@host，可用 -p 2222 指定端口。\
    请移除额外选项，密钥或跳板等连接设置可写进 ~/.ssh/config，再填写对应别名。";
const AUTH_HINTS: &str = "permission denied|host key verification failed|remote host identification has changed|too many authentication failures|no supported authentication methods|authentication failed";
pub type HostFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
type HRes<T> = Result<T, HostError>;
type H<'a> = &'a RemoteHost;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostErrorKind {
    Unreachable,
    Auth,
    Timeout,
    RemoteCommand,
    Configuration,
}
impl HostErrorKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unreachable => "连不上",
            Self::Auth => "认证失败",
            Self::Timeout => "超时",
            Self::RemoteCommand => "远端命令失败",
            Self::Configuration => "SSH 配置错误",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostError {
    pub kind: HostErrorKind,
    pub message: String,
}
macro_rules! he {
    ($($vis:vis $fn:ident => $k:ident),+) => {
        $($vis fn $fn(m: impl Into<String>) -> Self { Self::new(HostErrorKind::$k, m) })+
    };
}
impl HostError {
    pub fn new(kind: HostErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    he!(pub unreachable => Unreachable, pub auth => Auth, pub timeout => Timeout, pub remote_command => RemoteCommand, cfg => Configuration);
    pub fn label(&self) -> &'static str {
        self.kind.label()
    }
}
impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}：{}", self.label(), self.message)
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shell {
    #[default]
    Plain,
    Login,
}
#[derive(Clone, Debug)]
pub struct RemoteCall {
    pub script: String,
    pub timeout: Duration,
    pub shell: Shell,
}
impl RemoteCall {
    pub fn new(script: impl Into<String>) -> Self {
        Self::within(script, DEFAULT_TIMEOUT)
    }
    pub fn with_login_shell(mut self) -> Self {
        self.shell = Shell::Login;
        self
    }
    pub fn within(script: impl Into<String>, timeout: Duration) -> Self {
        Self {
            script: script.into(),
            timeout,
            shell: Shell::Plain,
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct RemoteOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteHost {
    pub id: String,
    pub target: String,
    pub socket: PathBuf,
}
impl RemoteHost {
    pub fn of(host: &Host, dir: &Path) -> HRes<Self> {
        let (t, dn) = (host.ssh_target.trim(), &host.display_name);
        if host.builtin {
            return Err(HostError::unreachable(format!(
                "「{dn}」是本机：它就在这台 Mac 上，没有需要连接的机器"
            )));
        }
        validate_target(t)?;
        Ok(Self {
            id: host.id.clone(),
            target: t.into(),
            socket: socket_path(dir, t)?,
        })
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForward {
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}
pub fn forward_spec(f: &PortForward) -> String {
    let (lp, rh, rp) = (f.local_port, &f.remote_host, f.remote_port);
    format!("{FORWARD_BIND_HOST}:{lp}:{rh}:{rp}")
}
fn isolated_control_argv(act: &str, fwd: Option<&PortForward>) -> Vec<String> {
    let mut a: Vec<String> = ["-F", "/dev/null", "-S", CONTROL_SOCKET_ARG, "-O", act]
        .map(Into::into)
        .into();
    if let Some(f) = fwd {
        a.extend(["-L".into(), forward_spec(f)]);
    }
    a.push("localhost".into());
    a
}
#[derive(Clone, Debug)]
pub enum ForwardError {
    Connect(HostError),
    Rejected(String),
    Unconfirmed(String),
}
impl ForwardError {
    pub(crate) fn from_control_output(o: RemoteOutput) -> Result<(), Self> {
        if o.status == 0 {
            return Ok(());
        }
        let d = stderr_tail(&crate::applog::redact_urls(&o.stderr));
        let rej = o.stderr.lines().any(|l| {
            l.trim() == "mux_client_forward: forwarding request failed: Port forwarding failed"
        });
        if o.status == SSH_FAILURE_STATUS && rej {
            return Err(Self::Rejected(d));
        }
        let code = o.status;
        let msg = if d.is_empty() {
            format!("ssh 控制命令退出（状态 {code}），未返回说明")
        } else {
            d
        };
        Err(Self::Unconfirmed(msg))
    }
}
macro_rules! rpc {
    ($fn:ident($($arg:ident: $ty:ty),*) -> $ret:ty, $sc:expr, $dec:ident) => {
        fn $fn<'a>(&'a self, host: H<'a>, $($arg: $ty),*) -> HostFuture<'a, HRes<$ret>> {
            Box::pin(async move {
                let s = $sc;
                crate::remote::$dec(&self.run(host, RemoteCall::new(s)).await?)
            })
        }
    };
}
pub trait HostTransport: Send + Sync {
    fn run<'a>(&'a self, host: H<'a>, call: RemoteCall) -> HostFuture<'a, HRes<RemoteOutput>>;
    rpc!(
        spawn_detached(argv: &'a [String], log: &'a str, pdirs: &'a [String]) -> i32,
        crate::remote::spawn_script(argv, log, pdirs),
        decode_pid
    );
    rpc!(
        stop_pid(pid: i32) -> (),
        crate::remote::stop_pid_script(pid),
        decode_ack
    );
    rpc!(
        stop_group(pid: i32) -> (),
        crate::remote::stop_group_script(pid),
        decode_ack
    );
    rpc!(
        read_file(path: &'a str) -> Vec<u8>,
        crate::remote::read_file_script(path),
        decode_blob
    );
    rpc!(
        write_file(path: &'a str, contents: Vec<u8>) -> (),
        crate::remote::write_file_script(path, &contents),
        decode_ack
    );
    rpc!(
        replace_file_if_unchanged(path: &'a str, exp: Option<&'a [u8]>, contents: Vec<u8>) -> bool,
        crate::remote::replace_file_if_unchanged_script(path, exp, &contents),
        decode_file_replacement
    );
    rpc!(
        list_dir(path: &'a str) -> Vec<String>,
        crate::remote::list_dir_script(path),
        decode_names
    );
    fn open_forward<'a>(
        &'a self,
        host: H<'a>,
        f: PortForward,
    ) -> HostFuture<'a, Result<PathBuf, ForwardError>>;
    fn close_forward<'a>(&'a self, host: H<'a>, f: PortForward) -> HostFuture<'a, HRes<()>>;
    fn close_connection<'a>(&'a self, host: H<'a>) -> HostFuture<'a, HRes<()>>;
}
#[derive(Default)]
pub struct SshTransport;
impl SshTransport {
    pub fn new() -> Self {
        Self
    }
    async fn ssh_out(argv: &[String], tgt: &str, to: Duration, sock: &Path) -> HRes<RemoteOutput> {
        let mut cmd = tokio::process::Command::new(SSH_BIN);
        cmd.args(argv)
            .env(CONTROL_SOCKET_ENV, sock)
            .stdin(Stdio::null());
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let o = match tokio::time::timeout(to, cmd.output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return Err(HostError::unreachable(format!("无法启动 {SSH_BIN}：{e}"))),
            Err(_) => {
                let s = to.as_secs();
                return Err(HostError::timeout(format!("ssh {tgt} 在 {s} 秒内没有返回")));
            }
        };
        let status = o.status.code().unwrap_or(SSH_FAILURE_STATUS);
        let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
        Ok(RemoteOutput {
            status,
            stdout,
            stderr,
        })
    }
    async fn script(&self, h: H<'_>, call: RemoteCall) -> HRes<RemoteOutput> {
        let argv = ssh_argv(&h.target, &script_command(&call.script, call.shell))?;
        if let Some(d) = h.socket.parent().filter(|d| !d.is_dir()) {
            let dd = d.display();
            std::fs::create_dir_all(d)
                .map_err(|e| HostError::cfg(format!("无法建立启动器的 ssh 连接目录 {dd}：{e}")))?;
        }
        let o = Self::ssh_out(&argv, &h.target, call.timeout, &h.socket).await?;
        if o.status == SSH_FAILURE_STATUS {
            return Err(ssh_failure(&h.target, &o.stderr));
        }
        Ok(o)
    }
    async fn ctrl(&self, sock: &Path, act: &str, fwd: Option<&PortForward>) -> HRes<RemoteOutput> {
        let argv = isolated_control_argv(act, fwd);
        Self::ssh_out(&argv, "控制命令", CONTROL_TIMEOUT, sock).await
    }
    async fn finish_ctrl(&self, h: H<'_>, act: &str, fwd: Option<&PortForward>) -> HRes<()> {
        let o = self.ctrl(&h.socket, act, fwd).await?;
        if o.status != 0 {
            return Err(ssh_failure(&h.target, &o.stderr));
        }
        Ok(())
    }
}
impl HostTransport for SshTransport {
    fn run<'a>(&'a self, h: H<'a>, c: RemoteCall) -> HostFuture<'a, HRes<RemoteOutput>> {
        Box::pin(async move { self.script(h, c).await })
    }
    fn open_forward<'a>(
        &'a self,
        h: H<'a>,
        f: PortForward,
    ) -> HostFuture<'a, Result<PathBuf, ForwardError>> {
        Box::pin(async move {
            let warm = h.socket.exists()
                && self
                    .ctrl(&h.socket, "check", None)
                    .await
                    .is_ok_and(|o| o.status == 0);
            if !warm {
                let c = RemoteCall::new(crate::remote::hello_script());
                self.script(h, c).await.map_err(ForwardError::Connect)?;
            }
            let r = self.ctrl(&h.socket, "forward", Some(&f)).await;
            let o = r.map_err(|e| ForwardError::Unconfirmed(e.to_string()))?;
            ForwardError::from_control_output(o)?;
            Ok(h.socket.clone())
        })
    }
    fn close_forward<'a>(&'a self, h: H<'a>, f: PortForward) -> HostFuture<'a, HRes<()>> {
        Box::pin(async move { self.finish_ctrl(h, "cancel", Some(&f)).await })
    }
    fn close_connection<'a>(&'a self, h: H<'a>) -> HostFuture<'a, HRes<()>> {
        Box::pin(async move { self.finish_ctrl(h, "exit", None).await })
    }
}
fn unbracket(h: &str) -> &str {
    h.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(h)
}
fn ssh_destination(w: &str) -> String {
    match w.split_once('@') {
        Some((u, h)) => format!("{u}@{}", unbracket(h)),
        None => unbracket(w).into(),
    }
}
fn valid_destination(dst: &str) -> bool {
    let ok = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && s.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
    };
    let host = match dst.split_once('@') {
        Some((u, h)) if ok(u) => h,
        Some(_) => return false,
        None => dst,
    };
    if ok(host) {
        return true;
    }
    let lit = unbracket(host);
    let addr = match lit.split_once('%') {
        Some((a, sc)) if ok(sc) => a,
        Some(_) => return false,
        None => lit,
    };
    addr.parse::<std::net::Ipv6Addr>().is_ok()
}
fn parse_target<'a>(parts: &[&'a str]) -> HRes<(&'a str, Option<u16>)> {
    let (dst, port) = match *parts {
        [d] => (d, None),
        ["-p", p, d] | [d, "-p", p] => (d, Some(p)),
        [o, d] | [d, o] if o.starts_with("-p") => (d, o.strip_prefix("-p")),
        _ => return Err(HostError::cfg(TARGET_HELP)),
    };
    if !valid_destination(dst) {
        return Err(HostError::cfg(TARGET_HELP));
    }
    let port = match port {
        Some(v) => {
            let ok = v
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0 && v.bytes().all(|b| b.is_ascii_digit()));
            Some(ok.ok_or_else(|| {
                HostError::cfg("SSH 目标的端口必须是 1 到 65535 的整数，例如 user@host -p 2222。")
            })?)
        }
        None => None,
    };
    Ok((dst, port))
}
fn parse_target_text(t: &str) -> HRes<(&str, Option<u16>)> {
    let t = t.trim();
    if t.chars()
        .any(|c| c.is_whitespace() && !matches!(c, ' ' | '\t'))
    {
        return Err(HostError::cfg(TARGET_HELP));
    }
    parse_target(&t.split_whitespace().collect::<Vec<_>>())
}
pub(crate) fn validate_target(t: &str) -> HRes<()> {
    parse_target_text(t).map(drop)
}
pub(crate) fn shell_target(t: &str) -> String {
    let safe =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '@' | ':' | '%');
    let ws: Vec<_> = t
        .split_whitespace()
        .map(|w| {
            let w = ssh_destination(w);
            if w.chars().all(safe) {
                w
            } else {
                crate::remote::quote(&w)
            }
        })
        .collect();
    ws.join(" ")
}
pub(crate) fn is_multiplex_option_repair(old: &str, new: &str) -> bool {
    if validate_target(old).is_ok() {
        return false;
    }
    let mux = |o: &str| {
        o.split_once('=').is_some_and(|(k, v)| {
            !v.is_empty()
                && ["ControlPath", "ControlMaster", "ControlPersist"]
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(k))
        })
    };
    let (mut parts, mut args) = (vec![], old.split_whitespace().peekable());
    while let Some(a) = args.next() {
        match a {
            "--" => return false,
            "-M" => {}
            "-S" if args.peek().is_some_and(|v| !v.starts_with('-')) => {
                args.next();
            }
            "-o" if args.peek().is_some_and(|v| mux(v)) => {
                args.next();
            }
            a if (a.starts_with("-S") && a.len() > 2) || a.strip_prefix("-o").is_some_and(mux) => {}
            a => parts.push(a),
        }
    }
    parse_target(&parts)
        .ok()
        .zip(parse_target_text(new).ok())
        .is_some_and(|(a, b)| a == b)
}
pub(crate) fn ssh_argv(t: &str, cmd: &[String]) -> HRes<Vec<String>> {
    let (dst, port) = parse_target_text(t)?;
    let base = format!("-o BatchMode=yes -o ControlMaster=auto -S {CONTROL_SOCKET_ARG} -o ControlPersist={CONTROL_PERSIST_SECS} -o ServerAliveInterval=30 -o ServerAliveCountMax=3 -o ConnectTimeout={CONNECT_TIMEOUT_SECS}");
    let mut a: Vec<String> = base.split(' ').map(Into::into).collect();
    if let Some(p) = port {
        a.extend(["-p".into(), p.to_string()]);
    }
    a.extend(["--".into(), ssh_destination(dst)]);
    a.extend(cmd.iter().cloned());
    Ok(a)
}

pub fn script_command(script: &str, shell: Shell) -> Vec<String> {
    let fl = if shell == Shell::Login { "-ilc" } else { "-c" };
    vec![REMOTE_SHELL.into(), fl.into(), crate::remote::quote(script)]
}

pub fn effective_ssh_hostname(t: &str) -> HRes<String> {
    let argv = ssh_argv(t, &[])?;
    let sock = std::env::temp_dir().join(format!("dsh-ssh-probe-{}.sock", std::process::id()));
    let out = std::process::Command::new(SSH_BIN)
        .args(["-G", "-T"])
        .args(&argv)
        .env(CONTROL_SOCKET_ENV, &sock)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| HostError::cfg(format!("无法运行 ssh -G 解析目标地址：{e}")))?;
    if !out.status.success() {
        return Err(HostError::cfg(format!(
            "ssh -G 无法解析目标 {t}：{}",
            stderr_tail(&String::from_utf8_lossy(&out.stderr))
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter_map(|l| l.trim().split_once(' '))
        .find(|(k, v)| k.eq_ignore_ascii_case("hostname") && !v.trim().is_empty())
        .map(|(_, v)| unbracket(v.trim()).to_string())
        .ok_or_else(|| HostError::cfg(format!("ssh -G 未返回目标 {t} 的 hostname")))
}

pub fn ssh_connection_ip(target: &str) -> Result<std::net::IpAddr, String> {
    let hn = effective_ssh_hostname(target).map_err(|e| e.to_string())?;
    let raw = hn.split('%').next().unwrap_or(&hn);
    if let Ok(ip) = raw.parse::<std::net::IpAddr>() {
        return Ok(ip);
    }
    let mut addrs: Vec<std::net::IpAddr> = (hn.as_str(), 22)
        .to_socket_addrs()
        .map_err(|e| format!("无法解析 SSH 主机地址「{hn}」对应的 IP：{e}"))?
        .map(|sa| sa.ip())
        .collect();
    addrs.sort_by_key(|ip| match ip {
        std::net::IpAddr::V4(v4) if crate::launch_address::is_tailscale_ipv4(*v4) => 0,
        std::net::IpAddr::V4(v4) if !v4.is_loopback() => 1,
        std::net::IpAddr::V4(_) => 2,
        std::net::IpAddr::V6(v6) if v6.is_loopback() => 3,
        std::net::IpAddr::V6(_) => 4,
    });
    addrs
        .into_iter()
        .next()
        .ok_or_else(|| format!("SSH 主机地址「{hn}」没有解析到可用 IP"))
}
fn hex_digest(b: &[u8], n: usize) -> String {
    Sha256::digest(b)
        .iter()
        .take(n)
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn socket_path(dir: &Path, t: &str) -> HRes<PathBuf> {
    socket_path_with_home(dir, t, std::env::var_os("HOME").as_deref().map(Path::new))
}
fn socket_path_with_home(dir: &Path, t: &str, home: Option<&Path>) -> HRes<PathBuf> {
    let sh = hex_digest(t.as_bytes(), 8);
    let own = dir.join("ssh").join(format!("{sh}.sock"));
    if own.as_os_str().len() <= MAX_SOCKET_PATH {
        return Ok(own);
    }
    if let Some(h) = home.filter(|p| p.is_absolute()) {
        let sc = hex_digest(dir.as_os_str().as_encoded_bytes(), 4);
        let fb = h.join(SHORT_SOCKET_DIR).join(format!("{sc}-{sh}.sock"));
        if fb.as_os_str().len() <= MAX_SOCKET_PATH {
            return Ok(fb);
        }
    }
    Err(socket_len_err())
}
fn socket_len_err() -> HostError {
    HostError::cfg(format!("启动器在本机找不到可用的 SSH 控制 socket 路径。路径最多可用 {MAX_SOCKET_PATH} 字节。请在设置中将启动器的「数据目录」换到更短的本机路径。"))
}
pub fn ssh_failure(target: &str, stderr: &str) -> HostError {
    let low = stderr.to_lowercase();
    if low.contains("controlpath too long") || low.contains("too long for unix domain socket") {
        return socket_len_err();
    }
    let t = shell_target(target);
    let kind = if AUTH_HINTS.split('|').any(|h| low.contains(h)) {
        HostErrorKind::Auth
    } else if low.contains("timed out") || low.contains("timeout") {
        HostErrorKind::Timeout
    } else {
        HostErrorKind::Unreachable
    };
    let tail = stderr_tail(&crate::applog::redact_urls(stderr));
    let lead = if tail.is_empty() {
        "ssh 没有说明原因"
    } else {
        &tail
    };
    let msg = match kind {
        HostErrorKind::Auth => format!("{lead}。启动器只支持免密连接（密钥或 ssh-agent）：请先在终端里跑一次 ssh {t} 确认能直接登录，第一次连接要在那里接受主机密钥（密码与口令启动器不保存）"),
        HostErrorKind::Timeout => format!("{lead}。连接 {t} 超过 {CONNECT_TIMEOUT_SECS} 秒没有回应：确认网络能到这台机器"),
        HostErrorKind::Unreachable if tail.is_empty() => format!("ssh 什么都没说就退出了：这既可能是连不上 {t}，也可能是启动器自己那条连接刚被断开（撤销转发、退出启动器时会这样）。先在终端里跑一次 ssh {t} 确认能登录，再重试一次"),
        HostErrorKind::Unreachable => format!("{tail}。确认 ssh {t} 这台机器开着、地址没写错"),
        _ => tail,
    };
    HostError::new(kind, msg)
}
pub(crate) fn stderr_tail(stderr: &str) -> String {
    let skip = |l: &&str| {
        !l.is_empty()
            && !l.contains("no job control in this shell")
            && !l.contains("cannot set terminal process group")
    };
    let mut ls: Vec<_> = stderr.lines().map(str::trim).filter(skip).collect();
    if ls.len() > 3 {
        ls = ls.split_off(ls.len() - 3);
    }
    let t = ls.join("；");
    if t.chars().count() > 400 {
        t.chars().take(400).collect::<String>() + "…"
    } else {
        t
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshAlias {
    pub alias: String,
    pub host_name: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
}
pub fn ssh_aliases() -> Result<Vec<SshAlias>, String> {
    let h = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let h = h.ok_or("无法找到本机的家目录来读取 SSH 配置")?;
    ssh_aliases_at(&h.join(".ssh/config"))
}
fn ssh_aliases_at(p: &Path) -> Result<Vec<SshAlias>, String> {
    match std::fs::read_to_string(p) {
        Ok(t) => Ok(parse_ssh_config(&t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("无法读取 SSH 配置 {}：{e}", p.display())),
    }
}
pub fn parse_ssh_config(text: &str) -> Vec<SshAlias> {
    let (mut aliases, mut block): (Vec<SshAlias>, Vec<usize>) = (vec![], vec![]);
    for l in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let cut = l
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(l.len());
        let v = l[cut..]
            .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
            .trim();
        let v = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(v)
            .trim();
        match l[..cut].to_ascii_lowercase().as_str() {
            "host" => {
                block.clear();
                for pat in v
                    .split_whitespace()
                    .filter(|p| !p.contains(['*', '?', '!']))
                {
                    let i = aliases
                        .iter()
                        .position(|a| a.alias == pat)
                        .unwrap_or_else(|| {
                            aliases.push(SshAlias {
                                alias: pat.into(),
                                host_name: None,
                                user: None,
                                port: None,
                            });
                            aliases.len() - 1
                        });
                    block.push(i);
                }
            }
            "match" => block.clear(),
            "hostname" => block.iter().for_each(|&i| {
                aliases[i].host_name.get_or_insert_with(|| v.into());
            }),
            "user" => block.iter().for_each(|&i| {
                aliases[i].user.get_or_insert_with(|| v.into());
            }),
            "port" => {
                if let Ok(p) = v.parse() {
                    block.iter().for_each(|&i| {
                        aliases[i].port.get_or_insert(p);
                    });
                }
            }
            _ => {}
        }
    }
    aliases
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{host as mk_host, TempDir};

    fn rhost(target: &str) -> Host {
        mk_host(
            "host-lab",
            target,
            Some("/home/u/.local/share/dsh-launcher"),
        )
    }

    fn ssh_g(argv: &[String], socket: &Path, extra: &[&str]) -> String {
        let out = std::process::Command::new(SSH_BIN)
            .args(["-G", "-T"])
            .args(extra)
            .args(argv)
            .env(CONTROL_SOCKET_ENV, socket)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn effective_ssh_hostname_resolves_alias_and_literal() {
        assert_eq!(
            effective_ssh_hostname("100.64.5.6").as_deref().ok(),
            Some("100.64.5.6")
        );
        assert_eq!(
            effective_ssh_hostname("192.168.1.20").as_deref().ok(),
            Some("192.168.1.20")
        );
    }

    #[test]
    fn socket_paths_respect_budget_scope_and_errors() {
        let long = Path::new(
            "/Users/averylongusername/Library/Application Support/in.dsh-plug.dsh-launcher",
        );
        let home = Some(Path::new("/Users/fixture"));
        let s1 = socket_path_with_home(long, "lab", home).unwrap();
        assert!(s1.as_os_str().len() <= MAX_SOCKET_PATH);
        assert!(s1.starts_with("/Users/fixture/.dsh-launcher-ssh"));
        for bad in [None, Some(Path::new("")), Some(long)] {
            let e = socket_path_with_home(long, "fixture.invalid", bad).unwrap_err();
            assert_eq!(e.kind, HostErrorKind::Configuration);
            assert!(
                e.message.contains("控制 socket")
                    && e.message.contains("86")
                    && e.message.contains("数据目录")
            );
        }
        let stock = Path::new("/Users/me/Library/Application Support/in.dsh-plug.dsh-launcher");
        assert!(
            socket_path_with_home(stock, "lab", home)
                .unwrap()
                .as_os_str()
                .len()
                <= MAX_SOCKET_PATH
        );
        let d1 = Path::new(
            "/Users/averylongusername/Library/Application Support/one/in.dsh-plug.dsh-launcher",
        );
        let d2 = Path::new(
            "/Users/averylongusername/Library/Application Support/two/in.dsh-plug.dsh-launcher",
        );
        assert_ne!(
            socket_path_with_home(d1, "lab", home).unwrap(),
            socket_path_with_home(d2, "lab", home).unwrap()
        );
        let short_dir = Path::new("/Users/me/.dsh-launcher");
        let a = RemoteHost::of(&rhost("zjq_aliyun"), short_dir).unwrap();
        let b = RemoteHost::of(&rhost("user@example.com -p 2222"), short_dir).unwrap();
        assert!(
            a.socket.starts_with(short_dir.join("ssh"))
                && a.socket != b.socket
                && a.socket.extension().unwrap() == "sock"
        );
        assert!(RemoteHost::of(&Host::local(), short_dir)
            .unwrap_err()
            .message
            .contains("本机"));
    }

    #[test]
    fn ssh_argv_control_and_config_alias_parse_cleanly() {
        let host = RemoteHost::of(
            &rhost("user@fixture.invalid -p 2222"),
            Path::new("/Users/me/launcher data 100%"),
        )
        .unwrap();
        let cmd = script_command("echo hi", Shell::Plain);
        let argv = ssh_argv(&host.target, &cmd).unwrap();
        assert!(
            argv.contains(&"BatchMode=yes".into()) && argv.contains(&"ControlMaster=auto".into())
        );
        assert!(argv.windows(2).any(|p| p == ["-S", CONTROL_SOCKET_ARG]));
        let cfg = ssh_g(&argv, &host.socket, &["-F", "/dev/null"]);
        for line in [
            "batchmode yes",
            "port 2222",
            "user user",
            &format!("controlpath {}", host.socket.display()),
        ] {
            assert!(cfg.lines().any(|l| l.trim() == line), "{line}\n{cfg}");
        }

        let dir = TempDir::new("ssh-alias");
        let f = dir.write("config", "Host fixture-alias\n  HostName fixture.invalid\n  User dev\n  Port 2200\n  ControlPath none\n  ControlMaster no\n");
        let ah = RemoteHost::of(&rhost("fixture-alias"), Path::new("/launcher")).unwrap();
        let acfg = ssh_g(
            &ssh_argv(&ah.target, &[]).unwrap(),
            &ah.socket,
            &["-F", f.to_str().unwrap()],
        );
        for line in [
            "hostname fixture.invalid",
            "user dev",
            "port 2200",
            "controlmaster auto",
            &format!("controlpath {}", ah.socket.display()),
        ] {
            assert!(acfg.lines().any(|l| l == line), "{line}\n{acfg}");
        }

        let fwd = PortForward {
            local_port: 3080,
            remote_host: "127.0.0.1".into(),
            remote_port: 3080,
        };
        assert_eq!(forward_spec(&fwd), "127.0.0.1:3080:127.0.0.1:3080");
        for (a, want_fwd) in [
            (isolated_control_argv("forward", Some(&fwd)), 1),
            (isolated_control_argv("cancel", Some(&fwd)), 1),
            (isolated_control_argv("exit", None), 0),
        ] {
            let c = ssh_g(&a, &host.socket, &["-F", "/dev/null"]);
            assert!(c
                .lines()
                .any(|l| l == format!("controlpath {}", host.socket.display())));
            let n = c
                .lines()
                .filter(|l| l.starts_with("localforward ") && l.contains("127.0.0.1"))
                .count();
            assert_eq!(n, want_fwd);
        }
    }

    #[test]
    fn target_parsing_quoting_ipv6_and_repair_work() {
        let cmd = script_command("printf 'a b' \"$HOME\"", Shell::Login);
        assert_eq!(
            cmd,
            [REMOTE_SHELL, "-ilc", "'printf '\\''a b'\\'' \"$HOME\"'"]
        );
        assert_eq!(
            script_command("true", RemoteCall::new("true").shell)[1],
            "-c"
        );
        for t in [
            "user@example.com -p 2222",
            "-p 2222 user@example.com",
            "user@example.com -p2222",
            "-p2222 user@example.com",
        ] {
            let a = ssh_argv(t, &cmd).unwrap();
            let sep = a.iter().position(|x| x == "--").unwrap();
            assert_eq!(
                &a[sep - 2..sep + 2],
                ["-p", "2222", "--", "user@example.com"]
            );
        }
        for bad in [
            "a extra",
            "-v a",
            "a -p",
            "a -p 0",
            "a -p 65536",
            "a/b",
            "a\n-p 22",
            "a -S none",
            "a -o ControlPath=none",
            "a -oControlMaster=no",
        ] {
            let e = RemoteHost::of(&rhost(bad), Path::new("/l")).unwrap_err();
            assert_eq!(e.kind, HostErrorKind::Configuration, "{bad}");
            assert!(e.message.contains("SSH 目标") && e.message.contains("-p 2222"));
        }
        assert!(is_multiplex_option_repair(
            "lab -p2222 -oControlPath=none -o controlmaster=no",
            "-p 2222 lab"
        ));
        assert!(!is_multiplex_option_repair("lab -v -S none", "lab"));
        assert!(!is_multiplex_option_repair("lab -S none", "lab -p 22"));
        for (t, exp) in [
            ("dev@2001:db8::1", "dev@2001:db8::1"),
            ("dev@[2001:db8::1]", "dev@2001:db8::1"),
            ("fe80::1%en0", "fe80::1%en0"),
        ] {
            assert_eq!(ssh_argv(t, &[]).unwrap().last().unwrap(), exp);
        }
        assert_eq!(
            shell_target("dev@[2001:db8::1] -p 2222"),
            "dev@2001:db8::1 -p 2222"
        );
    }

    #[test]
    fn ssh_failure_classification_and_config_aliases_work() {
        for msg in ["ControlPath too long", "too long for Unix domain socket"] {
            let e = ssh_failure("lab", msg);
            assert!(
                e.message.contains("控制 socket")
                    && e.message.contains("86")
                    && !e.message.contains("确认 ssh")
            );
        }
        assert_eq!(
            ssh_failure("lab", "Connection refused").kind,
            HostErrorKind::Unreachable
        );
        assert_eq!(
            ssh_failure("lab", "Permission denied (publickey)").kind,
            HostErrorKind::Auth
        );
        assert_eq!(
            ssh_failure("lab", "Host key verification failed").kind,
            HostErrorKind::Auth
        );
        assert_eq!(
            ssh_failure("lab", "Operation timed out").kind,
            HostErrorKind::Timeout
        );
        let silent = ssh_failure("lab", "");
        assert!(
            silent.message.contains("启动器自己那条连接")
                && silent.message.contains("ssh lab")
                && !silent.message.contains("这台机器开着")
        );
        let chatter = ssh_failure(
            "lab",
            "bash: no job control in this shell\npnpm: command not found\n",
        );
        assert!(
            chatter.message.contains("pnpm: command not found")
                && !chatter.message.contains("no job control")
        );

        let aliases = parse_ssh_config("# c\nHost lab\n  HostName 10.0.0.7\n  User deploy\n  Port 2222\nHost *\n  Port 9\nHost web db\n  User=root\nHost *.x\n  Port 22\nHost tail\n  HostName e.com\nMatch host lab\n  Port 2200\n");
        assert_eq!(
            aliases.iter().map(|a| a.alias.as_str()).collect::<Vec<_>>(),
            ["lab", "web", "db", "tail"]
        );
        assert_eq!(
            (
                aliases[0].host_name.as_deref(),
                aliases[0].user.as_deref(),
                aliases[0].port
            ),
            (Some("10.0.0.7"), Some("deploy"), Some(2222))
        );
        assert_eq!(
            (
                aliases[1].user.as_deref(),
                aliases[2].user.as_deref(),
                aliases[3].port
            ),
            (Some("root"), Some("root"), None)
        );
        assert!(ssh_aliases_at(&crate::test_scratch_path("missing-ssh"))
            .unwrap()
            .is_empty());
        assert!(ssh_aliases_at(Path::new(env!("CARGO_MANIFEST_DIR")))
            .unwrap_err()
            .contains("读取 SSH 配置"));
    }

    #[tokio::test]
    #[ignore = "需要一台能免密登录的 ssh 主机（DSH_LAUNCHER_TEST_SSH_HOST）"]
    async fn a_real_ssh_binds_the_socket_the_launcher_derives() {
        let Ok(target) = std::env::var("DSH_LAUNCHER_TEST_SSH_HOST") else {
            return;
        };
        let dir = PathBuf::from(std::env::var("HOME").unwrap())
            .join("Library/Application Support/in.dsh-plug.dsh-launcher");
        let host = RemoteHost::of(&rhost(&target), &dir).unwrap();
        let t = SshTransport::new();
        assert!(t
            .run(&host, RemoteCall::new("echo bound"))
            .await
            .unwrap()
            .stdout
            .contains("bound"));
        let _ = t.close_connection(&host).await;
    }
}
