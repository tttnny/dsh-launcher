use crate::config::Host;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

pub const SSH_BIN: &str = "/usr/bin/ssh";

pub const REMOTE_SHELL: &str = "/bin/bash";

const CONNECT_TIMEOUT_SECS: u64 = 10;

const CONTROL_PERSIST_SECS: u64 = 60;

const SSH_FAILURE_STATUS: i32 = 255;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub type HostFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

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

impl HostError {
    pub fn new(kind: HostErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn unreachable(message: impl Into<String>) -> Self {
        Self::new(HostErrorKind::Unreachable, message)
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::new(HostErrorKind::Auth, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(HostErrorKind::Timeout, message)
    }

    pub fn remote_command(message: impl Into<String>) -> Self {
        Self::new(HostErrorKind::RemoteCommand, message)
    }

    fn configuration(message: impl Into<String>) -> Self {
        Self::new(HostErrorKind::Configuration, message)
    }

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
        Self {
            script: script.into(),
            timeout: DEFAULT_TIMEOUT,
            shell: Shell::Plain,
        }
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
    pub fn of(host: &Host, launcher_data_dir: &Path) -> Result<Self, HostError> {
        let target = host.ssh_target.trim();
        if host.builtin {
            return Err(HostError::unreachable(format!(
                "「{}」是本机：它就在这台 Mac 上，没有需要连接的机器",
                host.display_name
            )));
        }
        validate_target(target)?;
        Ok(Self {
            id: host.id.clone(),
            target: target.to_string(),
            socket: socket_path(launcher_data_dir, target)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForward {
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

pub(crate) const FORWARD_BIND_HOST: &str = "127.0.0.1";
const CONTROL_SOCKET_ENV: &str = "DSH_LAUNCHER_CONTROL_SOCKET";
const CONTROL_SOCKET_ARG: &str = "${DSH_LAUNCHER_CONTROL_SOCKET}";

pub fn forward_spec(forward: &PortForward) -> String {
    format!(
        "{FORWARD_BIND_HOST}:{}:{}:{}",
        forward.local_port, forward.remote_host, forward.remote_port
    )
}

fn isolated_control_argv(action: &str, forward: Option<&PortForward>) -> Vec<String> {
    let mut argv = vec![
        "-F".to_string(),
        "/dev/null".to_string(),
        "-S".to_string(),
        CONTROL_SOCKET_ARG.to_string(),
        "-O".to_string(),
        action.to_string(),
    ];
    if let Some(forward) = forward {
        argv.push("-L".to_string());
        argv.push(forward_spec(forward));
    }
    argv.push("localhost".to_string());
    argv
}

#[derive(Clone, Debug)]
pub enum ForwardError {
    Connect(HostError),
    Rejected(String),
    Unconfirmed(String),
}

impl ForwardError {
    pub(crate) fn from_control_output(output: RemoteOutput) -> Result<(), Self> {
        if output.status == 0 {
            return Ok(());
        }
        let detail = stderr_tail(&crate::applog::redact_urls(&output.stderr));
        let mux_rejected = output.stderr.lines().any(|line| {
            line.trim() == "mux_client_forward: forwarding request failed: Port forwarding failed"
        });
        if output.status == SSH_FAILURE_STATUS && mux_rejected {
            return Err(Self::Rejected(detail));
        }
        if detail.is_empty() {
            return Err(Self::Unconfirmed(format!(
                "ssh 控制命令退出（状态 {}），未返回说明",
                output.status
            )));
        }
        Err(Self::Unconfirmed(detail))
    }
}

pub trait HostTransport: Send + Sync {
    fn run<'a>(
        &'a self,
        host: &'a RemoteHost,
        call: RemoteCall,
    ) -> HostFuture<'a, Result<RemoteOutput, HostError>>;

    fn spawn_detached<'a>(
        &'a self,
        host: &'a RemoteHost,
        argv: &'a [String],
        log_path: &'a str,
        path_dirs: &'a [String],
    ) -> HostFuture<'a, Result<i32, HostError>>;

    fn stop_pid<'a>(
        &'a self,
        host: &'a RemoteHost,
        pid: i32,
    ) -> HostFuture<'a, Result<(), HostError>>;

    fn stop_group<'a>(
        &'a self,
        host: &'a RemoteHost,
        pid: i32,
    ) -> HostFuture<'a, Result<(), HostError>>;

    fn read_file<'a>(
        &'a self,
        host: &'a RemoteHost,
        path: &'a str,
    ) -> HostFuture<'a, Result<Vec<u8>, HostError>>;

    fn write_file<'a>(
        &'a self,
        host: &'a RemoteHost,
        path: &'a str,
        contents: Vec<u8>,
    ) -> HostFuture<'a, Result<(), HostError>>;

    fn replace_file_if_unchanged<'a>(
        &'a self,
        host: &'a RemoteHost,
        path: &'a str,
        expected: Option<&'a [u8]>,
        contents: Vec<u8>,
    ) -> HostFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            let script = crate::remote::replace_file_if_unchanged_script(path, expected, &contents);
            let out = self.run(host, RemoteCall::new(script)).await?;
            crate::remote::decode_file_replacement(&out)
        })
    }

    fn list_dir<'a>(
        &'a self,
        host: &'a RemoteHost,
        path: &'a str,
    ) -> HostFuture<'a, Result<Vec<String>, HostError>>;

    fn open_forward<'a>(
        &'a self,
        host: &'a RemoteHost,
        forward: PortForward,
    ) -> HostFuture<'a, Result<PathBuf, ForwardError>>;

    fn close_forward<'a>(
        &'a self,
        host: &'a RemoteHost,
        forward: PortForward,
    ) -> HostFuture<'a, Result<(), HostError>>;

    fn close_connection<'a>(
        &'a self,
        host: &'a RemoteHost,
    ) -> HostFuture<'a, Result<(), HostError>>;
}

#[derive(Default)]
pub struct SshTransport;

impl SshTransport {
    pub fn new() -> Self {
        Self
    }

    async fn dial(
        &self,
        host: &RemoteHost,
        command: &[String],
        timeout: Duration,
    ) -> Result<RemoteOutput, HostError> {
        let argv = ssh_argv(&host.target, command)?;
        if let Some(dir) = host.socket.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                HostError::configuration(format!(
                    "无法建立启动器的 ssh 连接目录 {}：{e}",
                    dir.display()
                ))
            })?;
        }
        let output = Self::ssh_output(&argv, &host.target, timeout, &host.socket).await?;
        if output.status == SSH_FAILURE_STATUS {
            return Err(ssh_failure(&host.target, &output.stderr));
        }
        Ok(output)
    }

    async fn ssh_output(
        argv: &[String],
        target: &str,
        timeout: Duration,
        socket: &Path,
    ) -> Result<RemoteOutput, HostError> {
        let mut cmd = tokio::process::Command::new(SSH_BIN);
        cmd.args(argv);
        cmd.env(CONTROL_SOCKET_ENV, socket);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        let output = match tokio::time::timeout(timeout, cmd.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => return Err(HostError::unreachable(format!("无法启动 {SSH_BIN}：{e}"))),
            Err(_) => {
                return Err(HostError::timeout(format!(
                    "ssh {target} 在 {} 秒内没有返回",
                    timeout.as_secs()
                )))
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let status = output.status.code().unwrap_or(SSH_FAILURE_STATUS);
        Ok(RemoteOutput {
            status,
            stdout,
            stderr,
        })
    }

    async fn script(&self, host: &RemoteHost, call: RemoteCall) -> Result<RemoteOutput, HostError> {
        let command = script_command(&call.script, call.shell);
        self.dial(host, &command, call.timeout).await
    }

    async fn control(
        &self,
        socket: &Path,
        action: &str,
        forward: Option<&PortForward>,
    ) -> Result<RemoteOutput, HostError> {
        let argv = isolated_control_argv(action, forward);
        Self::ssh_output(&argv, "控制命令", CONTROL_TIMEOUT, socket).await
    }

    async fn finish_control(
        &self,
        host: &RemoteHost,
        action: &str,
        forward: Option<&PortForward>,
    ) -> Result<(), HostError> {
        let output = self.control(&host.socket, action, forward).await?;
        if output.status != 0 {
            return Err(ssh_failure(&host.target, &output.stderr));
        }
        Ok(())
    }
}

const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

impl HostTransport for SshTransport {
    fn run<'a>(
        &'a self,
        host: &'a RemoteHost,
        call: RemoteCall,
    ) -> HostFuture<'a, Result<RemoteOutput, HostError>> {
        Box::pin(async move { self.script(host, call).await })
    }

    fn spawn_detached<'a>(
        &'a self,
        host: &'a RemoteHost,
        argv: &'a [String],
        log_path: &'a str,
        path_dirs: &'a [String],
    ) -> HostFuture<'a, Result<i32, HostError>> {
        Box::pin(async move {
            let call = RemoteCall::new(crate::remote::spawn_script(argv, log_path, path_dirs));
            let out = self.script(host, call).await?;
            crate::remote::decode_pid(&out)
        })
    }

    fn stop_pid<'a>(
        &'a self,
        host: &'a RemoteHost,
        pid: i32,
    ) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let call = RemoteCall::new(crate::remote::stop_pid_script(pid));
            let out = self.script(host, call).await?;
            crate::remote::decode_ack(&out)
        })
    }

    fn stop_group<'a>(
        &'a self,
        host: &'a RemoteHost,
        pid: i32,
    ) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let call = RemoteCall::new(crate::remote::stop_group_script(pid));
            let out = self.script(host, call).await?;
            crate::remote::decode_ack(&out)
        })
    }

    fn read_file<'a>(
        &'a self,
        host: &'a RemoteHost,
        path: &'a str,
    ) -> HostFuture<'a, Result<Vec<u8>, HostError>> {
        Box::pin(async move {
            let call = RemoteCall::new(crate::remote::read_file_script(path));
            let out = self.script(host, call).await?;
            crate::remote::decode_blob(&out)
        })
    }

    fn write_file<'a>(
        &'a self,
        host: &'a RemoteHost,
        path: &'a str,
        contents: Vec<u8>,
    ) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let call = RemoteCall::new(crate::remote::write_file_script(path, &contents));
            let out = self.script(host, call).await?;
            crate::remote::decode_ack(&out)
        })
    }

    fn list_dir<'a>(
        &'a self,
        host: &'a RemoteHost,
        path: &'a str,
    ) -> HostFuture<'a, Result<Vec<String>, HostError>> {
        Box::pin(async move {
            let call = RemoteCall::new(crate::remote::list_dir_script(path));
            let out = self.script(host, call).await?;
            crate::remote::decode_names(&out)
        })
    }

    fn open_forward<'a>(
        &'a self,
        host: &'a RemoteHost,
        forward: PortForward,
    ) -> HostFuture<'a, Result<PathBuf, ForwardError>> {
        Box::pin(async move {
            self.script(host, RemoteCall::new(crate::remote::hello_script()))
                .await
                .map_err(ForwardError::Connect)?;
            let output = self
                .control(&host.socket, "forward", Some(&forward))
                .await
                .map_err(|error| ForwardError::Unconfirmed(error.to_string()))?;
            ForwardError::from_control_output(output)?;
            Ok(host.socket.clone())
        })
    }

    fn close_forward<'a>(
        &'a self,
        host: &'a RemoteHost,
        forward: PortForward,
    ) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async move { self.finish_control(host, "cancel", Some(&forward)).await })
    }

    fn close_connection<'a>(
        &'a self,
        host: &'a RemoteHost,
    ) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async move { self.finish_control(host, "exit", None).await })
    }
}

const TARGET_HELP: &str = "SSH 目标只接受 SSH 别名、主机名或 user@host，可用 -p 2222 指定端口。\
    请移除额外选项，密钥或跳板等连接设置可写进 ~/.ssh/config，再填写对应别名。";

#[derive(PartialEq, Eq)]
struct SshTarget<'a> {
    destination: &'a str,
    port: Option<u16>,
}

fn unbracket(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|inside| inside.strip_suffix(']'))
        .unwrap_or(host)
}

fn ssh_destination(word: &str) -> String {
    match word.split_once('@') {
        Some((user, host)) => format!("{user}@{}", unbracket(host)),
        None => unbracket(word).to_string(),
    }
}

fn valid_destination(destination: &str) -> bool {
    let name = |part: &str| {
        !part.is_empty()
            && !part.starts_with('-')
            && part
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
    };
    let host = match destination.split_once('@') {
        Some((user, host)) if name(user) => host,
        Some(_) => return false,
        None => destination,
    };
    if name(host) {
        return true;
    }
    let literal = unbracket(host);
    let address = match literal.split_once('%') {
        Some((address, scope)) if name(scope) => address,
        Some(_) => return false,
        None => literal,
    };
    address.parse::<std::net::Ipv6Addr>().is_ok()
}

fn parse_target<'a>(parts: &[&'a str]) -> Result<SshTarget<'a>, HostError> {
    let (destination, port) = match *parts {
        [destination] => (destination, None),
        ["-p", port, destination] | [destination, "-p", port] => (destination, Some(port)),
        [option, destination] if option.starts_with("-p") => {
            (destination, option.strip_prefix("-p"))
        }
        [destination, option] if option.starts_with("-p") => {
            (destination, option.strip_prefix("-p"))
        }
        _ => return Err(HostError::configuration(TARGET_HELP)),
    };
    if !valid_destination(destination) {
        return Err(HostError::configuration(TARGET_HELP));
    }
    let port = port
        .map(|value| {
            value
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0 && value.bytes().all(|byte| byte.is_ascii_digit()))
                .ok_or_else(|| {
                    HostError::configuration(
                        "SSH 目标的端口必须是 1 到 65535 的整数，例如 user@host -p 2222。",
                    )
                })
        })
        .transpose()?;
    Ok(SshTarget { destination, port })
}

fn parse_target_text(target: &str) -> Result<SshTarget<'_>, HostError> {
    let target = target.trim();
    if target
        .chars()
        .any(|c| c.is_whitespace() && c != ' ' && c != '\t')
    {
        return Err(HostError::configuration(TARGET_HELP));
    }
    parse_target(&target.split_whitespace().collect::<Vec<_>>())
}

pub(crate) fn validate_target(target: &str) -> Result<(), HostError> {
    parse_target_text(target).map(|_| ())
}

pub(crate) fn shell_target(target: &str) -> String {
    target
        .split_whitespace()
        .map(|word| {
            let word = ssh_destination(word);
            if word.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '@' | ':' | '%')
            }) {
                word
            } else {
                crate::remote::quote(&word)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn is_multiplex_option_repair(old: &str, new: &str) -> bool {
    if validate_target(old).is_ok() {
        return false;
    }
    let mut parts = Vec::new();
    let mut args = old.split_whitespace().peekable();
    while let Some(arg) = args.next() {
        match arg {
            "--" => return false,
            "-M" => {}
            "-S" if args.peek().is_some_and(|value| !value.starts_with('-')) => {
                args.next();
            }
            "-o" if args.peek().is_some_and(|value| is_multiplex_config(value)) => {
                args.next();
            }
            arg if arg.starts_with("-S") && arg.len() > 2 => {}
            arg if arg.strip_prefix("-o").is_some_and(is_multiplex_config) => {}
            arg => parts.push(arg),
        }
    }
    let Ok(old) = parse_target(&parts) else {
        return false;
    };
    parse_target_text(new).is_ok_and(|new| old == new)
}

fn is_multiplex_config(option: &str) -> bool {
    let Some((keyword, value)) = option.split_once('=') else {
        return false;
    };
    !value.is_empty()
        && ["ControlPath", "ControlMaster", "ControlPersist"]
            .iter()
            .any(|name| name.eq_ignore_ascii_case(keyword))
}

pub(crate) fn ssh_argv(target: &str, command: &[String]) -> Result<Vec<String>, HostError> {
    let target = parse_target_text(target)?;
    let mut argv = vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ControlMaster=auto".to_string(),
        "-S".to_string(),
        CONTROL_SOCKET_ARG.to_string(),
        "-o".to_string(),
        format!("ControlPersist={CONTROL_PERSIST_SECS}"),
        "-o".to_string(),
        format!("ConnectTimeout={CONNECT_TIMEOUT_SECS}"),
    ];
    if let Some(port) = target.port {
        argv.extend(["-p".to_string(), port.to_string()]);
    }
    argv.extend(["--".to_string(), ssh_destination(target.destination)]);
    argv.extend(command.iter().cloned());
    Ok(argv)
}

pub fn script_command(script: &str, shell: Shell) -> Vec<String> {
    vec![
        REMOTE_SHELL.to_string(),
        match shell {
            Shell::Plain => "-c",
            Shell::Login => "-ilc",
        }
        .to_string(),
        crate::remote::quote(script),
    ]
}

fn socket_path(launcher_data_dir: &Path, target: &str) -> Result<PathBuf, HostError> {
    let home = std::env::var_os("HOME");
    socket_path_with_home(launcher_data_dir, target, home.as_deref().map(Path::new))
}

fn socket_path_with_home(
    launcher_data_dir: &Path,
    target: &str,
    home: Option<&Path>,
) -> Result<PathBuf, HostError> {
    let digest = Sha256::digest(target.as_bytes());
    let short: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();

    let own = launcher_data_dir.join("ssh").join(format!("{short}.sock"));
    if own.as_os_str().len() <= MAX_SOCKET_PATH {
        return Ok(own);
    }

    if let Some(home) = home.filter(|path| path.is_absolute()) {
        let scoped: String = Sha256::digest(launcher_data_dir.as_os_str().as_encoded_bytes())
            .iter()
            .take(4)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let fallback = home
            .join(SHORT_SOCKET_DIR)
            .join(format!("{scoped}-{short}.sock"));
        if fallback.as_os_str().len() <= MAX_SOCKET_PATH {
            return Ok(fallback);
        }
    }
    Err(socket_length_error())
}

const SHORT_SOCKET_DIR: &str = ".dsh-launcher-ssh";

const MAX_SOCKET_PATH: usize = 86;

pub fn ssh_failure(target: &str, stderr: &str) -> HostError {
    let said = stderr.to_lowercase();
    if said.contains("controlpath too long") || said.contains("too long for unix domain socket") {
        return socket_length_error();
    }
    let target = shell_target(target);
    let kind = ssh_failure_kind(stderr);
    let tail = stderr_tail(&crate::applog::redact_urls(stderr));
    let silent = tail.is_empty();
    let said = if silent {
        "ssh 没有说明原因".to_string()
    } else {
        tail
    };
    let message = match kind {
        HostErrorKind::Auth => format!(
            "{said}。启动器只支持免密连接（密钥或 ssh-agent）：请先在终端里跑一次 \
             ssh {target} 确认能直接登录，第一次连接要在那里接受主机密钥（密码与口令启动器不保存）"
        ),
        HostErrorKind::Timeout => format!(
            "{said}。连接 {target} 超过 {CONNECT_TIMEOUT_SECS} 秒没有回应：确认网络能到这台机器"
        ),
        HostErrorKind::Unreachable => {
            if silent {
                format!(
                    "ssh 什么都没说就退出了：这既可能是连不上 {target}，\
                     也可能是启动器自己那条连接刚被断开（撤销转发、退出启动器时会这样）。\
                     先在终端里跑一次 ssh {target} 确认能登录，再重试一次"
                )
            } else {
                format!("{said}。确认 ssh {target} 这台机器开着、地址没写错")
            }
        }
        HostErrorKind::RemoteCommand | HostErrorKind::Configuration => said,
    };
    HostError::new(kind, message)
}

fn socket_length_error() -> HostError {
    HostError::configuration(format!(
        "启动器在本机找不到可用的 SSH 控制 socket 路径。路径最多可用 {MAX_SOCKET_PATH} 字节。\
         请在设置中将启动器的「数据目录」换到更短的本机路径。"
    ))
}

fn ssh_failure_kind(stderr: &str) -> HostErrorKind {
    let said = stderr.to_lowercase();
    const AUTH: [&str; 6] = [
        "permission denied",
        "host key verification failed",
        "remote host identification has changed",
        "too many authentication failures",
        "no supported authentication methods",
        "authentication failed",
    ];
    if AUTH.iter().any(|hint| said.contains(hint)) {
        return HostErrorKind::Auth;
    }
    if said.contains("timed out") || said.contains("timeout") {
        return HostErrorKind::Timeout;
    }
    HostErrorKind::Unreachable
}

pub(crate) fn stderr_tail(stderr: &str) -> String {
    const KEEP: usize = 3;
    const MAX_CHARS: usize = 400;
    let mut lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !shell_chatter(line))
        .collect();
    if lines.len() > KEEP {
        lines = lines.split_off(lines.len() - KEEP);
    }
    let mut tail = lines.join("；");
    if tail.chars().count() > MAX_CHARS {
        tail = tail.chars().take(MAX_CHARS).collect::<String>() + "…";
    }
    tail
}

fn shell_chatter(line: &str) -> bool {
    line.contains("no job control in this shell")
        || line.contains("cannot set terminal process group")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshAlias {
    pub alias: String,
    pub host_name: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
}

pub fn ssh_aliases() -> Result<Vec<SshAlias>, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "无法找到本机的家目录来读取 SSH 配置".to_string())?;
    ssh_aliases_at(&home.join(".ssh").join("config"))
}

fn ssh_aliases_at(path: &Path) -> Result<Vec<SshAlias>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(parse_ssh_config(&text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("无法读取 SSH 配置 {}：{error}", path.display())),
    }
}

pub fn parse_ssh_config(text: &str) -> Vec<SshAlias> {
    let mut aliases: Vec<SshAlias> = Vec::new();
    let mut block: Vec<usize> = Vec::new();

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (keyword, value) = split_keyword(line);
        match keyword.to_ascii_lowercase().as_str() {
            "host" => {
                block.clear();
                for pattern in value.split_whitespace() {
                    if is_wildcard(pattern) {
                        continue;
                    }
                    let slot = match aliases.iter().position(|a| a.alias == pattern) {
                        Some(index) => index,
                        None => {
                            aliases.push(SshAlias {
                                alias: pattern.to_string(),
                                host_name: None,
                                user: None,
                                port: None,
                            });
                            aliases.len() - 1
                        }
                    };
                    block.push(slot);
                }
            }
            "match" => block.clear(),
            "hostname" => {
                for &slot in &block {
                    if aliases[slot].host_name.is_none() {
                        aliases[slot].host_name = Some(value.to_string());
                    }
                }
            }
            "user" => {
                for &slot in &block {
                    if aliases[slot].user.is_none() {
                        aliases[slot].user = Some(value.to_string());
                    }
                }
            }
            "port" => {
                let port = value.parse::<u16>().ok();
                for &slot in &block {
                    if aliases[slot].port.is_none() {
                        aliases[slot].port = port;
                    }
                }
            }
            _ => {}
        }
    }
    aliases
}

fn split_keyword(line: &str) -> (&str, &str) {
    let cut = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    let value = line[cut..]
        .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
        .trim();
    (&line[..cut], unquote(value))
}

fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(value)
        .trim()
}

fn is_wildcard(pattern: &str) -> bool {
    pattern.contains(['*', '?', '!'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote_host(target: &str) -> Host {
        Host {
            id: "host-lab".into(),
            display_name: "服务器".into(),
            ssh_target: target.into(),
            registry: None,
            extra_env: Default::default(),
            data_dir: Some(PathBuf::from("/home/u/.local/share/dsh-launcher")),
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        }
    }

    #[test]
    fn ssh_argv_carries_batch_mode_and_the_launchers_own_socket() {
        let dir = Path::new("/Users/me/Library/Application Support/dsh");
        let host = RemoteHost::of(&remote_host("zjq_aliyun"), dir).unwrap();
        let argv = ssh_argv(&host.target, &script_command("echo hi", Shell::Plain)).unwrap();

        assert!(
            argv.contains(&"BatchMode=yes".to_string()),
            "必须非交互：{argv:?}"
        );
        assert!(argv
            .windows(2)
            .any(|pair| pair == ["-S", CONTROL_SOCKET_ARG]));
        assert!(argv.contains(&"ControlMaster=auto".to_string()));
        assert!(
            argv.iter().any(|a| a.starts_with("ControlPersist=")),
            "连接复用要有存活时间：{argv:?}"
        );
        assert!(
            argv.iter().any(|a| a.starts_with("ConnectTimeout=")),
            "要有连接超时：{argv:?}"
        );
        assert!(
            !host.socket.starts_with("/Users/me/.ssh"),
            "socket 是启动器自己的，不能碰用户配置里的那个：{}",
            host.socket.display()
        );
    }

    const SOCKET_BUDGET: usize = 86;

    #[test]
    fn a_long_data_directory_still_yields_a_socket_ssh_can_bind() {
        let long = Path::new(
            "/Users/averylongusername/Library/Application Support/in.dsh-plug.dsh-launcher",
        );
        let socket = socket_path_with_home(long, "lab", Some(Path::new("/Users/fixture"))).unwrap();

        assert!(
            socket.as_os_str().len() <= SOCKET_BUDGET,
            "ssh 绑不了这么长的控制 socket（{} 字节）：{}",
            socket.as_os_str().len(),
            socket.display()
        );
        assert!(
            socket.starts_with("/Users/fixture/.dsh-launcher-ssh"),
            "换位置也不能换到用户自己的 ssh 目录里：{}",
            socket.display()
        );
    }

    #[test]
    fn an_overlong_socket_reports_a_local_path_error_without_a_short_home() {
        let long = Path::new(
            "/Users/averylongusername/Library/Application Support/in.dsh-plug.dsh-launcher",
        );
        for home in [None, Some(Path::new("")), Some(long)] {
            let error = socket_path_with_home(long, "fixture.invalid", home).unwrap_err();
            assert_eq!(error.kind, HostErrorKind::Configuration);
            assert!(error.message.contains("控制 socket"), "{error}");
            assert!(error.message.contains("86"), "{error}");
            assert!(error.message.contains("数据目录"), "{error}");
        }
    }

    #[test]
    fn the_stock_macos_data_directory_also_gets_a_bindable_socket() {
        let stock = Path::new("/Users/me/Library/Application Support/in.dsh-plug.dsh-launcher");
        let socket =
            socket_path_with_home(stock, "lab", Some(Path::new("/Users/fixture"))).unwrap();

        assert!(
            socket.as_os_str().len() <= SOCKET_BUDGET,
            "{} 字节放不下 ssh 的控制 socket：{}",
            socket.as_os_str().len(),
            socket.display()
        );
    }

    #[test]
    fn two_data_directories_never_share_one_socket() {
        let home = Some(Path::new("/Users/fixture"));
        let launcher = |name: &str| {
            let dir = PathBuf::from("/Users/averylongusername/Library/Application Support")
                .join(name)
                .join("in.dsh-plug.dsh-launcher");
            socket_path_with_home(&dir, "lab", home).unwrap()
        };
        assert_ne!(launcher("one"), launcher("two"), "两个数据目录是两条连接");
        assert_eq!(
            launcher("one"),
            launcher("one"),
            "同一份配置问两次是同一个答案"
        );
    }

    #[test]
    fn a_short_data_directory_keeps_the_socket_inside_it() {
        let dir = Path::new("/Users/me/.dsh-launcher");
        let host = RemoteHost::of(&remote_host("zjq_aliyun"), dir).unwrap();

        assert!(
            host.socket.starts_with(dir.join("ssh")),
            "能放下就放在启动器数据目录下：{}",
            host.socket.display()
        );
    }

    #[test]
    fn sshs_two_too_long_messages_become_one_readable_reason() {
        let refused = ssh_failure(
            "lab",
            "ControlPath too long ('/Users/me/deep/dir/ssh/0123456789abcdef.sock' >= 104 bytes)\r\n",
        );
        let unbound = ssh_failure(
            "lab",
            "unix_listener: path \"/Users/me/deep/dir/ssh/0123456789abcdef.sock.kz3T78nCyigS9fZR\" too long for Unix domain socket\r\n",
        );

        for error in [&refused, &unbound] {
            assert!(
                error.message.contains("控制 socket"),
                "要说是启动器自己的 socket 太长：{}",
                error.message
            );
            assert!(
                error.message.contains("86"),
                "要把真正的上限说出来：{}",
                error.message
            );
            assert!(
                !error.message.contains("确认 ssh"),
                "这不是机器的问题，别提机器：{}",
                error.message
            );
        }
    }

    #[tokio::test]
    #[ignore = "需要一台能免密登录的 ssh 主机（DSH_LAUNCHER_TEST_SSH_HOST）"]
    async fn a_real_ssh_binds_the_socket_the_launcher_derives() {
        let Ok(target) = std::env::var("DSH_LAUNCHER_TEST_SSH_HOST") else {
            eprintln!("跳过：没有设置 DSH_LAUNCHER_TEST_SSH_HOST");
            return;
        };
        let home = std::env::var("HOME").expect("这台机器上要有 HOME");
        let dir = PathBuf::from(home).join("Library/Application Support/in.dsh-plug.dsh-launcher");
        let host = RemoteHost::of(&remote_host(&target), &dir).unwrap();
        let transport = SshTransport::new();
        let transport: &dyn HostTransport = &transport;

        let out = transport
            .run(&host, RemoteCall::new("echo bound"))
            .await
            .unwrap_or_else(|e| panic!("ssh 连不上（socket {}）：{e}", host.socket.display()));

        assert!(out.stdout.contains("bound"), "{:?}", out.stdout);
        assert!(
            host.socket.as_os_str().len() <= SOCKET_BUDGET,
            "{}",
            host.socket.display()
        );
        let _ = transport.close_connection(&host).await;
        let _ = std::fs::remove_file(&host.socket);
        if let Some(parent) = host.socket.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }

    #[test]
    fn ssh_parses_the_argument_list_the_launcher_builds() {
        let dir = Path::new("/Users/me/launcher data 100%");
        let host = RemoteHost::of(&remote_host("user@fixture.invalid -p 2222"), dir).unwrap();
        let argv = ssh_argv(&host.target, &script_command("echo hi", Shell::Plain)).unwrap();

        let out = std::process::Command::new(SSH_BIN)
            .args(["-G", "-T", "-F", "/dev/null"])
            .args(&argv)
            .env(CONTROL_SOCKET_ENV, &host.socket)
            .output()
            .expect("本机要有 /usr/bin/ssh");
        assert!(
            out.status.success(),
            "ssh 不接受这套参数：{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let config = String::from_utf8_lossy(&out.stdout);
        assert!(config.contains("batchmode yes"), "{config}");
        assert!(config.lines().any(|line| line == "port 2222"), "{config}");
        assert!(config.lines().any(|line| line == "user user"), "{config}");
        assert!(
            config
                .lines()
                .any(|line| line.trim() == format!("controlpath {}", host.socket.display())),
            "ssh 解析出来的 ControlPath 要正好是启动器自己的 socket：{config}"
        );
    }

    #[test]
    fn a_config_alias_supplies_the_destination_while_the_launcher_owns_its_connection() {
        let dir = crate::test_scratch_path("ssh-config-alias");
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config");
        std::fs::write(
            &config_path,
            "Host fixture-alias\n  HostName fixture.invalid\n  User dev\n  Port 2200\n  ControlPath none\n  ControlMaster no\n  ControlPersist no\n",
        )
        .unwrap();
        let host = RemoteHost::of(&remote_host("fixture-alias"), Path::new("/launcher")).unwrap();
        let output = std::process::Command::new(SSH_BIN)
            .args(["-G", "-T", "-F"])
            .arg(config_path)
            .args(ssh_argv(&host.target, &[]).unwrap())
            .env(CONTROL_SOCKET_ENV, &host.socket)
            .output();
        std::fs::remove_dir_all(&dir).unwrap();
        let output = output.unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        let config = String::from_utf8(output.stdout).unwrap();
        for option in [
            "hostname fixture.invalid",
            "user dev",
            "port 2200",
            "controlmaster auto",
        ] {
            assert!(config.lines().any(|line| line == option), "{config}");
        }
        assert!(config
            .lines()
            .any(|line| line == format!("controlpath {}", host.socket.display())));
    }

    #[test]
    fn the_script_reaches_the_remote_shell_as_one_word() {
        let script = "printf 'a b' \"$HOME\"";
        let command = script_command(script, Shell::Login);
        assert_eq!(command[0], REMOTE_SHELL);
        assert_eq!(command[1], "-ilc");
        assert_eq!(command.len(), 3);
        assert_eq!(command[2], "'printf '\\''a b'\\'' \"$HOME\"'");

        let echoed = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf %s {}", crate::remote::quote(script)))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&echoed.stdout), script);
    }

    #[test]
    fn only_a_call_that_needs_the_environment_gets_the_login_shell() {
        assert_eq!(script_command("true", Shell::Plain)[1], "-c");
        assert_eq!(
            script_command("true", RemoteCall::new("true").shell)[1],
            "-c",
            "默认是轻的：不给登录环境"
        );
        assert_eq!(
            script_command("true", RemoteCall::new("true").with_login_shell().shell)[1],
            "-ilc",
            "要按名字找工具的那几条才起交互式登录 shell"
        );
    }

    #[test]
    fn a_forward_spec_spells_out_the_loopback_bind() {
        let loopback = PortForward {
            local_port: 3080,
            remote_host: "127.0.0.1".into(),
            remote_port: 3080,
        };
        assert_eq!(forward_spec(&loopback), "127.0.0.1:3080:127.0.0.1:3080");

        let lan = PortForward {
            local_port: 41000,
            remote_host: "192.168.1.5".into(),
            remote_port: 4000,
        };
        assert_eq!(forward_spec(&lan), "127.0.0.1:41000:192.168.1.5:4000");
    }

    #[test]
    fn ssh_connection_and_control_requests_use_the_same_launcher_socket() {
        let host = RemoteHost::of(
            &remote_host("fixture.invalid"),
            Path::new("/launcher data 100%"),
        )
        .unwrap();
        let forward = PortForward {
            local_port: 3080,
            remote_host: "127.0.0.1".into(),
            remote_port: 3080,
        };
        let command = script_command(&crate::remote::hello_script(), Shell::Plain);
        for (argv, forwarding) in [
            (ssh_argv(&host.target, &command).unwrap(), false),
            (isolated_control_argv("forward", Some(&forward)), true),
            (isolated_control_argv("cancel", Some(&forward)), true),
            (isolated_control_argv("exit", None), false),
        ] {
            let output = std::process::Command::new(SSH_BIN)
                .args(["-G", "-T", "-F", "/dev/null"])
                .args(&argv)
                .env(CONTROL_SOCKET_ENV, &host.socket)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let config = String::from_utf8(output.stdout).unwrap();
            assert!(
                config
                    .lines()
                    .any(|line| line == format!("controlpath {}", host.socket.display())),
                "{config}"
            );
            let forwards: Vec<_> = config
                .lines()
                .filter(|line| {
                    ["localforward ", "remoteforward ", "dynamicforward "]
                        .iter()
                        .any(|prefix| line.starts_with(prefix))
                })
                .collect();
            assert_eq!(forwards.len(), usize::from(forwarding), "{config}");
            if let Some(line) = forwards.first() {
                assert!(
                    line.starts_with("localforward ") && line.contains("127.0.0.1"),
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn an_explicit_port_stays_before_the_destination_and_remote_command() {
        let command = script_command("echo hi", Shell::Plain);
        for target in [
            "user@example.com -p 2222",
            "-p 2222 user@example.com",
            "user@example.com -p2222",
            "-p2222 user@example.com",
        ] {
            let argv = ssh_argv(target, &command).unwrap();
            let separator = argv.iter().position(|arg| arg == "--").unwrap();
            assert_eq!(
                &argv[separator - 2..separator + 2],
                ["-p", "2222", "--", "user@example.com"]
            );
            assert_eq!(&argv[separator + 2..], command);
        }
    }

    #[test]
    fn a_saved_target_with_extra_arguments_is_rejected_before_starting_ssh() {
        for target in [
            "fixture.invalid extra",
            "-v fixture.invalid",
            "fixture.invalid -p",
            "fixture.invalid -p 0",
            "fixture.invalid -p 65536",
            "fixture/invalid",
            "fixture.invalid\n-p 2222",
            "fixture.invalid -S none",
            "fixture.invalid -o ControlPath=none",
            "fixture.invalid -oControlMaster=no",
            "fixture.invalid -o ControlPersist=no",
        ] {
            let error = RemoteHost::of(&remote_host(target), Path::new("/launcher")).unwrap_err();
            assert_eq!(error.kind, HostErrorKind::Configuration);
            assert!(error.message.contains("SSH 目标"), "{error}");
            assert!(error.message.contains("-p 2222"), "{error}");
        }
    }

    #[test]
    fn a_legacy_multiplex_repair_cannot_discard_other_options() {
        assert!(is_multiplex_option_repair(
            "lab -p2222 -oControlPath=none -o controlmaster=no",
            "-p 2222 lab",
        ));
        assert!(!is_multiplex_option_repair("lab -v -S none", "lab"));
        assert!(!is_multiplex_option_repair("lab -S none", "lab -p 22"));
    }

    #[test]
    fn ipv6_destinations_remain_usable_in_ssh_and_in_shell_commands() {
        for (target, expected) in [
            ("dev@2001:db8::1", "dev@2001:db8::1"),
            ("dev@[2001:db8::1]", "dev@2001:db8::1"),
            ("fe80::1%en0", "fe80::1%en0"),
        ] {
            let argv = ssh_argv(target, &[]).unwrap();
            assert_eq!(argv.last().unwrap(), expected);
        }
        assert_eq!(
            shell_target("dev@[2001:db8::1] -p 2222"),
            "dev@2001:db8::1 -p 2222"
        );
    }

    #[test]
    fn two_targets_never_share_a_socket_and_the_path_stays_short() {
        let dir = Path::new("/Users/someuser/launcher");
        let a = RemoteHost::of(&remote_host("zjq_aliyun"), dir).unwrap();
        let b = RemoteHost::of(&remote_host("user@example.com -p 2222"), dir).unwrap();

        assert_ne!(a.socket, b.socket);
        assert!(
            a.socket.to_string_lossy().len() < 104,
            "{}",
            a.socket.display()
        );
        assert_eq!(a.socket.extension().unwrap(), "sock");
    }

    #[test]
    fn the_local_host_has_nothing_to_dial() {
        let err = RemoteHost::of(&Host::local(), Path::new("/tmp/launcher")).unwrap_err();
        assert!(
            err.message.contains("本机"),
            "拒绝的理由要说清是本机：{}",
            err.message
        );
    }

    #[test]
    fn ssh_failures_are_classified_into_four_readable_classes() {
        let refused = ssh_failure(
            "lab",
            "ssh: connect to host lab port 22: Connection refused\n",
        );
        assert_eq!(refused.kind, HostErrorKind::Unreachable);
        assert!(
            refused.message.contains("Connection refused"),
            "{}",
            refused.message
        );
        assert_eq!(refused.label(), "连不上");

        let denied = ssh_failure("lab", "user@lab: Permission denied (publickey).\n");
        assert_eq!(denied.kind, HostErrorKind::Auth);
        assert!(
            denied.message.contains("ssh lab") && denied.message.contains("终端"),
            "认证失败要指向「先在终端里连一次」：{}",
            denied.message
        );

        let unknown_key = ssh_failure("lab", "Host key verification failed.\n");
        assert_eq!(unknown_key.kind, HostErrorKind::Auth);
        assert!(
            unknown_key.message.contains("终端") && unknown_key.message.contains("主机密钥"),
            "未知主机密钥也要指向终端：{}",
            unknown_key.message
        );

        let slow = ssh_failure(
            "lab",
            "ssh: connect to host lab port 22: Operation timed out\n",
        );
        assert_eq!(slow.kind, HostErrorKind::Timeout);
        assert_eq!(slow.label(), "超时");

        let dropped = ssh_failure("lab", "Connection closed by 198.18.0.65 port 22\n");
        assert_eq!(dropped.kind, HostErrorKind::Unreachable);
        assert!(
            dropped.message.contains("Connection closed"),
            "{}",
            dropped.message
        );

        let failed = HostError::remote_command("远端命令失败（退出码 1）：npm ERR! missing pnpm");
        assert_eq!(failed.kind, HostErrorKind::RemoteCommand);
        assert!(failed.message.contains("npm ERR! missing pnpm"));
        assert_eq!(
            format!("{failed}"),
            "远端命令失败：远端命令失败（退出码 1）：npm ERR! missing pnpm"
        );
    }

    #[test]
    fn a_silent_ssh_failure_names_both_possibilities_instead_of_the_machine_being_off() {
        let silent = ssh_failure("lab", "");
        assert_eq!(silent.kind, HostErrorKind::Unreachable);
        assert!(
            !silent.message.contains("这台机器开着"),
            "启动器不知道那台机器是关着的，别让它这么说：{}",
            silent.message
        );
        assert!(
            silent.message.contains("启动器自己那条连接"),
            "要说出启动器自己切断连接这个可能：{}",
            silent.message
        );
        assert!(
            silent.message.contains("重试"),
            "要给一个能离开这句话的动作：{}",
            silent.message
        );
        assert!(silent.message.contains("ssh lab"), "{}", silent.message);

        let refused = ssh_failure(
            "lab",
            "ssh: connect to host lab port 22: Connection refused\n",
        );
        assert!(
            refused.message.contains("确认 ssh lab") && refused.message.contains("机器开着"),
            "{}",
            refused.message
        );
    }

    #[test]
    fn the_stderr_tail_drops_the_login_shells_own_chatter() {
        let stderr = "bash: no job control in this shell\n\
                      bash: cannot set terminal process group (-1): Inappropriate ioctl for device\n\
                      sh: line 3: pnpm: command not found\n";
        let err = ssh_failure("lab", stderr);
        assert!(
            err.message.contains("pnpm: command not found"),
            "{}",
            err.message
        );
        assert!(!err.message.contains("no job control"), "{}", err.message);
    }

    #[test]
    fn ssh_config_aliases_skip_wildcards_and_carry_the_target() {
        let text = "\
# the machine I care about
Host lab
    HostName 10.0.0.7
    User deploy
    Port 2222
    IdentityFile ~/.ssh/id_lab

Host *
    ServerAliveInterval 30

Host web db
    User=root

Host *.internal
    Port 22

Host after-wildcards
    HostName example.com

Match host lab
    Port 2200
";
        let aliases = parse_ssh_config(text);

        assert_eq!(
            aliases.iter().map(|a| a.alias.as_str()).collect::<Vec<_>>(),
            vec!["lab", "web", "db", "after-wildcards"],
            "通配的块不是别名；Match 块的关键字也不属于任何别名"
        );
        assert_eq!(aliases[0].host_name.as_deref(), Some("10.0.0.7"));
        assert_eq!(aliases[0].user.as_deref(), Some("deploy"));
        assert_eq!(aliases[0].port, Some(2222));
        assert_eq!(
            aliases[1].user.as_deref(),
            Some("root"),
            "Host web db 一行两个别名"
        );
        assert_eq!(aliases[2].user.as_deref(), Some("root"));
        assert_eq!(aliases[3].host_name.as_deref(), Some("example.com"));
        assert_eq!(aliases[3].port, None, "Match 块里的 Port 不属于它");
    }

    #[test]
    fn a_missing_ssh_config_is_no_aliases_not_an_error() {
        let path = crate::test_scratch_path("missing-ssh-config");
        assert!(ssh_aliases_at(&path).unwrap().is_empty());
    }

    #[test]
    fn an_unreadable_ssh_config_returns_the_read_failure() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let error = ssh_aliases_at(dir).unwrap_err();
        assert!(error.contains("读取 SSH 配置"), "{error}");
        assert!(error.contains(dir.to_str().unwrap()), "{error}");
    }
}
