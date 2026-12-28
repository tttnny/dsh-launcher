use crate::applog::redact_urls;
use crate::config::{
    paths_equal, resolve_host, Config, DshInstance, DshVersion, Host, HostStatus,
    InstanceState as S, InstanceStatus, LOCAL_HOST_ID,
};
pub use crate::launch::instance_env as build_env;
use crate::launch::{version_bin, version_bin_ready, LaunchAddressArgs};
use crate::profile::{self, profile_dir};
use crate::remote::{self, StopOutcome};
use crate::ssh::{HostError, HostErrorKind, RemoteHost};
use crate::{bail, ensure, err, err2, pstr, ser, AppState};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use tokio::time::{sleep, timeout};
pub const STATUS_EVENT: &str = "instance://status";
const NOT_RUNNING: &str = "实例未在运行或尚未就绪";
const ADDRESS_UNKNOWN: &str = "实例在那台机器上运行，但启动器不知道它的地址（DSH 自己重启后启动 token 没能找回来）。点「重试」再找一次；还找不到就从启动器重启这个实例。";
const PLUGIN_RUN_CHANGED: &str = "处理插件请求的实例已更换或地址已更新，请刷新插件页后重试。";
type Res<T> = Result<T, String>;
type RMap = HashMap<String, RunningInstance>;
type RecMap = serde_json::Map<String, serde_json::Value>;
type StopRes<T> = Result<T, (bool, String)>;
type Listener = (i32, SocketAddr);
type PortOwner = (i32, String, String, Option<u64>);
static REMOTE_RECORD_LOCK: Mutex<()> = Mutex::const_new(());
static REMOTE_SCAN_LOCK: Mutex<()> = Mutex::const_new(());
static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"dsh web: (https?://[^\s]+)").unwrap());
fn s_dur(n: u64) -> Duration {
    Duration::from_secs(n)
}
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn is_local(id: &str) -> bool {
    id.trim().is_empty() || id == LOCAL_HOST_ID
}
fn proc_start(pid: i32) -> Option<u64> {
    local_proc_info(pid).map(|(_, t)| t)
}
fn prof_hint(i: &DshInstance) -> Option<String> {
    i.last_profile.clone().or_else(|| i.default_profile.clone())
}
fn inst_prof(i: &DshInstance, st: Option<String>) -> String {
    st.or_else(|| prof_hint(i)).unwrap_or_else(|| "web".into())
}
fn st_of(
    id: &str,
    state: S,
    url: Option<String>,
    remote_url: Option<String>,
    profile: Option<String>,
    exit_code: Option<i32>,
) -> InstanceStatus {
    InstanceStatus {
        id: id.into(),
        state,
        url,
        remote_url,
        profile,
        exit_code,
    }
}
fn browser_addr(a: SocketAddr) -> SocketAddr {
    let ip = match a.ip() {
        IpAddr::V4(v) if v.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(v) if v.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    SocketAddr::new(ip, a.port())
}
fn serves((_, l): Listener, a: SocketAddr) -> bool {
    l.port() == a.port()
        && (l.ip() == a.ip() || (l.is_ipv4() == a.is_ipv4() && l.ip().is_unspecified()))
}
fn dedup_pids(it: impl Iterator<Item = Listener>) -> Vec<i32> {
    let mut out = Vec::new();
    for (p, _) in it {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}
fn pids_on(ls: &[Listener], a: SocketAddr) -> Vec<i32> {
    dedup_pids(ls.iter().copied().filter(|&l| serves(l, a)))
}
fn owns_pid((root, t0): (i32, u64), mut pid: i32) -> bool {
    let mut last = u64::MAX;
    while pid > 1 {
        let Some((par, st)) = local_proc_info(pid) else {
            return false;
        };
        if st > last || st < t0 || (pid != root && par == pid) {
            return false;
        }
        if pid == root {
            return st == t0;
        }
        (pid, last) = (par, st);
    }
    false
}
fn looks_like_dsh(cmd: &str, args: &str) -> bool {
    cmd.to_ascii_lowercase().contains("dsh") || args.to_ascii_lowercase().contains("dsh")
}
pub(crate) fn url_in(line: &str) -> Option<String> {
    URL_RE.captures(line).map(|c| c[1].into())
}
pub(crate) fn port_of_url(url: &str) -> Option<u16> {
    reqwest::Url::parse(url.trim()).ok()?.port()
}
fn token_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url.trim())
        .ok()?
        .query_pairs()
        .find(|(k, _)| k == "token")
        .map(|(_, v)| v.into_owned())
}
pub(crate) fn remote_instance_log_path(dir: &Path, id: &str) -> String {
    pstr(&dir.join("logs").join(format!("{id}.log")))
}
pub(crate) fn manageable_url(e: &RunningEntry) -> Option<&str> {
    e.remote_url
        .as_deref()
        .or(e.url.as_deref())
        .filter(|u| token_of(u).is_some_and(|t| !t.is_empty()))
}
#[derive(Default)]
pub(crate) struct Lifecycle {
    gate: Mutex<()>,
    observations: std::sync::Mutex<HashMap<String, Weak<()>>>,
    local_adoptions: std::sync::Mutex<HashMap<String, u64>>,
    shutdown_started: AtomicBool,
    shutdown_finished: AtomicBool,
}
pub(crate) async fn lock_lifecycle(s: &AppState) -> Res<tokio::sync::MutexGuard<'_, ()>> {
    let g = s.lifecycle.gate.lock().await;
    ensure!(
        !s.lifecycle.shutdown_started.load(Ordering::Acquire),
        "启动器正在退出"
    );
    Ok(g)
}
impl Lifecycle {
    fn observe(&self, id: &str) -> Arc<()> {
        let mut m = self.observations.lock().unwrap();
        m.retain(|_, w| w.strong_count() > 0);
        let t = Arc::new(());
        m.insert(id.into(), Arc::downgrade(&t));
        t
    }
    fn still_observing(&self, id: &str, exp: &Arc<()>) -> bool {
        self.observations
            .lock()
            .unwrap()
            .get(id)
            .and_then(Weak::upgrade)
            .is_some_and(|c| Arc::ptr_eq(&c, exp))
    }
    fn invalidate(&self, id: &str) {
        self.observations.lock().unwrap().remove(id);
    }
    pub(crate) fn begin_shutdown(&self) -> bool {
        !self.shutdown_started.swap(true, Ordering::AcqRel)
    }
    pub(crate) fn shutdown_finished(&self) -> bool {
        self.shutdown_finished.load(Ordering::Acquire)
    }
}
#[derive(Default)]
pub struct RunningInstance {
    pub home_id: String,
    pub(crate) local_pid: Option<i32>,
    pub(crate) local_started_at: Option<u64>,
    pub(crate) fixed_port: Option<u16>,
    pub access_host: Option<String>,
    pub kill: Arc<Notify>,
    pub profile: String,
    pub url: Option<String>,
    pub adopted: Option<i32>,
    pub remote: Option<RemoteRun>,
}
impl RunningInstance {
    fn new(home_id: &str, profile: &str, fixed_port: Option<u16>) -> Self {
        Self {
            home_id: home_id.into(),
            profile: profile.into(),
            fixed_port,
            ..Default::default()
        }
    }
}
#[derive(Clone, Debug)]
pub struct RemoteRun {
    pub host_id: String,
    pub host: RemoteHost,
    pub remote_url: Option<String>,
    pub access_host: Option<String>,
    pub public_url: Option<String>,
    pub explicit_port: Option<u16>,
    pub pid: i32,
    pub started_at: Option<u64>,
    pub data_dir: PathBuf,
    pub log_path: String,
}
impl RemoteRun {
    fn same(&self, o: &Self) -> bool {
        self.host == o.host && self.pid == o.pid && self.started_at == o.started_at
    }
    fn of(
        host: &Host,
        rh: RemoteHost,
        dd: PathBuf,
        id: &str,
        pid: i32,
        started_at: Option<u64>,
    ) -> Self {
        let log_path = remote_instance_log_path(&dd, id);
        Self {
            host_id: host.id.clone(),
            host: rh,
            remote_url: None,
            access_host: None,
            public_url: None,
            explicit_port: None,
            pid,
            started_at,
            data_dir: dd,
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
    #[serde(default)]
    pub access_host: Option<String>,
    #[serde(default)]
    pub public_url: Option<String>,
    #[serde(default)]
    pub explicit_port: Option<u16>,
    pub profile: String,
    pub pid: i32,
    #[serde(default)]
    pub started_at: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteStop {
    Stopped,
    NotSignalled(String),
    Reused(String),
    StillRunning(String),
    Unreachable(String),
}
pub struct RunningEntry {
    pub id: String,
    pub url: Option<String>,
    pub remote_url: Option<String>,
    pub adopted: bool,
    identity: Arc<Notify>,
}
enum Verdict {
    Running(i32, Option<u64>, Option<String>, String),
    Stopped,
    Occupied(Option<i32>, String),
    Owned(String),
    Unreachable(String),
}
#[derive(Clone, Copy)]
struct Ctx<'a, R: Runtime>(&'a AppHandle<R>, &'a AppState);
async fn resolve_web_url(raw: &str) -> Option<(reqwest::Url, Vec<SocketAddr>)> {
    let mut u = reqwest::Url::parse(raw.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let (port, host) = (u.port_or_known_default()?, u.host_str()?);
    let addrs = if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        let a = browser_addr(SocketAddr::new(ip, port));
        if ip.is_unspecified() {
            u.set_ip_host(a.ip()).ok()?;
        }
        vec![a]
    } else {
        timeout(s_dur(1), tokio::net::lookup_host((host, port)))
            .await
            .ok()?
            .ok()?
            .collect()
    };
    Some((u, addrs))
}
fn verified_addrs(
    u: &reqwest::Url,
    addrs: &[SocketAddr],
    ls: &[Listener],
    owns: impl Fn(i32) -> bool,
) -> Option<Vec<SocketAddr>> {
    let (lh, mut ok) = (u.domain() == Some("localhost"), Vec::new());
    for &a in addrs {
        if lh && !a.ip().is_loopback() {
            return None;
        }
        let pids = pids_on(ls, a);
        if lh && pids.is_empty() {
            continue;
        }
        if pids.is_empty() || pids.into_iter().any(|p| !owns(p)) {
            return None;
        }
        ok.push(a);
    }
    (!ok.is_empty()).then_some(ok)
}
async fn run_short(bin: &str, args: &[&str]) -> Option<String> {
    let o = timeout(
        s_dur(1),
        Command::new(bin).args(args).kill_on_drop(true).output(),
    )
    .await
    .ok()?
    .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}
#[cfg(target_os = "macos")]
fn macos_local_listeners(port: u16) -> Option<Vec<Listener>> {
    const PROX_FDTYPE_SOCKET: u32 = 2;
    const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
    const SOCKINFO_TCP: i32 = 2;
    const TSI_S_LISTEN: i32 = 1;
    const INI_IPV4: u8 = 0x1;
    const INI_IPV6: u8 = 0x2;
    const SOCKET_FDINFO_LEN: usize = 792;
    #[repr(align(8))]
    struct SockBuf([u8; SOCKET_FDINFO_LEN]);
    let i32_at = |b: &[u8; SOCKET_FDINFO_LEN], o: usize| {
        i32::from_ne_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
    };
    let bytes = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if bytes <= 0 {
        return None;
    }
    let cap = (bytes as usize / std::mem::size_of::<libc::pid_t>()) + 64;
    let mut pids = vec![0i32; cap];
    let n = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if n <= 0 {
        return None;
    }
    let count = (n as usize).min(pids.len());
    let fd_sz = std::mem::size_of::<libc::proc_fdinfo>();
    let sock_sz = SOCKET_FDINFO_LEN as libc::c_int;
    let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(64);
    let mut out = Vec::new();
    for &pid in &pids[..count] {
        if pid <= 0 {
            continue;
        }
        let need =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if need <= 0 {
            continue;
        }
        let n_fds = (need as usize / fd_sz) + 8;
        fds.resize(
            n_fds,
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0,
            },
        );
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (fds.len() * fd_sz) as libc::c_int,
            )
        };
        if got <= 0 {
            continue;
        }
        for fd in &fds[..(got as usize / fd_sz)] {
            if fd.proc_fdtype != PROX_FDTYPE_SOCKET {
                continue;
            }
            let mut sb = SockBuf([0u8; SOCKET_FDINFO_LEN]);
            let r = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    sb.0.as_mut_ptr().cast(),
                    sock_sz,
                )
            };
            if r != sock_sz {
                continue;
            }
            if i32_at(&sb.0, 256) != SOCKINFO_TCP || i32_at(&sb.0, 344) != TSI_S_LISTEN {
                continue;
            }
            let lport = u16::from_be(i32_at(&sb.0, 268) as u16);
            if lport != port {
                continue;
            }
            let vflag = sb.0[288];
            let ip = if (vflag & INI_IPV4) != 0 {
                IpAddr::V4(Ipv4Addr::new(sb.0[324], sb.0[325], sb.0[326], sb.0[327]))
            } else if (vflag & INI_IPV6) != 0 {
                let mut raw = [0u8; 16];
                raw.copy_from_slice(&sb.0[312..328]);
                IpAddr::V6(Ipv6Addr::from(raw))
            } else {
                continue;
            };
            out.push((pid, SocketAddr::new(ip, lport)));
        }
    }
    Some(out)
}
async fn local_listeners(port: u16) -> Option<Vec<Listener>> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(Some(ls)) = tokio::task::spawn_blocking(move || macos_local_listeners(port)).await
        {
            if !ls.is_empty() {
                return Some(ls);
            }
            let mine_only = TcpListener::bind(("127.0.0.1", port)).is_ok()
                && TcpListener::bind(("::1", port)).is_ok();
            if mine_only {
                return Some(ls);
            }
        }
    }
    let text = run_short(
        "lsof",
        &[
            "-nP",
            &format!("-iTCP:{port}"),
            "-sTCP:LISTEN",
            "-Fptn",
            "-a",
        ],
    )
    .await?;
    let (mut out, mut pid, mut kind) = (Vec::new(), None, "");
    for l in text.lines() {
        match l.as_bytes().first().copied() {
            Some(b'p') => pid = l[1..].parse::<i32>().ok().filter(|p| *p > 0),
            Some(b'f') => kind = "",
            Some(b't') => kind = &l[1..],
            Some(b'n') => {
                let v = &l[1..];
                let addr = v.parse::<SocketAddr>().ok().or_else(|| {
                    let p = v.strip_prefix("*:")?.parse().ok()?;
                    let ip: IpAddr = match kind {
                        "IPv4" => Ipv4Addr::UNSPECIFIED.into(),
                        "IPv6" => Ipv6Addr::UNSPECIFIED.into(),
                        _ => return None,
                    };
                    Some(SocketAddr::new(ip, p))
                });
                if let (Some(pid), Some(a)) = (pid, addr) {
                    out.push((pid, a));
                }
            }
            _ => {}
        }
    }
    Some(out)
}
#[cfg(target_os = "macos")]
fn macos_proc_comm_args(pid: i32) -> Option<(String, String)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut sz: libc::size_t = 0;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut sz,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || sz < 4
    {
        return None;
    }
    let mut buf = vec![0u8; sz];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut sz,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || sz < 4
    {
        return None;
    }
    buf.truncate(sz);
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let mut i = 4;
    let exec_end = buf[i..].iter().position(|&b| b == 0).map(|p| i + p)?;
    let exec_path = String::from_utf8_lossy(&buf[i..exec_end]).into_owned();
    let comm = Path::new(&exec_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or(exec_path);
    i = exec_end;
    while i < buf.len() && buf[i] == 0 {
        i += 1;
    }
    let mut args = Vec::with_capacity(argc.min(64));
    for _ in 0..argc {
        if i >= buf.len() {
            break;
        }
        let end = buf[i..]
            .iter()
            .position(|&b| b == 0)
            .map_or(buf.len(), |p| i + p);
        args.push(String::from_utf8_lossy(&buf[i..end]).into_owned());
        i = (end + 1).min(buf.len());
    }
    Some((comm, args.join(" ")))
}
async fn local_port_owner(pid: i32) -> PortOwner {
    let st = proc_start(pid);
    #[cfg(target_os = "macos")]
    if let Some((comm, args)) = macos_proc_comm_args(pid) {
        return (pid, comm, args, st.filter(|t| proc_start(pid) == Some(*t)));
    }
    let p = pid.to_string();
    let p = p.as_str();
    let (comm, args) = tokio::join!(
        async move {
            run_short("ps", &["-p", p, "-o", "comm="])
                .await
                .map_or_else(String::new, |s| s.trim().into())
        },
        async move {
            run_short("ps", &["-p", p, "-o", "args="])
                .await
                .map_or_else(String::new, |s| s.trim().into())
        }
    );
    (pid, comm, args, st.filter(|t| proc_start(pid) == Some(*t)))
}
async fn probe_local_owner(
    port: u16,
    addr: Option<SocketAddr>,
    conflict: bool,
) -> Option<PortOwner> {
    let pids = dedup_pids(
        local_listeners(port)
            .await?
            .into_iter()
            .filter(|&l| match addr {
                Some(a) if conflict => {
                    serves(l, a) || (a.ip().is_unspecified() && a.is_ipv4() == l.1.is_ipv4())
                }
                Some(a) => serves(l, a),
                None => true,
            }),
    );
    let pid = match pids.as_slice() {
        [p] => *p,
        [p, ..] if addr.is_none() => *p,
        _ => return None,
    };
    Some(local_port_owner(pid).await)
}
fn pid_alive(pid: i32) -> bool {
    unsafe {
        libc::kill(pid, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
}
#[cfg(target_os = "macos")]
fn local_proc_info(pid: i32) -> Option<(i32, u64)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let sz = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), sz) }
        != sz
    {
        return None;
    }
    let i = unsafe { info.assume_init() };
    Some((
        i.pbi_ppid as i32,
        i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec,
    ))
}
#[cfg(target_os = "linux")]
fn local_proc_info(pid: i32) -> Option<(i32, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut f = stat.rsplit_once(')')?.1.split_whitespace();
    Some((f.nth(1)?.parse().ok()?, f.nth(17)?.parse().ok()?))
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn local_proc_info(_: i32) -> Option<(i32, u64)> {
    None
}
fn local_gone(pid: i32, st: u64) -> bool {
    !pid_alive(pid) || proc_start(pid).is_some_and(|t| t != st)
}
fn signal_local_adoption(s: &AppState, id: &str, pid: i32) -> Res<Option<u64>> {
    ensure!(pid > 0, "本机运行记录没有有效的进程编号");
    if !pid_alive(pid) {
        return Ok(None);
    }
    match (
        s.lifecycle.local_adoptions.lock().unwrap().get(id).copied(),
        proc_start(pid),
    ) {
        (Some(exp), Some(act)) if exp == act => {
            if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
                return Ok(Some(exp));
            }
            let e = std::io::Error::last_os_error();
            ensure!(
                e.raw_os_error() == Some(libc::ESRCH),
                "停止本机进程（pid {pid}）失败：{e}"
            );
            Ok(None)
        }
        (Some(_), Some(_)) => Ok(None),
        _ => bail!("无法核对本机进程（pid {pid}）的启动时间"),
    }
}
async fn poll_until<F: FnMut() -> Fut, Fut: std::future::Future<Output = bool>>(
    n: usize,
    step: Duration,
    mut f: F,
) -> bool {
    let deadline = Instant::now() + step * (n as u32);
    let mut wait = Duration::from_millis(5).min(step);
    loop {
        if f().await {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        sleep(wait.min(deadline - now)).await;
        wait = (wait * 2).min(step);
    }
}
fn local_occupied_msg(addr: SocketAddr, owner: Option<&PortOwner>) -> String {
    let d = owner.map_or_else(String::new, |o| {
        format!(
            "（pid {}，{}）",
            o.0,
            if o.1.is_empty() { "未知进程" } else { &o.1 }
        )
    });
    format!("本机端口 {addr} 已被占用{d}，请先释放该端口或修改实例端口")
}
type RunningCacheEntry = (u64, Option<std::time::SystemTime>, RecMap);
static LOCAL_RUNNING_CACHE: LazyLock<std::sync::Mutex<HashMap<PathBuf, RunningCacheEntry>>> =
    LazyLock::new(Default::default);
fn read_local_running(dir: &Path) -> RecMap {
    let p = dir.join("running.json");
    let Ok(meta) = fs::metadata(&p) else {
        LOCAL_RUNNING_CACHE.lock().unwrap().remove(dir);
        return RecMap::new();
    };
    let (len, mtime) = (meta.len(), meta.modified().ok());
    if let Some((clen, cmtime, map)) = LOCAL_RUNNING_CACHE.lock().unwrap().get(dir) {
        if *clen == len && *cmtime == mtime {
            return map.clone();
        }
    }
    let map = fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    LOCAL_RUNNING_CACHE
        .lock()
        .unwrap()
        .insert(dir.to_path_buf(), (len, mtime, map.clone()));
    map
}
fn edit_local_running(dir: &Path, f: impl FnOnce(&mut RecMap) -> bool) {
    let mut m = read_local_running(dir);
    if !f(&mut m) {
        return;
    }
    let (p, tmp) = (dir.join("running.json"), dir.join("running.json.tmp"));
    if let Ok(raw) = serde_json::to_string_pretty(&serde_json::Value::Object(m.clone())) {
        if fs::write(&tmp, raw).is_ok() && fs::rename(&tmp, &p).is_ok() {
            if let Ok(meta) = fs::metadata(&p) {
                LOCAL_RUNNING_CACHE
                    .lock()
                    .unwrap()
                    .insert(dir.to_path_buf(), (meta.len(), meta.modified().ok(), m));
            } else {
                LOCAL_RUNNING_CACHE.lock().unwrap().remove(dir);
            }
        }
    }
}
fn recall(dir: &Path, id: &str, key: &str) -> Option<String> {
    read_local_running(dir)
        .get(id)?
        .get(key)?
        .as_str()
        .map(str::to_string)
}
fn remember_url(dir: &Path, id: &str, url: &str, prof: &str) {
    edit_local_running(dir, |m| {
        m.insert(id.into(), serde_json::json!({"url": url, "profile": prof}));
        true
    });
}
fn forget_url(dir: &Path, id: &str) {
    edit_local_running(dir, |m| m.remove(id).is_some());
}
pub(crate) fn local_profile_is_web(home: &Path, prof: &str) -> bool {
    let Some(dir) = profile_dir(home, prof).ok() else {
        return prof == "web";
    };
    match fs::read_to_string(dir.join("package.json")) {
        Ok(raw) => is_web_manifest(prof, Some(&raw)),
        Err(e) if e.kind() == ErrorKind::NotFound => is_web_manifest(prof, None),
        Err(_) => prof == "web",
    }
}
pub(crate) fn remote_pkg_is_web(bytes: Option<&[u8]>) -> bool {
    is_web_manifest("web", bytes.map(String::from_utf8_lossy).as_deref())
}
fn plan_bind_ip(plan: &crate::launch_address::AddressPlan) -> Option<IpAddr> {
    plan.bind_host.as_deref()?.parse::<IpAddr>().ok()
}
fn port_free_on(ip: IpAddr, port: u16) -> bool {
    TcpListener::bind(SocketAddr::new(ip, port)).is_ok()
}
fn build_launch_args(
    plan: &crate::launch_address::AddressPlan,
    supports_host: bool,
    supports_pub: bool,
    supports_trust: bool,
) -> LaunchAddressArgs {
    LaunchAddressArgs {
        bind_host: if supports_host {
            plan.bind_host.clone()
        } else {
            None
        },
        public_url: if supports_pub {
            plan.public_url.clone()
        } else {
            None
        },
        trusted_hosts: if supports_trust {
            plan.trusted_hosts.clone()
        } else {
            Vec::new()
        },
        patch_file: None,
    }
}
fn is_web_manifest(prof: &str, doc: Option<&str>) -> bool {
    doc.map_or(prof == "web", |raw| {
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|d| d.pointer("/dsh/profile/bundles")?.as_array().cloned())
            .is_some_and(|a| {
                a.iter()
                    .any(|b| b.as_str() == Some("@deepseek-ai/dsh-web-app"))
            })
    })
}
fn local_web_port(home: Option<&Path>, prof: &str, fixed: Option<u16>) -> Res<Option<u16>> {
    let web = match home {
        Some(h) => match fs::read_to_string(profile_dir(h, prof)?.join("package.json")) {
            Ok(raw) => is_web_manifest(prof, Some(&raw)),
            Err(e) if e.kind() == ErrorKind::NotFound => is_web_manifest(prof, None),
            Err(e) => bail!("无法读取 Profile {prof} 的清单：{e}"),
        },
        None => is_web_manifest(prof, None),
    };
    Ok(web.then(|| fixed.unwrap_or(0)))
}
fn local_web_addr(
    home: Option<&Path>,
    prof: &str,
    port: u16,
    override_ip: Option<IpAddr>,
) -> Res<SocketAddr> {
    if let Some(ip) = override_ip {
        return Ok(SocketAddr::new(ip, port));
    }
    let ip = match home {
        Some(h) => profile::web_listen_ip(h, prof)
            .map_err(|e| format!("无法确认端口状态（端口 {port}）：{e}"))?,
        None => IpAddr::from([127, 0, 0, 1]),
    };
    Ok(SocketAddr::new(ip, port))
}
fn local_stop_port(s: &AppState, i: &DshInstance) -> Option<u16> {
    i.port.or_else(|| {
        recall(&s.data_dir, &i.id, "url")
            .as_deref()
            .and_then(port_of_url)
    })
}
fn local_instance_owns_pid(e: &RunningInstance, pid: i32) -> bool {
    if e.remote.is_some() {
        return false;
    }
    match (e.local_pid, e.local_started_at) {
        (Some(root), Some(t0)) => owns_pid((root, t0), pid),
        (Some(root), None) => root == pid,
        _ => false,
    }
}
fn local_pid_owned_elsewhere(run: &RMap, id: &str, pid: i32) -> bool {
    run.iter()
        .any(|(o, e)| o != id && local_instance_owns_pid(e, pid))
}
async fn confirm_local_stopped(s: &AppState, id: &str, port: u16) -> Res<()> {
    let msg = format!("无法确认本机端口 {port} 上的实例已停止，请先核对端口占用");
    if let Some(ls) = local_listeners(port).await {
        let pids = dedup_pids(ls.into_iter());
        if !pids.is_empty() {
            let run = s.run().await;
            let other_pids: Vec<i32> = pids
                .into_iter()
                .filter(|&pid| !local_pid_owned_elsewhere(&run, id, pid))
                .collect();
            drop(run);
            for pid in other_pids {
                let o = local_port_owner(pid).await;
                ensure!(
                    !(looks_like_dsh(&o.1, &o.2) || (o.1.is_empty() && o.2.is_empty())),
                    "{msg}"
                );
            }
            return Ok(());
        }
    }
    ensure!(TcpListener::bind(("127.0.0.1", port)).is_ok(), "{msg}");
    Ok(())
}
fn open_local_log(dir: &Path, id: &str) -> Res<File> {
    let d = dir.join("logs");
    fs::create_dir_all(&d).map_err(err("创建实例日志失败"))?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(d.join(format!("{id}.log")))
        .map_err(err("创建实例日志失败"))
}
async fn log_line(log: &Mutex<File>, line: &str) {
    let mut f = log.lock().await;
    let _ = (writeln!(f, "{}", redact_urls(line)), f.flush());
}
fn current_instance(s: &AppState, id: &str) -> Res<Option<(DshInstance, Host)>> {
    let c = s.cfg();
    let Some(i) = c.instances.iter().find(|i| i.id == id) else {
        return Ok(None);
    };
    Ok(Some((
        i.clone(),
        resolve_host(&c, Some(&i.host_id))?.clone(),
    )))
}
fn remote_parts(h: &Host, dir: &Path) -> Res<(RemoteHost, PathBuf)> {
    ensure!(
        !h.builtin,
        "「{}」是本机，它上面没有远端进程",
        h.display_name
    );
    Ok((
        RemoteHost::of(h, dir).map_err(|e| e.message)?,
        h.data_dir(dir)?,
    ))
}
fn rec_matches(rec: &serde_json::Value, run: &RemoteRun) -> bool {
    rec["pid"].as_i64() == Some(i64::from(run.pid)) && rec["started_at"].as_u64() == run.started_at
}
fn rec_json(
    prof: &str,
    pid: i32,
    started_at: Option<u64>,
    url: Option<&str>,
    run: Option<&RemoteRun>,
) -> serde_json::Value {
    let (ah, pu, ep) = run.map_or((None, None, None), |r| {
        (r.access_host.clone(), r.public_url.clone(), r.explicit_port)
    });
    serde_json::json!({"url": url, "token": url.and_then(token_of), "profile": prof, "pid": pid, "started_at": started_at, "access_host": ah, "public_url": pu, "explicit_port": ep})
}
fn recall_rec(recs: &RecMap, id: &str) -> Res<Option<RemoteRunRecord>> {
    recs.get(id)
        .map(|v| {
            let r: RemoteRunRecord = serde_json::from_value(v.clone())
                .map_err(|_| format!("实例 {id} 的远端运行记录无法读取"))?;
            ensure!(r.pid > 0, "实例 {id} 的远端运行记录没有有效的进程编号");
            Ok(r)
        })
        .transpose()
}
fn rec_owner(recs: &RecMap, id: &str, pid: i32, st: Option<u64>) -> Option<String> {
    recs.iter().find_map(|(k, r)| {
        if k == id || r["pid"].as_i64() != Some(i64::from(pid)) {
            return None;
        }
        match (r["started_at"].as_u64(), st) {
            (Some(a), Some(b)) if a != b => None,
            _ => Some(format!("远端进程由另一个实例「{k}」管理，请先核对实例端口")),
        }
    })
}
fn remote_owned_elsewhere(run_map: &RMap, id: &str, run: &RemoteRun) -> bool {
    run_map.iter().any(|(k, e)| {
        k != id
            && e.remote.as_ref().is_some_and(|o| {
                o.host.target == run.host.target
                    && o.pid == run.pid
                    && !matches!((o.started_at, run.started_at), (Some(a), Some(b)) if a != b)
            })
    })
}
async fn remote_matches(s: &AppState, id: &str, exp: &RemoteRun) -> bool {
    s.run()
        .await
        .get(id)
        .and_then(|e| e.remote.as_ref())
        .is_some_and(|r| r.same(exp))
}
fn same_remote_binding(s: &AppState, b: &DshInstance, h: &Host) -> bool {
    current_instance(s, &b.id)
        .ok()
        .flatten()
        .is_some_and(|(i, ch)| {
            (
                &i.host_id,
                &i.home_id,
                &i.version_id,
                i.port,
                &i.last_profile,
                &i.default_profile,
            ) == (
                &b.host_id,
                &b.home_id,
                &b.version_id,
                b.port,
                &b.last_profile,
                &b.default_profile,
            ) && remote_parts(h, &s.data_dir).ok() == remote_parts(&ch, &s.data_dir).ok()
        })
}
async fn read_recs(s: &AppState, h: &RemoteHost, dir: &Path) -> Res<(Option<Vec<u8>>, RecMap)> {
    let p = pstr(&dir.join("running.json"));
    let b = s
        .rem(h)
        .read_file_optional(&p)
        .await
        .map_err(|e| format!("读取那台机器上的运行记录失败（{p}）：{e}"))?;
    let m = match b.as_deref() {
        None => RecMap::new(),
        Some(x) if x.iter().all(u8::is_ascii_whitespace) => RecMap::new(),
        Some(x) => serde_json::from_slice(x)
            .map_err(|_| format!("那台机器上的运行记录不是有效的 JSON 对象（{p}）"))?,
    };
    Ok((b, m))
}
async fn mutate_recs(
    s: &AppState,
    run: &RemoteRun,
    guard: Option<&str>,
    f: impl Fn(&mut RecMap) -> bool,
) -> Res<()> {
    let _g = REMOTE_RECORD_LOCK.lock().await;
    let p = pstr(&run.data_dir.join("running.json"));
    for _ in 0..4 {
        let (prev, mut map) = read_recs(s, &run.host, &run.data_dir).await?;
        if let Some(id) = guard {
            if !remote_matches(s, id, run).await {
                return Ok(());
            }
        }
        if !f(&mut map) {
            return Ok(());
        }
        let raw = serde_json::to_vec_pretty(&map).map_err(err("序列化运行记录失败"))?;
        let ok = s
            .tr()
            .replace_file_if_unchanged(&run.host, &p, prev.as_deref(), raw)
            .await
            .map_err(|e| format!("写入那台机器上的运行记录失败（{p}）：{e}"))?;
        if ok {
            return Ok(());
        }
    }
    bail!("那台机器上的运行记录持续被其他启动器修改（{p}），请重试")
}
async fn warn_mutate_recs(
    s: &AppState,
    run: &RemoteRun,
    guard: Option<&str>,
    msg: &str,
    f: impl Fn(&mut RecMap) -> bool,
) {
    crate::warn(mutate_recs(s, run, guard, f).await, msg);
}
async fn warn_save_rec(
    s: &AppState,
    id: &str,
    prof: &str,
    run: &RemoteRun,
    url: Option<&str>,
    prev: &RemoteRun,
) {
    let v = rec_json(prof, run.pid, run.started_at, url, Some(run));
    warn_mutate_recs(
        s,
        run,
        Some(id),
        &format!("实例 {id} 的远端运行记录没写上"),
        |m| {
            if rec_owner(m, id, run.pid, run.started_at).is_some()
                || m.get(id).is_some_and(|e| !rec_matches(e, prev))
            {
                return false;
            }
            m.insert(id.into(), v.clone());
            true
        },
    )
    .await;
}
async fn remote_token_ok(
    s: &AppState,
    h: &RemoteHost,
    url: &str,
) -> Result<(bool, u16), HostError> {
    let m = s.rem(h).mint_headers(url).await?;
    Ok((
        m.cookie
            .as_deref()
            .is_some_and(|p| crate::native::cookie_pair_matches(url, p)),
        m.status,
    ))
}
async fn find_remote_addr(s: &AppState, run: &RemoteRun) -> Option<String> {
    let (r, pid, tgt) = (s.rem(&run.host), run.pid, &run.host.target);
    let mut srcs: Vec<Vec<String>> = Vec::new();
    match r.stdout_tail(&run.log_path, pid, 64 * 1024).await {
        Ok(tl) => srcs.push(
            tl.ready_url
                .into_iter()
                .chain(tl.text.lines().filter_map(url_in))
                .collect(),
        ),
        Err(e) => crate::log_warn!("实例 pid {pid}（{tgt}）的输出位置读不到：{e}"),
    }
    match r.log_tail(&run.log_path, 64 * 1024).await {
        Ok(tl) if tl.exists => srcs.push(tl.text.lines().filter_map(url_in).collect()),
        Err(e) => crate::log_warn!("实例 pid {pid} 的远端日志读不到：{e}"),
        _ => {}
    }
    let mut tried = Vec::new();
    for u in srcs.into_iter().flat_map(|v| v.into_iter().rev()) {
        if token_of(&u).is_none() || tried.contains(&u) {
            continue;
        }
        if tried.len() >= 8 {
            break;
        }
        tried.push(u.clone());
        match remote_token_ok(s, &run.host, &u).await {
            Ok((true, _)) => return Some(u),
            Ok((false, st)) => crate::log_debug!(
                "实例 pid {pid} 曾经打印的地址 {u} 没有被那台机器接受（HTTP {st}）"
            ),
            Err(e) => crate::log_warn!("在那台机器上确认 {u} 失败：{e}"),
        }
    }
    None
}
async fn repair_remote_addr(s: &AppState, id: &str, prof: &str, run: &RemoteRun) -> Option<String> {
    let rurl = find_remote_addr(s, run).await?;
    let (tgt, pid) = (&run.host.target, run.pid);
    crate::log_info!("实例 {id} 在「{tgt}」上运行的 pid {pid} 找回了地址：{rurl}");
    if !remote_matches(s, id, run).await {
        return None;
    }
    warn_save_rec(s, id, prof, run, Some(&rurl), run).await;
    let mut r = s.run().await;
    let cur = r.get_mut(id)?.remote.as_mut().filter(|c| c.same(run))?;
    if let Some(ex) = &cur.remote_url {
        return Some(remote_display_url(run, ex));
    }
    cur.remote_url = Some(rurl.clone());
    Some(rurl)
}
fn remote_display_url(run: &RemoteRun, rurl: &str) -> String {
    match crate::launch_address::remote_url_plan(
        run.access_host.as_deref(),
        run.public_url.clone(),
        run.explicit_port,
    ) {
        Some(p) => p.format_url(rurl),
        None => rurl.to_string(),
    }
}
fn needs_direct_url(run: &RemoteRun) -> bool {
    let Some(ah) = run.access_host.as_deref() else {
        return false;
    };
    match ah.parse::<IpAddr>() {
        Ok(ip) => !ip.is_loopback(),
        Err(_) => !ah.eq_ignore_ascii_case("localhost"),
    }
}
async fn publish_remote_url(
    s: &AppState,
    id: &str,
    run: &RemoteRun,
    rurl: &str,
    ident: Option<&Arc<Notify>>,
    chg: &str,
) -> Res<String> {
    let reach: Result<String, String> = if needs_direct_url(run) {
        Ok(remote_display_url(run, rurl))
    } else {
        crate::tunnel::reachable_url(s, &run.host, rurl).await
    };
    let mut r = s.run().await;
    let e = r
        .get_mut(id)
        .filter(|e| {
            ident.is_none_or(|i| Arc::ptr_eq(&e.kill, i))
                && e.remote
                    .as_ref()
                    .is_some_and(|c| c.same(run) && c.remote_url.as_deref() == Some(rurl))
        })
        .ok_or(chg)?;
    e.url = reach.as_ref().ok().cloned();
    reach
}
async fn resolve_running_url(s: &AppState, id: &str, exp: Option<&Arc<Notify>>) -> Res<String> {
    let chg = exp.map_or(NOT_RUNNING, |_| PLUGIN_RUN_CHANGED);
    let (url, rem, prof, ident) = {
        let r = s.run().await;
        let e = r.get(id).ok_or(chg)?;
        ensure!(!exp.is_some_and(|x| !Arc::ptr_eq(&e.kill, x)), "{chg}");
        (
            e.url.clone(),
            e.remote.clone(),
            e.profile.clone(),
            e.kill.clone(),
        )
    };
    let Some(run) = rem else {
        return url.ok_or_else(|| NOT_RUNNING.into());
    };
    let rurl = match run.remote_url.clone() {
        Some(u) => u,
        None => repair_remote_addr(s, id, &prof, &run)
            .await
            .ok_or(ADDRESS_UNKNOWN)?,
    };
    publish_remote_url(s, id, &run, &rurl, Some(&ident), chg).await
}
pub(crate) async fn reachable_url_and_emit<R: Runtime>(
    app: &AppHandle<R>,
    s: &AppState,
    id: &str,
) -> Res<String> {
    let res = resolve_running_url(s, id, None).await;
    if let Some(st) = list_statuses(s)
        .await
        .into_iter()
        .find(|x| x.id == id && x.remote_url.is_some())
    {
        let _ = app.emit(STATUS_EVENT, &st);
    }
    res
}
async fn remote_version_bin(s: &AppState, rh: &RemoteHost, v: &DshVersion) -> Res<(PathBuf, bool)> {
    let (co, ready) = s
        .rem(rh)
        .cli_layout(&v.dir)
        .await
        .map_err(err2("无法确认那台机器上的 DSH 入口"))?;
    let bin = crate::launch::version_bin_for_layout(&v.dir, co);
    let (ver, bd) = (&v.version, bin.display());
    ensure!(ready, "版本 {ver} 安装不完整（缺少 {bd}），请重新安装");
    Ok((bin, co))
}
async fn spawn_remote_proc(
    s: &AppState,
    h: &Host,
    rh: &RemoteHost,
    node: &Path,
    argv: Vec<String>,
    log: &str,
    pdirs: Option<&[String]>,
) -> Res<(i32, Option<u64>, u64)> {
    let r = s.rem(rh);
    let off = r
        .log_size(log)
        .await
        .map_err(|e| format!("无法读取那台机器上的日志（{log}）：{e}"))?;
    let cmd = remote::instance_output_argv(node, log, argv);
    let dn = &h.display_name;
    let pid = s
        .tr()
        .spawn_detached(rh, &cmd, log, pdirs.unwrap_or(&[]))
        .await
        .map_err(|e| format!("在「{dn}」上启动失败：{e}"))?;
    let mut st = r.process_start_time(pid).await.ok().flatten();
    if st.is_none() && pdirs.is_some() {
        sleep(ms(200)).await;
        st = r.process_start_time(pid).await.ok().flatten();
        if st.is_none() {
            crate::log_warn!(
                "读不到远端 pid {pid} 的启动时间：停止时会先要求核对，而不是直接发信号"
            );
        }
    }
    Ok((pid, st, off))
}
async fn write_remote_warn(s: &AppState, rh: &RemoteHost, path: &Path, body: String, what: &str) {
    let p = pstr(path);
    if let Err(e) = s.tr().write_file(rh, &p, body.into_bytes()).await {
        crate::log_warn!("{what}（{p}）: {e}");
    }
}
async fn spawn_remote_instance_with(
    s: &AppState,
    cfg: &Config,
    host: &Host,
    inst: &DshInstance,
    ver: &DshVersion,
    prof: &str,
    launch: Option<&crate::launch_address::AddressPlan>,
) -> Res<(RemoteRun, u64)> {
    let ((rh, dd), dn) = (remote_parts(host, &s.data_dir)?, &host.display_name);
    let (bin, co) = remote_version_bin(s, &rh, ver).await?;
    let hp = cfg.home_path(&inst.home_id);
    let pdir = hp.and_then(|h| profile_dir(h, prof).ok());
    let pkg = hp.map(|h| {
        pdir.clone()
            .unwrap_or_else(|| h.join("profiles").join(prof))
            .join("package.json")
    });
    let startup = crate::launch::web_app_startup_for_layout(&ver.dir, co);
    let patch = hp.and_then(|h| profile::lan_bind_patch_path(h, prof));
    let (mp, wp, np) = (
        pdir.as_ref().map(|d| d.join("node_modules/.modules.yaml")),
        pdir.as_ref().map(|d| d.join("pnpm-workspace.yaml")),
        pdir.as_ref().map(|d| d.join(".npmrc")),
    );
    let paths: Vec<_> = [
        pkg.as_deref(),
        Some(startup.as_path()),
        patch.as_deref(),
        mp.as_deref(),
        wp.as_deref(),
        np.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(pstr)
    .collect();
    let mut ans = s
        .rem(&rh)
        .read_files(&paths)
        .await
        .map_err(|e| format!("无法读取「{dn}」上的文件：{e}"))?
        .into_iter();
    let mut next = |b: bool| b.then(|| ans.next().flatten()).flatten();
    let txt = |b: Option<Vec<u8>>| b.map(|v| String::from_utf8_lossy(&v).into_owned());
    let (pdoc, sdoc, patch_doc) = (
        txt(next(pkg.is_some())),
        next(true),
        txt(next(patch.is_some())),
    );
    let (mdoc, wdoc, ndoc) = (
        txt(next(pdir.is_some())),
        txt(next(pdir.is_some())),
        txt(next(pdir.is_some())),
    );
    let is_web = is_web_manifest(prof, pdoc.as_deref());
    let web_port = is_web.then(|| {
        launch
            .map(|l| l.listen_port(inst.port))
            .unwrap_or_else(|| inst.port.unwrap_or(0))
    });
    let sraw = sdoc.as_deref().map(|b| String::from_utf8_lossy(b));
    let (shost, spub, strust) = sraw
        .as_deref()
        .map(crate::launch::address_flag_support)
        .unwrap_or((false, false, false));
    if launch.is_some_and(|p| p.bind_host.is_some()) && !shost {
        bail!("远端 DSH 版本不支持 --host 参数，无法绑定所选启动地址，请升级远端 DSH 版本或改用默认启动地址");
    }
    let mut launch_args = launch
        .map(|p| build_launch_args(p, shost, spub, strust))
        .unwrap_or_default();
    if let (true, Some(p), Some(raw)) = (is_web, patch.as_deref(), patch_doc.as_deref()) {
        let upd = profile::set_lan_bind_port(raw, inst.port.unwrap_or(0));
        if upd != raw {
            write_remote_warn(s, &rh, p, upd, "固定那台机器上 profile 的端口失败").await;
        }
    }
    if let Some(dir) = pdir.as_deref() {
        let linked = mdoc
            .as_deref()
            .and_then(crate::plugins::linked_store_document);
        let store =
            crate::plugins::store_target_from(linked.as_deref(), &crate::runtime::store_dir(&dd));
        if let Some(out) = crate::plugins::store_pin_document(wdoc.as_deref(), &store) {
            write_remote_warn(
                s,
                &rh,
                &dir.join("pnpm-workspace.yaml"),
                out,
                "固定那台机器上 profile 的 pnpm store 失败",
            )
            .await;
        }
        if let Some(out) = crate::plugins::npmrc_document(ndoc.as_deref().unwrap_or_default()) {
            write_remote_warn(
                s,
                &rh,
                &dir.join(".npmrc"),
                out,
                "固定那台机器上 profile 的 peer 策略失败",
            )
            .await;
        }
    }
    let (node, pdirs) = crate::runtime::remote_spawn_tools(s, host, &rh).await?;
    let no_open = web_port.is_some()
        && sdoc
            .as_deref()
            .is_some_and(|b| crate::launch::supports_no_open(&String::from_utf8_lossy(b)));
    let mut argv = vec!["/usr/bin/env".into()];
    argv.extend(
        crate::launch::instance_env_for(cfg, &inst.id, host)?
            .into_iter()
            .map(|(k, v)| format!("{k}={v}")),
    );
    if let (Some(bh), Some(p)) = (launch_args.bind_host.as_deref(), web_port) {
        if patch_doc
            .as_deref()
            .is_some_and(profile::patch_has_webserver_host)
        {
            let pf = pstr(
                &dd.join("run")
                    .join(format!("launch-{}-{p}.patch.yml", inst.id)),
            );
            let body = crate::launch::address_overlay_yaml(bh, p);
            s.tr()
                .write_file(&rh, &pf, body.into_bytes())
                .await
                .map_err(|e| format!("写入远端监听地址配置文件失败：{e}"))?;
            launch_args.patch_file = Some(pf);
        }
    }
    argv.extend(crate::launch::instance_argv(
        &node,
        &bin,
        prof,
        web_port,
        no_open,
        Some(&launch_args),
    ));
    let log = remote_instance_log_path(&dd, &inst.id);
    let (pid, st, offset) =
        spawn_remote_proc(s, host, &rh, &node, argv, &log, Some(&pdirs)).await?;
    let mut run = RemoteRun::of(host, rh, dd, &inst.id, pid, st);
    run.access_host = launch.and_then(|l| l.access_host.clone());
    run.public_url = launch.and_then(|l| l.public_url.clone());
    run.explicit_port = launch.and_then(|l| l.explicit_port);
    let val = rec_json(prof, pid, st, None, Some(&run));
    warn_mutate_recs(
        s,
        &run,
        None,
        &format!(
            "实例 {} 的远端运行记录没写上（进程已在 pid {pid} 上跑）",
            inst.id
        ),
        |m| {
            m.insert(inst.id.clone(), val.clone());
            true
        },
    )
    .await;
    Ok((run, offset))
}
fn take_tail_lines(pend: &mut String, text: &str, what: &str) -> Vec<String> {
    pend.push_str(text);
    let mut lines = Vec::new();
    if remote::take_log_lines(pend, &mut lines) {
        crate::log_warn!(
            "{what}有一行超过 {} 字节，已截断",
            remote::MAX_LOG_LINE_BYTES
        );
    }
    lines
}
pub(crate) async fn ensure_remote_web_profile_template(
    s: &AppState,
    host: &Host,
    ver: &DshVersion,
    home: &Path,
) -> Res<()> {
    let ((rh, dd), dn) = (remote_parts(host, &s.data_dir)?, &host.display_name);
    let profs = profile::profiles_dir(home);
    let listed = s
        .rem(&rh)
        .list_profiles_info(&pstr(&profs))
        .await
        .map_err(|e| format!("无法读取「{dn}」上的 Profile 列表：{e}"))?;
    if listed.is_user_default || !listed.profiles.is_empty() {
        return Ok(());
    }
    let (bin, _) = remote_version_bin(s, &rh, ver).await?;
    let node = crate::runtime::node_for_spawn_checked_for(s, Some(&host.id)).await?;
    let hs = pstr(home);
    let mut argv = vec!["/usr/bin/env".into(), format!("DSH_HOME={hs}")];
    argv.extend(crate::launch::template_boot_argv(&node, &bin, 0));
    use sha2::{Digest, Sha256};
    let short: String = Sha256::digest(hs.as_bytes())
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    let log = pstr(&dd.join("logs").join(format!("profile-{short}.log")));
    let (pid, st, mut off) = spawn_remote_proc(s, host, &rh, &node, argv, &log, None).await?;
    let mut run = RemoteRun::of(host, rh, dd, "", pid, st);
    run.log_path = log.clone();
    let (mut pend, mut tail, mut ready) = (String::new(), Vec::new(), false);
    let (dl, wlbl) = (
        Instant::now() + s_dur(90),
        format!("「{dn}」上预热 profile 的输出"),
    );
    let followed = loop {
        let c = match s.rem(&run.host).tail(&log, off, pid, 10, false).await {
            Ok(c) => c,
            Err(e) => break Err(format!("读取那台机器上的日志失败（{log}）：{e}")),
        };
        off = c.offset;
        for l in take_tail_lines(&mut pend, &c.text, &wlbl)
            .into_iter()
            .filter(|l| !l.trim().is_empty())
        {
            ready |= url_in(&l).is_some();
            if tail.len() >= 200 {
                tail.remove(0);
            }
            tail.push(l);
        }
        if ready || !c.alive || Instant::now() >= dl {
            break Ok(());
        }
    };
    let se = match stop_remote_run(s, &run).await {
        RemoteStop::Stopped => None,
        RemoteStop::Unreachable(r) => Some(format!(
            "「{dn}」上生成 web profile 的进程（pid {pid}）没能停下：{r}"
        )),
        RemoteStop::NotSignalled(r) | RemoteStop::Reused(r) | RemoteStop::StillRunning(r) => Some(
            format!("「{dn}」上生成 web profile 的进程（pid {pid}）还在：{r}"),
        ),
    };
    if let Err(r) = followed {
        return Err(redact_urls(&se.map_or(r.clone(), |x| format!("{r}。{x}"))).into_owned());
    }
    if let Some(x) = se {
        return Err(redact_urls(&x).into_owned());
    }
    if !ready {
        let said = crate::tasks::error_tail(&tail, &["error"], 2, false);
        let sum = if said.is_empty() {
            "DSH 没有打印出任何输出".into()
        } else {
            redact_urls(&said).into_owned()
        };
        bail!("在「{dn}」上生成 web profile 超时或失败：{sum}");
    }
    let (web, tmp) = (profs.join("web"), profs.join("__temp__"));
    s.rem(&run.host)
        .copy_profile(&pstr(&web), &pstr(&tmp))
        .await
        .map_err(err2("复制 __temp__ profile 失败"))?;
    let patch = tmp.join("cordis.patch.yml");
    if let Ok(Some(bytes)) = s.rem(&run.host).read_file_optional(&pstr(&patch)).await {
        let raw = String::from_utf8_lossy(&bytes);
        let sc = profile::scrub_port_pin(&raw);
        if sc != raw {
            write_remote_warn(
                s,
                &run.host,
                &patch,
                sc,
                "清掉那台机器上 profile 模板的端口钉死失败",
            )
            .await;
        }
    }
    crate::log_info!(
        "「{dn}」上 {} 的 web profile 模板已建好（pid {pid}）",
        home.display()
    );
    Ok(())
}
pub(crate) async fn read_remote_log(
    s: &AppState,
    id: &str,
    run: &RemoteRun,
    off: u64,
    pend: &mut String,
) -> Res<(u64, Option<String>, bool)> {
    let lp = &run.log_path;
    let c = s
        .rem(&run.host)
        .tail(lp, off, run.pid, 10, true)
        .await
        .map_err(|e| format!("读取那台机器上的日志失败（{lp}）：{e}"))?;
    let lines = take_tail_lines(pend, &c.text, &format!("实例 {id} 的输出"));
    let url = c.ready_url.or_else(|| {
        lines
            .iter()
            .filter_map(|l| url_in(l))
            .find(|u| !u.ends_with("[已隐藏]"))
    });
    Ok((c.offset, url, c.alive))
}
pub(crate) async fn stop_remote_run(s: &AppState, run: &RemoteRun) -> RemoteStop {
    let (tgt, pid) = (&run.host.target, run.pid);
    let out = match s.rem(&run.host).stop_run(pid, run.started_at, 20).await {
        Ok(o) => o,
        Err(e) => {
            crate::log_warn!("停止远端实例失败（{tgt}，pid {pid}）：{e}");
            let r = format!("在「{tgt}」上停止 pid {pid} 失败：{e}");
            return if e.kind == HostErrorKind::RemoteCommand {
                RemoteStop::NotSignalled(r)
            } else {
                RemoteStop::Unreachable(r)
            };
        }
    };
    match out {
        StopOutcome::Stopped | StopOutcome::Gone => RemoteStop::Stopped,
        StopOutcome::Reused { now, recorded } => {
            let ns = now.map_or_else(|| "读不到".into(), |n| n.to_string());
            let rs = recorded.map_or_else(|| "没记下".into(), |n| n.to_string());
            RemoteStop::Reused(format!("pid {pid} 在「{tgt}」上已被系统复用（现在的启动时间 {ns}，启动时记下的是 {rs}）：没有发信号"))
        }
        StopOutcome::Unreadable => RemoteStop::NotSignalled(format!("「{tgt}」上读不到 pid {pid} 的启动时间（/proc/<pid>/stat 打不开），没法确认它还是启动时那个进程：没有发信号。请在那台机器上核对后自行停止：ssh {tgt} 'kill -TERM -- -{pid}'")),
        StopOutcome::Unprepared => RemoteStop::NotSignalled(format!("启动时没能记下 pid {pid} 的启动时间，现在无法确认它还是那个进程：没有发信号。请在那台机器上核对后停止：ssh {tgt} 'kill -TERM -- -{pid}'")),
        StopOutcome::Refused => RemoteStop::NotSignalled(format!("「{tgt}」上给 pid {pid} 发终止信号被拒绝（权限不足？），进程还在")),
        StopOutcome::Lingering => RemoteStop::StillRunning(format!("远端进程（{tgt}，pid {pid}）在 20 秒内没有响应终止信号")),
    }
}
async fn check_remote(s: &AppState, inst: &DshInstance, host: &Host, for_stop: bool) -> Verdict {
    let res: Res<Verdict> = async {
        let ((rh, dd), dn, id) = (remote_parts(host, &s.data_dir)?, &host.display_name, &inst.id);
        let rem = s.rem(&rh);
        let (_, recs) = read_recs(s, &rh, &dd).await?;
        let rec = recall_rec(&recs, id)?;
        let prof = inst_prof(inst, rec.as_ref().map(|r| r.profile.clone()));
        let url = rec.as_ref().and_then(|r| r.url.clone());
        if let Some(r) = rec.as_ref().filter(|_| for_stop || url.is_none()) {
            let hit = |st, u| rec_owner(&recs, id, r.pid, st).map_or_else(|| Verdict::Running(r.pid, st, u, prof.clone()), Verdict::Owned);
            if for_stop { return Ok(hit(r.started_at, url)); }
            match rem.observe_process_start(r.pid).await {
                Ok(o) if o.gone => {}
                Ok(o) if r.started_at.is_some() && o.started_at.is_some() => {
                    if o.started_at == r.started_at { return Ok(hit(o.started_at, None)); }
                }
                _ => bail!("实例 {id} 有远端运行记录，但无法核对 pid {} 的身份；请先停止实例", r.pid),
            }
        }
        let Some(port) = inst.port.or_else(|| url.as_deref().and_then(port_of_url)) else { return Ok(Verdict::Stopped) };
        let Some(o) = rem.port_owner(port).await.map_err(|e| format!("在「{dn}」上查端口 {port} 的占用者失败：{e}"))? else {
            return Ok(Verdict::Stopped);
        };
        let (Some(pid), true) = (o.pid, looks_like_dsh(&o.command, &o.args)) else {
            return Ok(if inst.port.is_some() { Verdict::Occupied(o.pid, o.command) } else { Verdict::Stopped });
        };
        if inst.port.is_none() {
            let Some(u) = url.as_deref() else { return Ok(Verdict::Stopped) };
            match remote_token_ok(s, &rh, u).await {
                Ok((true, _)) => {}
                Ok((false, st)) => {
                    crate::log_debug!("实例 {id} 在那台机器的端口 {port} 上有 DSH 样的进程，但记下的 token 没有被接受（HTTP {st}）：不认领");
                    return Ok(Verdict::Stopped);
                }
                Err(e) => bail!("在「{dn}」上确认实例 {} 失败（{}）", redact_urls(u), e.label()),
            }
        }
        let Ok(Some(st)) = rem.process_start_time(pid).await else {
            bail!("在「{dn}」上无法核对端口 {port} 的进程（pid {pid}）的启动时间");
        };
        if let Some(owned) = rec_owner(&recs, id, pid, Some(st)) {
            return Ok(if for_stop {
                Verdict::Stopped
            } else {
                Verdict::Owned(owned)
            });
        }
        if for_stop
            && remote_owned_elsewhere(
                &*s.run().await,
                id,
                &RemoteRun::of(host, rh, dd, id, pid, Some(st)),
            )
        {
            return Ok(Verdict::Stopped);
        }
        Ok(Verdict::Running(pid, Some(st), url, prof))
    }.await;
    res.unwrap_or_else(Verdict::Unreachable)
}
async fn register_remote_adoption(
    s: &AppState,
    inst: &DshInstance,
    prof: &str,
    run: &mut RemoteRun,
    repl: Option<i32>,
) -> bool {
    if run.access_host.is_none() {
        if let Ok((_, recs)) = read_recs(s, &run.host, &run.data_dir).await {
            if let Ok(Some(rec)) = recall_rec(&recs, &inst.id) {
                run.access_host = rec.access_host;
                run.public_url = rec.public_url;
                run.explicit_port = rec.explicit_port;
            }
        }
    }
    let mut e = RunningInstance::new(&inst.home_id, prof, inst.port);
    e.remote = Some(run.clone());
    let mut r = s.run().await;
    let ok = match (r.get(&inst.id), repl) {
        (None, None) => true,
        (Some(cur), Some(old)) => cur.remote.as_ref().map(|x| x.pid) == Some(old),
        _ => false,
    };
    if !ok || remote_owned_elsewhere(&r, &inst.id, run) {
        return false;
    }
    r.insert(inst.id.clone(), e);
    true
}
async fn drop_remote_entry(s: &AppState, id: &str, pids: &[i32]) -> bool {
    let run = {
        let mut r = s.run().await;
        if !r
            .get(id)
            .and_then(|e| e.remote.as_ref())
            .is_some_and(|x| pids.contains(&x.pid))
        {
            return false;
        }
        r.remove(id).and_then(|e| e.remote)
    };
    forget_url(&s.data_dir, id);
    if let Some(run) = run {
        if let Some(u) = run.remote_url.as_deref() {
            crate::tunnel::withdraw(s, &run.host_id, u).await;
        }
        warn_mutate_recs(
            s,
            &run,
            None,
            &format!("实例 {id} 的远端运行记录没能清掉"),
            |m| m.remove(id).is_some(),
        )
        .await;
    }
    true
}
async fn check_fixed_port(s: &AppState, id: &str, tgt: Option<&str>, port: u16) -> Res<()> {
    let hit = s.run().await.iter().find_map(|(o, e)| {
        (o != id
            && e.fixed_port == Some(port)
            && e.remote.as_ref().map(|r| r.host.target.as_str()) == tgt)
            .then(|| o.clone())
    });
    if let Some(o) = hit {
        bail!("端口 {port} 已由实例「{o}」使用，请修改实例端口");
    }
    Ok(())
}
async fn await_remote_successor(
    s: &AppState,
    inst: &DshInstance,
    host: &Host,
    run: &RemoteRun,
) -> Res<Option<(i32, Option<u64>, Option<String>)>> {
    let Some(port) = inst
        .port
        .or_else(|| run.remote_url.as_deref().and_then(port_of_url))
    else {
        return Ok(None);
    };
    let (rh, dn, r, mut no_addr) = (&run.host, &host.display_name, s.rem(&run.host), false);
    for i in 0..10 {
        if i > 0 {
            sleep(ms(500)).await;
        }
        let Some(o) = r
            .port_owner(port)
            .await
            .map_err(|e| format!("在「{dn}」上查端口 {port} 的占用者失败：{e}"))?
        else {
            continue;
        };
        let pid = o
            .pid
            .ok_or_else(|| format!("「{dn}」上端口 {port} 被占用，但读不到占用者的 pid"))?;
        if pid == run.pid || !looks_like_dsh(&o.command, &o.args) {
            continue;
        }
        let tgt = &rh.target;
        let Some(st) = r
            .process_start_time(pid)
            .await
            .map_err(|e| format!("无法读取「{tgt}」上 pid {pid} 的启动时间：{e}"))?
        else {
            continue;
        };
        if rec_owner(
            &read_recs(s, rh, &run.data_dir).await?.1,
            &inst.id,
            pid,
            Some(st),
        )
        .is_some()
        {
            return Ok(None);
        }
        let succ = RemoteRun::of(
            host,
            rh.clone(),
            run.data_dir.clone(),
            &inst.id,
            pid,
            Some(st),
        );
        let found = find_remote_addr(s, &succ).await;
        if found.is_some() || inst.port.is_some() {
            return Ok(Some((pid, Some(st), found)));
        }
        no_addr = true;
    }
    ensure!(
        !no_addr,
        "「{dn}」上端口 {port} 有 DSH 进程，但没能确认它的启动地址"
    );
    Ok(None)
}
async fn stop_remote_replacements(
    s: &AppState,
    id: &str,
    run: &RemoteRun,
    fixed: Option<u16>,
) -> StopRes<Vec<i32>> {
    let Some(port) = fixed.or_else(|| run.remote_url.as_deref().and_then(port_of_url)) else {
        return Ok(Vec::new());
    };
    let (rh, tgt, r, mut stopped) = (&run.host, &run.host.target, s.rem(&run.host), Vec::new());
    let me = |e: &HostError, m: String| (e.kind != HostErrorKind::RemoteCommand, m);
    for _ in 0..2 {
        let Some(o) = r
            .port_owner(port)
            .await
            .map_err(|e| me(&e, format!("在「{tgt}」上查端口 {port} 的占用者失败：{e}")))?
        else {
            break;
        };
        let pid = o.pid.ok_or_else(|| {
            (
                false,
                format!("「{tgt}」上端口 {port} 有监听进程，无法核对它的身份"),
            )
        })?;
        if pid == run.pid || stopped.contains(&pid) || !looks_like_dsh(&o.command, &o.args) {
            break;
        }
        let st = r.process_start_time(pid).await
            .map_err(|e| me(&e, format!("在「{tgt}」上无法读取 pid {pid} 的启动时间：{e}")))?
            .ok_or_else(|| (false, format!("「{tgt}」上端口 {port} 现在是 pid {pid}，但读不到进程启动时间。请在那台机器上核对后自行停止：ssh {tgt} 'kill -TERM -- -{pid}'")))?;
        let repl = RemoteRun {
            pid,
            started_at: Some(st),
            ..run.clone()
        };
        if remote_owned_elsewhere(&*s.run().await, id, &repl) {
            break;
        }
        let (_, recs) = read_recs(s, rh, &run.data_dir)
            .await
            .map_err(|r| (true, r))?;
        if rec_owner(&recs, id, pid, Some(st)).is_some() {
            break;
        }
        match stop_remote_run(s, &repl).await {
            RemoteStop::Stopped => {
                crate::log_info!("实例 {id} 停止期间 DSH 重启出的进程（pid {pid}）也停掉了");
                stopped.push(pid);
            }
            RemoteStop::Unreachable(r) => return Err((true, r)),
            RemoteStop::NotSignalled(r) | RemoteStop::StillRunning(r) | RemoteStop::Reused(r) => {
                return Err((false, r))
            }
        }
    }
    Ok(stopped)
}
async fn remote_stop_candidate(
    s: &AppState,
    inst: &DshInstance,
    host: &Host,
) -> StopRes<Option<(RemoteRun, String)>> {
    let dn = &host.display_name;
    match check_remote(s, inst, host, true).await {
        Verdict::Running(pid, st, url, prof) => {
            let (rh, dd) = remote_parts(host, &s.data_dir).map_err(|r| (true, r))?;
            let mut run = RemoteRun::of(host, rh, dd, &inst.id, pid, st);
            run.remote_url = url;
            if remote_owned_elsewhere(&*s.run().await, &inst.id, &run) {
                return Err((
                    false,
                    format!("「{dn}」上的进程由另一个实例管理，请先核对实例端口"),
                ));
            }
            Ok(Some((run, prof)))
        }
        Verdict::Occupied(None, _) => Err((
            false,
            format!(
                "「{dn}」上的端口 {} 被占用，无法确认所属实例",
                inst.port.unwrap_or(0)
            ),
        )),
        Verdict::Stopped | Verdict::Occupied(_, _) => Ok(None),
        Verdict::Owned(r) => Err((false, r)),
        Verdict::Unreachable(r) => Err((true, r)),
    }
}
fn running_status(s: &AppState, id: &str, e: &RunningInstance) -> InstanceStatus {
    let un = e
        .remote
        .as_ref()
        .is_some_and(|r| s.host_unreachable_reason(&r.host_id).is_some());
    let st = if un {
        S::Unreachable
    } else if e.remote.is_none() && e.fixed_port.is_some() && e.url.is_none() {
        S::Starting
    } else {
        S::Running
    };
    let u = (!un).then(|| e.url.clone()).flatten();
    st_of(
        id,
        st,
        u,
        e.remote.as_ref().and_then(|r| r.remote_url.clone()),
        Some(e.profile.clone()),
        None,
    )
}
async fn verify_local_ready(raw: &str, exp: Option<SocketAddr>, lp: (i32, u64)) -> Option<String> {
    let (u, addrs) = resolve_web_url(raw).await?;
    let port = u.port_or_known_default()?;
    if exp.is_some_and(|a| a.port() != port) {
        return None;
    }
    let ls = local_listeners(port).await?;
    if let Some(a) = exp {
        let os = pids_on(&ls, a);
        if os.is_empty() || os.into_iter().any(|p| !owns_pid(lp, p)) {
            return None;
        }
    }
    verified_addrs(&u, &addrs, &ls, |p| owns_pid(lp, p))?;
    Some(u.to_string())
}
impl<R: Runtime> Ctx<'_, R> {
    fn emit_st(&self, st: &InstanceStatus) {
        let _ = self.0.emit(STATUS_EVENT, st);
    }
    fn emit_s(&self, id: &str, st: S, prof: Option<String>) {
        self.emit_st(&st_of(id, st, None, None, prof, None));
    }
    fn emit_r(&self, id: &str, st: S, u: Option<String>, ru: Option<String>, p: Option<String>) {
        self.emit_st(&st_of(id, st, u, ru, p, None));
    }
    fn host(&self, id: &str, err: Option<String>) {
        self.1.set_host_status(
            id,
            err.map_or_else(HostStatus::reachable, HostStatus::unreachable),
        );
    }
    fn clear_scan(&self, id: &str) {
        self.1.remote_scan.lock().unwrap().remove(id);
    }
    fn unreach(&self, inst: &DshInstance, host: &Host, r: String) -> S {
        self.host(&host.id, Some(r));
        self.emit_s(&inst.id, S::Unreachable, prof_hint(inst));
        S::Unreachable
    }
    async fn emit_addr_found(&self, id: &str, exp: &RemoteRun) {
        let r = self.1.run().await;
        if let Some((e, c)) = r
            .get(id)
            .and_then(|e| Some((e, e.remote.as_ref().filter(|c| c.same(exp))?)))
        {
            self.emit_r(
                id,
                S::Running,
                e.url.clone(),
                c.remote_url.clone(),
                Some(e.profile.clone()),
            );
        }
    }
    async fn repair_and_emit(&self, id: &str, prof: &str, run: &RemoteRun) {
        let Some(rurl) = repair_remote_addr(self.1, id, prof, run).await else {
            return;
        };
        if let Err(e) = publish_remote_url(self.1, id, run, &rurl, None, NOT_RUNNING).await {
            crate::log_warn!("实例 {id} 的端口转发没建起来：{e}");
        }
        self.emit_addr_found(id, run).await;
    }
    async fn register_running(&self, id: &str, entry: RunningInstance) -> Res<()> {
        {
            let mut r = self.1.run().await;
            ensure!(!r.contains_key(id), "实例已在运行");
            ensure!(
                !entry
                    .remote
                    .as_ref()
                    .is_some_and(|x| remote_owned_elsewhere(&r, id, x)),
                "该远端进程已由另一个实例管理"
            );
            r.insert(id.into(), entry);
        }
        crate::tray::rebuild_tray_menu(self.0).await;
        Ok(())
    }
    async fn unregister_local(
        &self,
        id: &str,
        ident: &Arc<Notify>,
        st: InstanceStatus,
        watch: bool,
    ) -> Option<Arc<()>> {
        let obs = {
            let mut r = self.1.run().await;
            let e = r
                .get_mut(id)
                .filter(|e| e.remote.is_none() && Arc::ptr_eq(&e.kill, ident))?;
            let forget = st.state == S::Stopped || (e.adopted.is_some() && !watch);
            let obs = watch.then(|| self.1.lifecycle.observe(id));
            r.remove(id);
            self.1.lifecycle.local_adoptions.lock().unwrap().remove(id);
            if forget {
                forget_url(&self.1.data_dir, id);
            }
            self.emit_st(&st);
            obs
        };
        crate::tray::rebuild_tray_menu(self.0).await;
        obs
    }
    async fn report_local_port(&self, id: &str, msg: &str) {
        if let Ok(f) = open_local_log(&self.1.data_dir, id) {
            log_line(&Mutex::new(f), msg).await;
        }
        crate::log_warn!("实例 {id}：{msg}");
        if self
            .0
            .try_state::<crate::window_actions::WindowActions>()
            .is_some()
        {
            let act = crate::window_actions::WindowAction::LocalInstancePort {
                instance_id: id.into(),
                message: msg.into(),
            };
            crate::window_actions::enqueue(self.0, act);
        }
    }
    async fn adopt_occupied_local(
        &self,
        inst: &DshInstance,
        prof: &str,
        addr: SocketAddr,
    ) -> Res<()> {
        let Some(o) = probe_local_owner(addr.port(), Some(addr), false).await else {
            let c = probe_local_owner(addr.port(), Some(addr), true).await;
            return Err(local_occupied_msg(addr, c.as_ref()));
        };
        self.adopt_external(inst, prof, addr, o).await
    }
    async fn adopt_external(
        &self,
        inst: &DshInstance,
        prof: &str,
        addr: SocketAddr,
        owner: PortOwner,
    ) -> Res<()> {
        let (id, port, pid) = (&inst.id, addr.port(), owner.0);
        let conflict = self.1.run().await.iter().find_map(|(o, e)| {
            (o != id
                && e.remote.is_none()
                && (local_instance_owns_pid(e, pid)
                    || (inst.port == Some(port) && e.fixed_port == Some(port))))
            .then(|| o.clone())
        });
        if let Some(o) = conflict {
            bail!("端口 {port} 已由实例「{o}」使用，请修改实例端口");
        }
        let Some(st) = owner
            .3
            .filter(|_| pid != std::process::id() as i32 && looks_like_dsh(&owner.1, &owner.2))
        else {
            return Err(local_occupied_msg(addr, Some(&owner)));
        };
        let (dd, baddr) = (self.1.data_dir.clone(), browser_addr(addr));
        let rem_url = recall(&dd, id, "url");
        let cand = match rem_url.as_deref() {
            Some(u) => resolve_web_url(u)
                .await
                .filter(|(w, _)| w.port_or_known_default() == Some(port)),
            None => None,
        };
        let mut ls = local_listeners(port).await.unwrap_or_default();
        let owns = |ls: &[Listener]| {
            pids_on(ls, addr) == [pid] && pids_on(ls, baddr) == [pid] && proc_start(pid) == Some(st)
        };
        if !owns(&ls) {
            return Err(local_occupied_msg(addr, None));
        }
        let (mut rem, mut forget) = (None, rem_url.is_some());
        if let Some((cu, ca)) = cand {
            if let Some(addrs) = verified_addrs(&cu, &ca, &ls, |o| o == pid) {
                let t = s_dur(if inst.port.is_some() { 1 } else { 30 });
                let auth = timeout(
                    t,
                    crate::native::NativeClient::verify_local_token(&cu, &addrs),
                )
                .await;
                ls = local_listeners(port).await.unwrap_or_default();
                match auth {
                    Ok(Ok(()))
                        if owns(&ls)
                            && verified_addrs(&cu, &ca, &ls, |o| o == pid).as_deref()
                                == Some(addrs.as_slice()) =>
                    {
                        (rem, forget) = (Some(cu.to_string()), false);
                    }
                    Err(_) => forget = false,
                    _ => {}
                }
            }
        }
        if !owns(&ls) || (inst.port.is_none() && rem.is_none()) {
            return Err(local_occupied_msg(addr, None));
        }
        if forget {
            forget_url(&dd, id);
        }
        let (url, kill) = (
            rem.clone().unwrap_or_else(|| format!("http://{baddr}")),
            Arc::new(Notify::new()),
        );
        {
            let mut run = self.1.run().await;
            ensure!(!run.contains_key(id), "实例已在运行");
            if proc_start(pid) != Some(st) {
                return Err(local_occupied_msg(addr, None));
            }
            self.1
                .lifecycle
                .local_adoptions
                .lock()
                .unwrap()
                .insert(id.clone(), st);
            let mut e = RunningInstance::new(&inst.home_id, prof, inst.port);
            (e.local_pid, e.local_started_at, e.kill, e.url, e.adopted) = (
                Some(pid),
                Some(st),
                kill.clone(),
                Some(url.clone()),
                Some(pid),
            );
            run.insert(id.clone(), e);
        }
        let tag = if rem.is_some() {
            "并沿用上次的启动 token"
        } else {
            "（无可用 token）"
        };
        crate::log_info!("实例 {id} 端口 {addr} 被外部进程占用（pid {pid}），已收养为运行中{tag}");
        self.emit_r(id, S::Running, Some(url), None, Some(prof.into()));
        crate::tray::rebuild_tray_menu(self.0).await;
        let (wapp, winst, wprof) = (self.0.clone(), inst.clone(), prof.to_string());
        tauri::async_runtime::spawn(async move {
            loop {
                sleep(s_dur(5)).await;
                let s = wapp.state::<AppState>();
                if !s
                    .run()
                    .await
                    .get(&winst.id)
                    .is_some_and(|r| Arc::ptr_eq(&r.kill, &kill))
                {
                    return;
                }
                if !local_gone(pid, st) {
                    continue;
                }
                let Ok(lc) = lock_lifecycle(&s).await else {
                    return;
                };
                crate::log_info!("实例 {} 收养的外部进程（pid {pid}）已退出", winst.id);
                let ev = st_of(&winst.id, S::Exited, None, None, Some(wprof.clone()), None);
                let obs = Ctx(&wapp, &s)
                    .unregister_local(&winst.id, &kill, ev, winst.port.is_some())
                    .await;
                drop(lc);
                if let Some(obs) = obs {
                    recover_local_successor(&wapp, &s, &winst, &wprof, port, obs).await;
                }
                return;
            }
        });
        Ok(())
    }
    async fn finish_remote_adoption(&self, id: &str, prof: &str, run: RemoteRun, repair: bool) {
        if !remote_matches(self.1, id, &run).await {
            return;
        }
        let local = match run.remote_url.as_deref() {
            Some(u) if needs_direct_url(&run) => Some(remote_display_url(&run, u)),
            Some(u) => crate::tunnel::reachable_url(self.1, &run.host, u)
                .await
                .map_err(|e| crate::log_warn!("实例 {id} 的端口转发没建起来：{e}"))
                .ok(),
            None => None,
        };
        let cur = {
            let mut r = self.1.run().await;
            let Some(e) = r.get_mut(id) else { return };
            let Some(c) = e.remote.as_ref().filter(|c| c.same(&run)) else {
                return;
            };
            if c.remote_url == run.remote_url {
                e.url = local;
            }
            self.host(&c.host_id, None);
            self.emit_r(
                id,
                S::Running,
                e.url.clone(),
                c.remote_url.clone(),
                Some(prof.into()),
            );
            c.clone()
        };
        crate::tray::rebuild_tray_menu(self.0).await;
        watch_remote(self.0, id, prof, cur);
        if repair && run.remote_url.is_none() {
            self.repair_and_emit(id, prof, &run).await;
        }
    }
    async fn check_follow_proc(
        &self,
        id: &str,
        run: &RemoteRun,
        last: &mut Option<S>,
    ) -> Option<bool> {
        let obs = self.1.rem(&run.host).observe_process_start(run.pid).await;
        let _lc = lock_lifecycle(self.1).await.ok()?;
        let (u, ru, prof) = {
            let r = self.1.run().await;
            let e = r.get(id)?;
            let c = e.remote.as_ref().filter(|c| c.same(run))?;
            (e.url.clone(), c.remote_url.clone(), e.profile.clone())
        };
        let st = match obs {
            Ok(o) => {
                self.host(&run.host_id, None);
                if o.gone || matches!((run.started_at, o.started_at), (Some(e), Some(a)) if e != a)
                {
                    return Some(true);
                }
                if run.started_at.is_some() && run.started_at == o.started_at {
                    S::Running
                } else {
                    S::Unreachable
                }
            }
            Err(e) => {
                if e.kind != HostErrorKind::RemoteCommand {
                    self.host(&run.host_id, Some(e.to_string()));
                }
                S::Unreachable
            }
        };
        if last.as_ref() != Some(&st) {
            *last = Some(st.clone());
            self.emit_r(id, st, u, ru, Some(prof));
        }
        Some(false)
    }
    async fn publish_remote_ready(
        &self,
        id: &str,
        prof: &str,
        run: &RemoteRun,
        rurl: String,
    ) -> bool {
        {
            let Ok(_lc) = lock_lifecycle(self.1).await else {
                return false;
            };
            let mut r = self.1.run().await;
            let Some(c) = r
                .get_mut(id)
                .and_then(|e| e.remote.as_mut())
                .filter(|c| c.same(run))
            else {
                return false;
            };
            c.remote_url = Some(rurl.clone());
        }
        let val = rec_json(prof, run.pid, run.started_at, Some(&rurl), Some(run));
        warn_mutate_recs(
            self.1,
            run,
            None,
            &format!("实例 {id} 的远端运行记录没写上"),
            |m| {
                m.get_mut(id)
                    .filter(|c| rec_matches(c, run))
                    .map(|c| *c = val.clone())
                    .is_some()
            },
        )
        .await;
        let local = if needs_direct_url(run) {
            Some(remote_display_url(run, &rurl))
        } else {
            crate::tunnel::reachable_url(self.1, &run.host, &rurl)
                .await
                .map_err(|e| crate::log_warn!("实例 {id} 的端口转发没建起来：{e}"))
                .ok()
        };
        let Ok(_lc) = lock_lifecycle(self.1).await else {
            return false;
        };
        let mut r = self.1.run().await;
        let Some(e) = r.get_mut(id).filter(|e| {
            e.remote
                .as_ref()
                .is_some_and(|c| c.same(run) && c.remote_url.as_ref() == Some(&rurl))
        }) else {
            return false;
        };
        e.url = local.clone();
        self.host(&run.host_id, None);
        crate::log_info!("实例 {id} 已就绪：{rurl}");
        self.emit_r(id, S::Running, local, Some(rurl), Some(prof.into()));
        true
    }
    async fn reconcile_remote_exit(&self, id: &str, exp: &RemoteRun) -> bool {
        let Ok(Some((inst, host))) = current_instance(self.1, id) else {
            return false;
        };
        let (kill, fixed, prof, gone) = {
            let r = self.1.run().await;
            let Some(e) = r.get(id) else { return false };
            let Some(g) = e.remote.as_ref().filter(|r| r.same(exp)) else {
                return false;
            };
            (e.kill.clone(), e.fixed_port, e.profile.clone(), g.clone())
        };
        let mut binding = inst.clone();
        binding.port = fixed;
        let probe = await_remote_successor(self.1, &binding, &host, &gone).await;
        let Ok(commit) = lock_lifecycle(self.1).await else {
            return false;
        };
        let cur = {
            let r = self.1.run().await;
            let Some(e) = r.get(id).filter(|e| Arc::ptr_eq(&e.kill, &kill)) else {
                return false;
            };
            e.remote.as_ref().and_then(|r| r.remote_url.clone())
        };
        if !same_remote_binding(self.1, &inst, &host) || cur != gone.remote_url {
            return true;
        }
        match probe {
            Ok(Some((pid, st, rurl))) => {
                let mut run = RemoteRun {
                    pid,
                    started_at: st,
                    remote_url: rurl,
                    ..gone.clone()
                };
                if register_remote_adoption(self.1, &binding, &prof, &mut run, Some(gone.pid)).await
                {
                    drop(commit);
                    warn_save_rec(self.1, id, &prof, &run, run.remote_url.as_deref(), &gone).await;
                    self.finish_remote_adoption(id, &prof, run, true).await;
                    return false;
                }
            }
            Ok(None) => {}
            Err(r) => {
                self.host(&host.id, Some(r));
                self.emit_r(id, S::Unreachable, None, gone.remote_url, Some(prof));
                return true;
            }
        }
        let removed = self.1.run().await.remove(id).and_then(|e| e.remote);
        forget_url(&self.1.data_dir, id);
        let (tgt, pid) = (&gone.host.target, gone.pid);
        crate::log_info!("实例 {id} 在「{tgt}」上已退出（pid {pid}）");
        self.emit_s(id, S::Exited, Some(prof));
        drop(commit);
        crate::tray::rebuild_tray_menu(self.0).await;
        if let Some(run) = removed {
            warn_mutate_recs(
                self.1,
                &run,
                None,
                &format!("实例 {id} 的远端运行记录没能清掉"),
                |m| m.get(id).is_some_and(|e| rec_matches(e, &run)) && m.remove(id).is_some(),
            )
            .await;
            if !self.1.run().await.contains_key(id) {
                if let Some(u) = run.remote_url.as_deref() {
                    crate::tunnel::withdraw(self.1, &run.host_id, u).await;
                }
            }
        }
        false
    }
    async fn start_remote(
        &self,
        cfg: &Config,
        host: &Host,
        inst: &DshInstance,
        ver: &DshVersion,
        prof: &str,
    ) -> Res<()> {
        let ((rh, dd), dn, id) = (
            remote_parts(host, &self.1.data_dir)?,
            &host.display_name,
            &inst.id,
        );
        let plan = crate::launch_address::resolve_plan_for_instance(
            self.1,
            host,
            inst,
            prof,
            cfg.home_path(&inst.home_id),
        )
        .await?;
        let addr_custom = plan.is_custom();
        let rem_port = addr_custom
            .then(|| plan.listen_port(inst.port))
            .filter(|p| *p > 0)
            .or(inst.port);
        if let Some(p) = rem_port {
            check_fixed_port(self.1, id, Some(&rh.target), p).await?;
        }
        self.emit_s(id, S::Starting, Some(prof.into()));
        let res = async {
            match check_remote(self.1, inst, host, false).await {
                Verdict::Running(pid, st, url, rp) => {
                    self.host(&host.id, None);
                    let mut run = RemoteRun::of(host, rh, dd, id, pid, st);
                    run.remote_url = url;
                    if register_remote_adoption(self.1, inst, &rp, &mut run, None).await {
                        self.finish_remote_adoption(id, &rp, run, false).await;
                        return Ok(());
                    }
                    let p = inst.port.unwrap_or(0);
                    bail!("端口 {p} 的 DSH 进程已由另一个实例管理，请修改实例端口");
                }
                Verdict::Occupied(pid, cmd) => {
                    self.host(&host.id, None);
                    let p = inst.port.unwrap_or(0);
                    let ps = pid.map_or_else(|| "未知".into(), |x| x.to_string());
                    let cs = if cmd.is_empty() { "未知进程" } else { &cmd };
                    bail!("端口 {p} 在「{dn}」上已被其他进程占用（pid {ps}，{cs}），请先释放该端口或修改实例端口");
                }
                Verdict::Owned(r) => { self.host(&host.id, None); return Err(r); }
                Verdict::Stopped => self.host(&host.id, None),
                Verdict::Unreachable(r) => {
                    self.host(&host.id, Some(r.clone()));
                    bail!("无法确认「{dn}」上的端口状态，已停止启动：{r}");
                }
            }
            let resolved = if addr_custom {
                Some(plan.clone())
            } else {
                None
            };
            let (run, offset) = spawn_remote_instance_with(self.1, cfg, host, inst, ver, prof, resolved.as_ref()).await?;
            crate::log_info!("实例 {id} 已在「{dn}」上拉起（pid {}，profile: {prof}）", run.pid);
            let mut e = RunningInstance::new(&inst.home_id, prof, inst.port);
            if addr_custom && rem_port.is_some() { e.fixed_port = rem_port; }
            e.remote = Some(run.clone());
            if let Err(e) = self.register_running(id, e).await {
                crate::log_warn!("实例 {id} 在「{dn}」上已拉起，但登记运行状态失败：{e}");
                return Err(e);
            }
            follow_remote(self.0, id, prof, run, offset);
            Ok(())
        }.await;
        if let Err(e) = &res {
            let st = if self.1.host_unreachable_reason(&host.id).is_some() {
                S::Unreachable
            } else {
                S::Stopped
            };
            crate::log_warn!("实例 {id} 启动失败：{e}");
            self.emit_s(id, st, Some(prof.into()));
        }
        res
    }
    async fn start_local(
        &self,
        cfg: &Config,
        inst: &DshInstance,
        ver: &DshVersion,
        prof: &str,
    ) -> Res<()> {
        let (id, bin, vv) = (&inst.id, version_bin(&ver.dir), &ver.version);
        let bd = bin.display();
        ensure!(
            version_bin_ready(&ver.dir),
            "版本 {vv} 安装不完整（缺少 {bd}），请重新安装"
        );
        let home = cfg.home_path(&inst.home_id);
        let web_base = local_web_port(home, prof, inst.port)?;
        let plan = if web_base.is_some() {
            crate::launch_address::resolve_plan_for_instance(
                self.1,
                &Host::local(),
                inst,
                prof,
                None,
            )
            .await?
        } else {
            crate::launch_address::plan_for_selection(
                &crate::launch_address::LaunchAddressSelection::Default,
                0,
                None,
            )?
        };
        let addr_custom = plan.is_custom();
        let bind_ip = plan_bind_ip(&plan);
        let plan_port = plan.listen_port(inst.port);
        if let Some(ip) = bind_ip {
            if !port_free_on(ip, 0) {
                bail!("无法在本机绑定所选监听地址 {ip}：请确认本机网卡或 Tailscale 接口已启用并拥有该地址");
            }
        }
        let web_port = if addr_custom {
            Some(plan_port)
        } else {
            web_base
        };
        let port_for_bind = web_port.unwrap_or(0);
        let pinned = if addr_custom && port_for_bind != 0 {
            let ip = bind_ip.unwrap_or(IpAddr::from([127, 0, 0, 1]));
            Some(local_web_addr(home, prof, port_for_bind, Some(ip))?)
        } else {
            inst.port
                .filter(|_| web_port.is_some())
                .map(|p| local_web_addr(home, prof, p, None))
                .transpose()?
        };
        if let Some(addr) = pinned {
            check_fixed_port(self.1, id, None, addr.port()).await?;
            match TcpListener::bind(addr) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::AddrInUse => {
                    if !addr_custom {
                        return self.adopt_occupied_local(inst, prof, addr).await;
                    }
                    bail!("本机监听地址 {addr} 已被占用，请修改端口后重试");
                }
                Err(e) => bail!("无法确认端口状态（{addr}）：{e}"),
            }
        } else if addr_custom {
            check_fixed_port(self.1, id, None, plan_port).await?;
        }
        if let (Some(h), Some(port)) = (home, web_port) {
            if let Err(e) = profile::assert_profile_lan_bind_port(h, prof, port) {
                if let Some(a) = pinned {
                    bail!("无法确认端口状态（{a}）：{e}");
                }
                crate::log_warn!("实例 {id} 启动前同步 Profile 端口失败：{e}");
            }
        }
        if let Some(h) = home {
            match profile_dir(h, prof) {
                Ok(dir) => {
                    let store = crate::plugins::profile_store_target(
                        &dir,
                        &crate::runtime::store_dir(&self.1.data_dir),
                    );
                    let d = dir.display();
                    if let Err(e) = crate::plugins::ensure_profile_store_pin(&dir, &store) {
                        crate::log_warn!("固定 profile pnpm store 失败（{d}）: {e}");
                    }
                    if let Err(e) = crate::plugins::ensure_profile_npmrc(&dir) {
                        crate::log_warn!("固定 profile peer 策略失败（{d}）: {e}");
                    }
                }
                Err(e) => crate::log_warn!("解析 profile 目录失败，跳过 store 固定: {e}"),
            }
        }
        let node = crate::runtime::node_for_spawn_checked_for(self.1, None).await?;
        let (shost, spub, strust) = crate::launch::web_app_addr_flag_support(&ver.dir);
        let mut launch_args = build_launch_args(&plan, shost, spub, strust);
        if launch_args.bind_host.is_some() {
            let patch_raw = home
                .and_then(|h| profile_dir(h, prof).ok())
                .and_then(|d| fs::read_to_string(d.join("cordis.patch.yml")).ok());
            if profile::patch_has_webserver_host(&patch_raw.unwrap_or_default()) {
                let dir = self.1.data_dir.join("run");
                fs::create_dir_all(&dir).map_err(err("创建运行配置目录失败"))?;
                let pf = dir.join(format!("launch-{id}.patch.yml"));
                fs::write(
                    &pf,
                    crate::launch::address_overlay_yaml(
                        launch_args.bind_host.as_deref().unwrap_or(""),
                        port_for_bind,
                    ),
                )
                .map_err(err("写入监听地址配置文件失败"))?;
                launch_args.patch_file = Some(pstr(&pf));
            } else {
                launch_args.patch_file = None;
            }
        } else {
            launch_args.patch_file = None;
        }
        let mut cmd =
            crate::launch::instance_command(&node, &ver.dir, prof, web_port, Some(&launch_args))?;
        for (k, v) in build_env(cfg, id)? {
            cmd.env(k, v);
        }
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let log = Mutex::new(open_local_log(&self.1.data_dir, id)?);
        let mut child = cmd.spawn().map_err(err("启动进程失败"))?;
        let lpid = child.id().map(|p| p as i32);
        let launched = lpid.and_then(|p| proc_start(p).map(|t| (p, t)));
        crate::log_info!("实例 {id} 进程已拉起（profile: {prof}）");
        let (stdout, stderr, kill) = (
            child.stdout.take(),
            child.stderr.take(),
            Arc::new(Notify::new()),
        );
        self.emit_s(id, S::Starting, Some(prof.into()));
        let mut entry = RunningInstance::new(
            &inst.home_id,
            prof,
            pinned
                .map(|a| a.port())
                .or(if addr_custom { web_port } else { None }),
        );
        (entry.local_pid, entry.local_started_at, entry.kill) =
            (lpid, launched.map(|(_, t)| t), kill.clone());
        entry.access_host = plan.access_host.clone();
        if addr_custom {
            entry.fixed_port = Some(port_for_bind);
        }
        if let Err(e) = self.register_running(id, entry).await {
            let _ = child.kill().await;
            let _ = child.wait().await;
            self.emit_s(id, S::Stopped, Some(prof.into()));
            return Err(e);
        }
        let (wapp, wid, wprof, winst) =
            (self.0.clone(), id.clone(), prof.to_string(), inst.clone());
        tauri::async_runtime::spawn(async move {
            let st = wapp.state::<AppState>();
            let wctx = Ctx(&wapp, &st);
            let out = wctx.read_local_output(
                &wid,
                &kill,
                &wprof,
                &log,
                (stdout, stderr),
                pinned,
                launched,
                if addr_custom {
                    Some(plan.clone())
                } else {
                    None
                },
            );
            tokio::pin!(out);
            let mut done = false;
            let (code, stopped, conflict) = loop {
                tokio::select! {
                    biased;
                    _ = kill.notified() => {
                        let _ = child.start_kill();
                        break (child.wait().await.ok().and_then(|s| s.code()), true, None);
                    }
                    c = &mut out, if !done => {
                        done = true;
                        if c.is_some() {
                            let _ = child.start_kill();
                            break (child.wait().await.ok().and_then(|s| s.code()), false, c);
                        }
                    }
                    s = child.wait() => break (s.ok().and_then(|s| s.code()), false, None),
                }
            };
            let dr = if done || stopped {
                None
            } else {
                timeout(ms(250), &mut out).await.ok().flatten()
            };
            let conflict = conflict.or(dr).filter(|_| !stopped);
            if let Some(a) = conflict {
                let o = probe_local_owner(a.port(), Some(a), true).await;
                let msg = format!("DSH 监听失败。{}", local_occupied_msg(a, o.as_ref()));
                wctx.report_local_port(&wid, &msg).await;
            }
            let sp = pinned.filter(|_| !stopped && conflict.is_none());
            let ev = st_of(
                &wid,
                if stopped { S::Stopped } else { S::Exited },
                None,
                None,
                Some(wprof.clone()),
                code,
            );
            let obs = wctx.unregister_local(&wid, &kill, ev, sp.is_some()).await;
            if stopped {
                crate::log_info!("实例 {wid} 已停止（exit code: {code:?}）");
            } else {
                crate::log_warn!("实例 {wid} 意外退出（exit code: {code:?}）");
                if let (Some(a), Some(obs)) = (sp, obs) {
                    recover_local_successor(&wapp, &st, &winst, &wprof, a.port(), obs).await;
                }
            }
        });
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    async fn read_local_output(
        &self,
        id: &str,
        kill: &Arc<Notify>,
        prof: &str,
        log: &Mutex<File>,
        (stdout, stderr): (
            Option<tokio::process::ChildStdout>,
            Option<tokio::process::ChildStderr>,
        ),
        addr: Option<SocketAddr>,
        launched: Option<(i32, u64)>,
        custom_plan: Option<crate::launch_address::AddressPlan>,
    ) -> Option<SocketAddr> {
        let (mut out, mut err, mut ready) = (
            stdout.map(|p| BufReader::new(p).lines()),
            stderr.map(|p| BufReader::new(p).lines()),
            false,
        );
        while out.is_some() || err.is_some() {
            let (is_out, line) = tokio::select! {
                l = async { out.as_mut().unwrap().next_line().await }, if out.is_some() => (true, l),
                l = async { err.as_mut().unwrap().next_line().await }, if err.is_some() => (false, l),
            };
            let Ok(Some(line)) = line else {
                if is_out {
                    out = None;
                } else {
                    err = None;
                }
                continue;
            };
            log_line(log, &line).await;
            if let Some(a) = addr.filter(|a| {
                !ready
                    && line
                        .split_once("listen EADDRINUSE: address already in use ")
                        .and_then(|(_, t)| t.split_whitespace().next())
                        .is_some_and(|r| {
                            r.parse::<SocketAddr>().ok() == Some(*a)
                                || r == format!("{}:{}", a.ip(), a.port())
                        })
            }) {
                return Some(a);
            }
            if let (true, Some(lp), Some(cap)) = (is_out, launched, URL_RE.captures(&line)) {
                let raw_u = &cap[1];
                let (check_u, check_a, display_u) = if let Some(cp) = custom_plan.as_ref() {
                    let p = port_of_url(raw_u).unwrap_or_else(|| cp.listen_port(None));
                    let ip = cp
                        .bind_host
                        .as_deref()
                        .and_then(|h| h.parse().ok())
                        .unwrap_or(IpAddr::from([127, 0, 0, 1]));
                    let hp = if ip.is_ipv6() {
                        format!("[{ip}]")
                    } else {
                        ip.to_string()
                    };
                    let local_root = format!("http://{hp}:{p}/");
                    let local_tok = token_of(raw_u)
                        .map(|t| format!("{local_root}?token={t}"))
                        .unwrap_or(local_root);
                    let sock = cp
                        .bind_host
                        .as_deref()
                        .and_then(|h| h.parse().ok())
                        .map(|ip| SocketAddr::new(ip, p));
                    (local_tok, sock, cp.format_url(raw_u))
                } else {
                    ((*raw_u).to_string(), addr, (*raw_u).to_string())
                };
                if verify_local_ready(&check_u, check_a, lp).await.is_some() {
                    let u = display_u;
                    let mut r = self.1.run().await;
                    let e = r
                        .get_mut(id)
                        .filter(|e| e.remote.is_none() && Arc::ptr_eq(&e.kill, kill))?;
                    e.url = Some(u.clone());
                    remember_url(&self.1.data_dir, id, &u, prof);
                    crate::log_info!("实例 {id} 已就绪");
                    self.emit_r(id, S::Running, Some(u), None, Some(prof.into()));
                    ready = true;
                }
            }
        }
        None
    }
    async fn start_locked(&self, id: &str, prof: &str) -> Res<()> {
        self.1.lifecycle.invalidate(id);
        ensure!(!self.1.run().await.contains_key(id), "实例已在运行");
        let cfg = self.1.cfg().clone();
        let inst = cfg.inst(id)?.clone();
        let ver = cfg
            .versions
            .iter()
            .find(|v| v.id == inst.version_id)
            .ok_or("实例引用的 DSH 版本未安装")?;
        let host = resolve_host(&cfg, Some(&inst.host_id))?.clone();
        if host.builtin {
            self.start_local(&cfg, &inst, ver, prof).await?;
        } else {
            self.start_remote(&cfg, &host, &inst, ver, prof).await?;
        }
        let actual = self
            .1
            .run()
            .await
            .get(id)
            .map_or_else(|| prof.to_string(), |e| e.profile.clone());
        self.1.commit(|c| {
            if let Some(i) = c.instances.iter_mut().find(|i| i.id == id) {
                i.last_profile = Some(actual);
            }
            Ok(())
        })
    }
    async fn stop_locked(&self, id: &str) -> Res<()> {
        self.1.lifecycle.invalidate(id);
        let snap = self.1.run().await.get(id).map(|e| {
            (
                e.kill.clone(),
                e.adopted,
                e.remote.clone(),
                e.profile.clone(),
                e.fixed_port,
            )
        });
        let Some((kill, adopted, remote, prof, fixed)) = snap else {
            if let Some((inst, host)) = current_instance(self.1, id)? {
                if host.builtin {
                    if let Some(p) = local_stop_port(self.1, &inst) {
                        confirm_local_stopped(self.1, id, p).await?;
                    }
                    forget_url(&self.1.data_dir, id);
                } else {
                    match remote_stop_candidate(self.1, &inst, &host).await {
                        Ok(Some((run, p))) => {
                            return self.stop_remote_locked(id, &run, p, inst.port, false).await
                        }
                        Ok(None) => {
                            self.host(&host.id, None);
                            self.clear_scan(&host.id);
                        }
                        Err((true, r)) => {
                            self.clear_scan(&host.id);
                            self.unreach(&inst, &host, r.clone());
                            return Err(r);
                        }
                        Err((false, r)) => {
                            self.host(&host.id, None);
                            return Err(r);
                        }
                    }
                }
            }
            self.emit_s(id, S::Stopped, None);
            return Ok(());
        };
        if let Some(run) = remote {
            return self.stop_remote_locked(id, &run, prof, fixed, true).await;
        }
        let st = st_of(id, S::Stopped, None, None, Some(prof), None);
        if let Some(pid) = adopted {
            let Some(t0) = signal_local_adoption(self.1, id, pid)? else {
                let _ = self.unregister_local(id, &kill, st, false).await;
                return Ok(());
            };
            ensure!(
                poll_until(100, ms(100), || async { local_gone(pid, t0) }).await,
                "停止实例超时（外部进程未响应终止信号）"
            );
            let _ = self.unregister_local(id, &kill, st, false).await;
            return Ok(());
        }
        kill.notify_one();
        ensure!(
            poll_until(100, ms(100), || async {
                !self.1.run().await.contains_key(id)
            })
            .await,
            "停止实例超时（进程未响应终止信号）"
        );
        self.1.lifecycle.invalidate(id);
        Ok(())
    }
    async fn stop_remote_locked(
        &self,
        id: &str,
        run: &RemoteRun,
        prof: String,
        fixed: Option<u16>,
        tracked: bool,
    ) -> Res<()> {
        let fail = |un: bool, r: String| {
            if un {
                self.host(&run.host_id, Some(r.clone()));
                self.emit_r(
                    id,
                    S::Unreachable,
                    None,
                    run.remote_url.clone(),
                    Some(prof.clone()),
                );
            } else {
                self.host(&run.host_id, None);
            }
            Err(r)
        };
        if tracked {
            let (_, recs) = match read_recs(self.1, &run.host, &run.data_dir).await {
                Ok(r) => r,
                Err(r) => return fail(true, r),
            };
            if let Some(r) = rec_owner(&recs, id, run.pid, run.started_at) {
                return fail(false, r);
            }
        }
        match stop_remote_run(self.1, run).await {
            RemoteStop::Stopped => {}
            RemoteStop::Reused(r) => crate::log_warn!("实例 {id} 原进程已退出：{r}"),
            RemoteStop::Unreachable(r) => return fail(true, r),
            RemoteStop::NotSignalled(r) | RemoteStop::StillRunning(r) => return fail(false, r),
        }
        let mut pids = vec![run.pid];
        match stop_remote_replacements(self.1, id, run, fixed).await {
            Ok(repl) => pids.extend(repl),
            Err((u, r)) => return fail(u, r),
        }
        if tracked {
            if drop_remote_entry(self.1, id, &pids).await {
                self.emit_s(id, S::Stopped, Some(prof));
                crate::tray::rebuild_tray_menu(self.0).await;
            } else if self.1.run().await.contains_key(id) {
                bail!(
                    "实例「{id}」在停止过程中被 DSH 重启了，新的进程仍在运行；请再点一次「停止」"
                );
            }
        } else {
            mutate_recs(self.1, run, None, |m| m.remove(id).is_some()).await?;
            self.emit_s(id, S::Stopped, Some(prof));
        }
        self.host(&run.host_id, None);
        self.clear_scan(&run.host_id);
        Ok(())
    }
}
fn follow_remote<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    prof: &str,
    run: RemoteRun,
    mut off: u64,
) {
    let (app, id, prof) = (app.clone(), id.to_string(), prof.to_string());
    tauri::async_runtime::spawn(async move {
        let (mut pend, mut ann, mut last) = (String::new(), false, None);
        loop {
            let s = app.state::<AppState>();
            let ctx = Ctx(&app, &s);
            if !remote_matches(&s, &id, &run).await {
                return;
            }
            let read = read_remote_log(&s, &id, &run, off, &mut pend).await;
            let need = read.is_err()
                || (last == Some(S::Unreachable)
                    && read
                        .as_ref()
                        .is_ok_and(|(_, u, alive)| *alive && u.is_none()));
            if !ann && need {
                match ctx.check_follow_proc(&id, &run, &mut last).await {
                    Some(true) => {
                        if !ctx.reconcile_remote_exit(&id, &run).await {
                            return;
                        }
                        sleep(s_dur(60)).await;
                        continue;
                    }
                    Some(false) => {}
                    None => return,
                }
            }
            let (next_off, url, alive) = match read {
                Ok(r) => r,
                Err(e) => {
                    crate::log_warn!("实例 {id} 的远端日志暂时读不到：{e}");
                    sleep(s_dur(5)).await;
                    continue;
                }
            };
            off = next_off;
            if let Some(rurl) = url.filter(|_| !ann) {
                ann = true;
                if !ctx.publish_remote_ready(&id, &prof, &run, rurl).await {
                    return;
                }
            }
            if !alive {
                if ctx.reconcile_remote_exit(&id, &run).await {
                    sleep(s_dur(60)).await;
                    continue;
                }
                return;
            }
        }
    });
}
fn watch_remote<R: Runtime>(app: &AppHandle<R>, id: &str, prof: &str, run: RemoteRun) {
    let (app, id, prof) = (app.clone(), id.to_string(), prof.to_string());
    tauri::async_runtime::spawn(async move {
        let (mut wait, mut lost) = (s_dur(10), false);
        loop {
            sleep(wait).await;
            let s = app.state::<AppState>();
            let ctx = Ctx(&app, &s);
            if !remote_matches(&s, &id, &run).await {
                return;
            }
            let Some(_mon) = s.monitor_host(&run.host_id) else {
                continue;
            };
            let alive = s.rem(&run.host).alive(run.pid).await;
            if matches!(alive, Ok(false)) {
                if !ctx.reconcile_remote_exit(&id, &run).await {
                    return;
                }
                (wait, lost) = (s_dur(60), true);
                continue;
            }
            let Ok(_lc) = lock_lifecycle(&s).await else {
                return;
            };
            let Some(cur) = s
                .run()
                .await
                .get(&id)
                .and_then(|e| e.remote.clone())
                .filter(|c| c.same(&run))
            else {
                return;
            };
            match alive {
                Ok(_) => {
                    ctx.host(&run.host_id, None);
                    if lost {
                        lost = false;
                        ctx.emit_addr_found(&id, &cur).await;
                    }
                }
                Err(e) => {
                    let tgt = &run.host.target;
                    crate::log_warn!("实例 {id} 的远端进程暂时问不到（{tgt}）：{e}");
                    lost = true;
                    ctx.host(&run.host_id, Some(format!("读取远端实例状态失败：{e}")));
                    ctx.emit_r(
                        &id,
                        S::Unreachable,
                        None,
                        cur.remote_url,
                        Some(prof.clone()),
                    );
                }
            }
            wait = s_dur(10);
        }
    });
}
fn recover_local_successor<'a, R: Runtime>(
    app: &'a AppHandle<R>,
    s: &'a State<'_, AppState>,
    prev: &'a DshInstance,
    prof: &'a str,
    port: u16,
    obs: Arc<()>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        let (dl, ctx) = (tokio::time::Instant::now() + s_dur(5), Ctx(app, s));
        loop {
            tokio::time::sleep_until(dl.min(tokio::time::Instant::now() + ms(500))).await;
            let Ok(_lc) = lock_lifecycle(s).await else {
                return;
            };
            let addr = {
                let c = s.cfg();
                let same = c.instances.iter().any(|i| {
                    (&i.id, &i.host_id, &i.home_id, &i.version_id, i.port)
                        == (
                            &prev.id,
                            &prev.host_id,
                            &prev.home_id,
                            &prev.version_id,
                            prev.port,
                        )
                });
                if !same {
                    return;
                }
                local_web_addr(c.home_path(&prev.home_id), prof, port, None)
            };
            if !s.lifecycle.still_observing(&prev.id, &obs) || s.run().await.contains_key(&prev.id)
            {
                return;
            }
            let out = match addr {
                Ok(a) => match TcpListener::bind(a) {
                    Ok(_) => format!("本机端口 {a} 当前空闲，可手动启动实例"),
                    Err(e) if e.kind() == ErrorKind::AddrInUse => {
                        match ctx.adopt_occupied_local(prev, prof, a).await {
                            Ok(()) => return,
                            Err(m) => m,
                        }
                    }
                    Err(e) => format!("无法确认端口状态（{a}）：{e}"),
                },
                Err(e) => e,
            };
            if tokio::time::Instant::now() >= dl {
                forget_url(&s.data_dir, &prev.id);
                ctx.report_local_port(&prev.id, &format!("原进程已退出，{out}"))
                    .await;
                return;
            }
        }
    })
}
pub async fn adopt_surviving_instances<R: Runtime>(app: &AppHandle<R>) {
    let s = app.state::<AppState>();
    let Ok(_lc) = lock_lifecycle(&s).await else {
        return;
    };
    let ctx = Ctx(app, &s);
    let cands: Vec<_> = {
        let c = s.cfg();
        c.instances
            .iter()
            .filter(|i| is_local(&i.host_id))
            .filter_map(|i| {
                let rem = recall(&s.data_dir, &i.id, "url");
                if i.port.is_none() && rem.is_none() {
                    return None;
                }
                let prof = inst_prof(i, recall(&s.data_dir, &i.id, "profile"));
                let fixed = i
                    .port
                    .map(|p| local_web_addr(c.home_path(&i.home_id), &prof, p, None))
                    .transpose()
                    .ok()?;
                Some((i.clone(), prof, fixed, rem))
            })
            .collect()
    };
    for (inst, prof, fixed, rem) in cands {
        if let Some(a) = fixed {
            if matches!(TcpListener::bind(a), Err(e) if e.kind() == ErrorKind::AddrInUse) {
                let _ = ctx.adopt_occupied_local(&inst, &prof, a).await;
            }
        } else if let Some(raw) = rem {
            let Some((u, ca)) = resolve_web_url(&raw).await else {
                continue;
            };
            let Some(port) = u.port_or_known_default() else {
                continue;
            };
            let Some(ls) = local_listeners(port).await else {
                continue;
            };
            let Some(addrs) = verified_addrs(&u, &ca, &ls, |_| true) else {
                continue;
            };
            let pids = dedup_pids(
                ls.into_iter()
                    .filter(|&l| addrs.iter().any(|&a| serves(l, a))),
            );
            let [pid] = pids.as_slice() else { continue };
            let _ = ctx
                .adopt_external(&inst, &prof, addrs[0], local_port_owner(*pid).await)
                .await;
        }
    }
}
pub(crate) async fn settle_remote_instance<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    inst: &DshInstance,
    host: &Host,
) -> S {
    let ctx = Ctx(app, s);
    let Ok(obs_lc) = lock_lifecycle(s).await else {
        return S::Starting;
    };
    let Some((inst, host)) = current_instance(s, &inst.id)
        .ok()
        .flatten()
        .filter(|(_, h)| !h.builtin && h.id == host.id)
    else {
        return S::Stopped;
    };
    {
        let r = s.run().await;
        if let Some(e) = r.get(&inst.id) {
            if let Some(run) = e.remote.as_ref().filter(|x| x.remote_url.is_none()) {
                let (run, prof) = (run.clone(), e.profile.clone());
                drop((r, obs_lc));
                ctx.repair_and_emit(&inst.id, &prof, &run).await;
                return S::Running;
            }
            let st = running_status(s, &inst.id, e);
            ctx.emit_st(&st);
            return st.state;
        }
    }
    let tok = s.lifecycle.observe(&inst.id);
    drop(obs_lc);
    let verdict = check_remote(s, &inst, &host, false).await;
    let Ok(commit) = lock_lifecycle(s).await else {
        return S::Starting;
    };
    if s.run().await.contains_key(&inst.id) {
        return S::Running;
    }
    if !s.lifecycle.still_observing(&inst.id, &tok) || !same_remote_binding(s, &inst, &host) {
        return S::Starting;
    }
    ctx.clear_scan(&host.id);
    let (rh, dd) = match remote_parts(&host, &s.data_dir) {
        Ok(p) => p,
        Err(r) => return ctx.unreach(&inst, &host, r),
    };
    match verdict {
        Verdict::Running(pid, st, url, prof) => {
            ctx.host(&host.id, None);
            let mut run = RemoteRun::of(&host, rh, dd, &inst.id, pid, st);
            run.remote_url = url;
            if !register_remote_adoption(s, &inst, &prof, &mut run, None).await {
                ctx.emit_s(&inst.id, S::Stopped, prof_hint(&inst));
                return S::Stopped;
            }
            drop(commit);
            ctx.finish_remote_adoption(&inst.id, &prof, run, true).await;
            S::Running
        }
        Verdict::Stopped | Verdict::Occupied(_, _) | Verdict::Owned(_) => {
            ctx.host(&host.id, None);
            ctx.emit_s(&inst.id, S::Stopped, prof_hint(&inst));
            S::Stopped
        }
        Verdict::Unreachable(r) => ctx.unreach(&inst, &host, r),
    }
}
pub fn begin_remote_scan(s: &AppState) {
    let ids: Vec<_> = s
        .cfg()
        .hosts
        .iter()
        .filter(|h| !h.builtin)
        .map(|h| h.id.clone())
        .collect();
    let mut p = s.remote_scan.lock().unwrap();
    p.clear();
    p.extend(ids);
}
pub async fn adopt_surviving_remote_instances<R: Runtime>(app: &AppHandle<R>) {
    scan_remote_instances(app).await;
}
pub async fn watch_remote_instances<R: Runtime>(app: &AppHandle<R>) {
    loop {
        sleep(s_dur(60)).await;
        scan_remote_instances(app).await;
    }
}
async fn scan_remote_instances<R: Runtime>(app: &AppHandle<R>) {
    let _g = REMOTE_SCAN_LOCK.lock().await;
    let hosts = app.state::<AppState>().cfg().hosts.clone();
    let tasks: Vec<_> = hosts
        .into_iter()
        .filter(|h| !h.builtin)
        .map(|h| {
            let a = app.clone();
            tauri::async_runtime::spawn(async move { scan_remote_host(&a, &h.id).await })
        })
        .collect();
    for t in tasks {
        let _ = t.await;
    }
}
pub(crate) async fn scan_remote_host<R: Runtime>(app: &AppHandle<R>, id: &str) {
    let s = app.state::<AppState>();
    let Some(_mon) = s.monitor_host(id) else {
        s.remote_scan.lock().unwrap().remove(id);
        return;
    };
    let (host, insts) = {
        let c = s.cfg();
        let Ok(h) = resolve_host(&c, Some(id)) else {
            return;
        };
        (
            h.clone(),
            c.instances
                .iter()
                .filter(|i| i.host_id == id)
                .cloned()
                .collect::<Vec<_>>(),
        )
    };
    for inst in &insts {
        if s.run()
            .await
            .get(&inst.id)
            .is_some_and(|e| e.remote.as_ref().is_none_or(|r| r.remote_url.is_none()))
        {
            continue;
        }
        if settle_remote_instance(app, &s, inst, &host).await == S::Unreachable {
            break;
        }
    }
    s.remote_scan.lock().unwrap().remove(id);
}
pub async fn start_instance_process<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    id: &str,
    prof: &str,
) -> Res<()> {
    let _lc = lock_lifecycle(s).await?;
    Ctx(app, s).start_locked(id, prof).await
}
pub async fn stop_instance_process<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    id: &str,
) -> Res<()> {
    let _lc = lock_lifecycle(s).await?;
    Ctx(app, s).stop_locked(id).await
}
pub(crate) async fn stop_instance_for_removal<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    hid: &str,
    id: &str,
) -> Res<()> {
    let (inst, host) = current_instance(s, id)?.ok_or("实例不存在")?;
    ensure!(host.id == hid, "实例不属于该主机");
    let lp = if host.builtin {
        s.run().await.get(id).and_then(|e| {
            e.fixed_port
                .or_else(|| e.url.as_deref().and_then(port_of_url))
                .or_else(|| local_stop_port(s, &inst))
        })
    } else {
        None
    };
    Ctx(app, s).stop_locked(id).await?;
    if let Some(p) = lp {
        confirm_local_stopped(s, id, p).await?;
    }
    Ok(())
}
pub async fn restart_instance_process<R: Runtime>(
    app: &AppHandle<R>,
    s: &State<'_, AppState>,
    id: &str,
) -> Res<()> {
    let _lc = lock_lifecycle(s).await?;
    let prof = s
        .run()
        .await
        .get(id)
        .map(|r| r.profile.clone())
        .ok_or("实例未在运行")?;
    let ctx = Ctx(app, s);
    ctx.stop_locked(id).await?;
    ctx.start_locked(id, &prof).await
}
pub(crate) async fn kill_all(s: &AppState) {
    let _lc = s.lifecycle.gate.lock().await;
    let adopted: Vec<(i32, u64)> = s
        .run()
        .await
        .iter()
        .filter(|(_, e)| e.remote.is_none())
        .filter_map(|(id, e)| {
            if let Some(pid) = e.adopted {
                match signal_local_adoption(s, id, pid) {
                    Ok(t) => t.map(|t| (pid, t)),
                    Err(r) => {
                        crate::log_warn!("退出时无法停止实例 {id}：{r}");
                        None
                    }
                }
            } else {
                e.kill.notify_one();
                None
            }
        })
        .collect();
    let done = poll_until(100, ms(100), || async {
        !s.run()
            .await
            .values()
            .any(|e| e.remote.is_none() && e.adopted.is_none())
            && adopted.iter().all(|&(p, t)| local_gone(p, t))
    })
    .await;
    if !done {
        crate::log_warn!("退出前等待本机实例停止超时");
    }
    s.lifecycle.shutdown_finished.store(true, Ordering::Release);
}
pub async fn list_statuses(s: &AppState) -> Vec<InstanceStatus> {
    let (insts, pend) = (
        s.cfg().instances.clone(),
        s.remote_scan.lock().unwrap().clone(),
    );
    let run = s.run().await;
    let mut out: Vec<_> = run
        .iter()
        .filter(|(id, _)| insts.iter().any(|i| &i.id == *id))
        .map(|(id, e)| running_status(s, id, e))
        .collect();
    for i in insts {
        if is_local(&i.host_id) || run.contains_key(&i.id) {
            continue;
        }
        let st = if pend.contains(&i.host_id) {
            Some(S::Starting)
        } else if s.host_unreachable_reason(&i.host_id).is_some() {
            Some(S::Unreachable)
        } else {
            None
        };
        if let Some(st) = st {
            out.push(st_of(&i.id, st, None, None, prof_hint(&i), None));
        }
    }
    out
}
impl RunningEntry {
    pub(crate) async fn reachable_url(&self, s: &AppState) -> Res<String> {
        resolve_running_url(s, &self.id, Some(&self.identity)).await
    }
    pub(crate) async fn check_url(&self, s: &AppState, url: &str) -> Res<()> {
        let ok =
            s.run().await.get(&self.id).is_some_and(|e| {
                Arc::ptr_eq(&e.kill, &self.identity) && e.url.as_deref() == Some(url)
            });
        ensure!(ok, "{PLUGIN_RUN_CHANGED}");
        Ok(())
    }
}
pub(crate) async fn ensure_instance_rebindable_for(s: &AppState, id: &str, field: &str) -> Res<()> {
    let (inst, host) = current_instance(s, id)?.ok_or("实例不存在")?;
    let stop = || Err(format!("请先停止实例，再更改 {field}。"));
    if s.run().await.contains_key(id) {
        return stop();
    }
    if !host.builtin {
        return match remote_stop_candidate(s, &inst, &host).await {
            Ok(Some(_)) => stop(),
            Ok(None) => Ok(()),
            Err((_, r)) => Err(r),
        };
    }
    if let Some(p) = local_stop_port(s, &inst) {
        if let Some(ls) = local_listeners(p).await {
            let run = s.run().await;
            let other_pids: Vec<i32> = dedup_pids(ls.into_iter())
                .into_iter()
                .filter(|&pid| !local_pid_owned_elsewhere(&run, id, pid))
                .collect();
            drop(run);
            for pid in other_pids {
                let o = local_port_owner(pid).await;
                if looks_like_dsh(&o.1, &o.2) {
                    return stop();
                }
            }
        }
    }
    Ok(())
}
pub(crate) async fn ensure_profile_not_running(s: &AppState, home_id: &str, prof: &str) -> Res<()> {
    let (host, lhome, cands) = {
        let c = s.cfg();
        let hm = c.home(home_id)?;
        let h = resolve_host(&c, Some(&hm.host_id))?;
        let cs: Vec<_> = c
            .instances
            .iter()
            .filter(|i| i.home_id == hm.id && i.host_id == h.id)
            .cloned()
            .collect();
        (h.clone(), h.builtin.then(|| hm.path.clone()), cs)
    };
    let lprof = lhome.as_deref().map(|h| profile_dir(h, prof)).transpose()?;
    let run = s.run().await;
    let in_use = format!("Profile「{prof}」正在使用，请先停止实例");
    let conflict = run.values().filter(|e| e.home_id == home_id).any(|e| {
        e.profile == prof
            || lhome
                .as_deref()
                .zip(lprof.as_deref())
                .is_some_and(|(h, sel)| {
                    profile_dir(h, &e.profile).is_ok_and(|a| paths_equal(sel, &a))
                })
    });
    ensure!(!conflict, "{in_use}");
    let unconf: Vec<_> = cands
        .into_iter()
        .filter(|i| {
            !run.get(&i.id).is_some_and(|e| {
                e.home_id == home_id && e.remote.is_some() && !e.profile.is_empty()
            })
        })
        .collect();
    drop(run);
    if host.builtin || unconf.is_empty() {
        return Ok(());
    }
    let (tgt, dd) = remote_parts(&host, &s.data_dir)?;
    let (r, dn) = (s.rem(&tgt), &host.display_name);
    for inst in unconf {
        let active: Res<Option<String>> = async {
            let (_, recs) = read_recs(s, &tgt, &dd).await?;
            let port = if let Some(rec) = recall_rec(&recs, &inst.id)? {
                let cur = r.observe_process_start(rec.pid).await.map_err(ser)?;
                match (rec.started_at, cur.started_at) {
                    (Some(e), Some(a)) if e == a && !rec.profile.is_empty() => {
                        return Ok(Some(rec.profile))
                    }
                    (Some(e), Some(a)) if e != a => (),
                    (_, None) if cur.gone => (),
                    _ => bail!("无法核对远端进程（pid {}）或它的 Profile", rec.pid),
                }
                inst.port
                    .or_else(|| rec.url.as_deref().and_then(port_of_url))
            } else {
                inst.port
            };
            if let Some(p) = port {
                if let Some(o) = r.port_owner(p).await.map_err(ser)? {
                    if o.pid.is_none()
                        || (o.command.is_empty() && o.args.is_empty())
                        || looks_like_dsh(&o.command, &o.args)
                    {
                        bail!("端口 {p} 有进程占用，无法确认它使用的 DSH_HOME 和 Profile");
                    }
                }
            }
            Ok(None)
        }
        .await;
        let iname = &inst.name;
        let found = active.map_err(|r| {
            format!("无法确认「{dn}」上实例「{iname}」使用的 Profile，请稍后重试：{r}")
        })?;
        ensure!(found.as_deref() != Some(prof), "{in_use}");
    }
    Ok(())
}
pub async fn running_for_profile(
    s: &AppState,
    home_id: &str,
    prof: &str,
    prefer: Option<&str>,
) -> Res<Option<RunningEntry>> {
    let ids: Vec<_> = {
        let c = s.cfg();
        c.home(home_id)?;
        c.instances
            .iter()
            .filter(|i| i.home_id == home_id)
            .map(|i| i.id.clone())
            .collect()
    };
    let r = s.run().await;
    let order = match prefer.filter(|p| ids.iter().any(|i| i == p)) {
        Some(p) => std::iter::once(p.to_string())
            .chain(ids.into_iter().filter(|i| i != p))
            .collect(),
        None => ids,
    };
    for id in order {
        if let Some(e) = r
            .get(&id)
            .filter(|e| e.home_id == home_id && e.profile == prof)
        {
            return Ok(Some(RunningEntry {
                id,
                url: e.url.clone(),
                remote_url: e.remote.as_ref().and_then(|r| r.remote_url.clone()),
                adopted: e.adopted.is_some(),
                identity: e.kill.clone(),
            }));
        }
    }
    Ok(None)
}
pub(crate) async fn release_host_runs(s: &AppState, host_id: &str) {
    let list: Vec<_> = s
        .run()
        .await
        .iter()
        .filter_map(|(id, e)| {
            e.remote
                .as_ref()
                .filter(|r| r.host_id == host_id)
                .map(|r| (id.clone(), r.pid))
        })
        .collect();
    for (id, pid) in list {
        drop_remote_entry(s, &id, &[pid]).await;
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_remote_instance(
        s: &AppState,
        cfg: &Config,
        host: &Host,
        inst: &DshInstance,
        ver: &DshVersion,
        prof: &str,
    ) -> Res<(RemoteRun, u64)> {
        spawn_remote_instance_with(s, cfg, host, inst, ver, prof, None).await
    }
    use crate::config::{DshHome, HostState, InstanceState, LauncherSettings};
    use crate::remote::testing::{
        environment_stdout, file_stdout, files_stdout, marked, prime_home_answers, remote_tool,
        remote_tool_missing, tail_stdout, tail_stdout_after_exit, FakeAnswer, FakeCall,
        FakeTransport, PRIME_PID, PRIME_PINNED_PORT,
    };
    use crate::test_support::{self as ts, TempDir, REMOTE_DATA, REMOTE_HOME};
    use base64::Engine as _;
    use tauri::Listener;

    const READY_URL: &str =
        "http://127.0.0.1:3080/?token=JRFSsyvQL-n4ZNCC0i1GHUcAuQrlIntDazoDHwMhKsQ";
    const READY_TOKEN: &str = "JRFSsyvQL-n4ZNCC0i1GHUcAuQrlIntDazoDHwMhKsQ";
    const REMOTE_COOKIE: &str =
        "dsh-auth-VPhEEcLKeqRDBoBalzN2Nm7CnfxKhLE00pKIDWxt1sw=v1.payload.sig";
    const NPM_ARGS: &str = "/home/demo/.local/share/dsh-launcher/versions/0.2.1-rc.2/node_modules/@deepseek-ai/dsh/lib/bin.js --profile web --port 3099 --no-open";

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
    }
    fn free_port() -> u16 {
        TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }
    fn rcase(
        fake: &Arc<FakeTransport>,
        hid: &str,
        port: Option<u16>,
    ) -> (AppState, DshInstance, Host) {
        let mut h = ts::host(hid, "zjq_aliyun", Some(REMOTE_DATA));
        h.extra_env
            .insert("HTTPS_PROXY".into(), "http://10.0.0.9:3128".into());
        let mut i = ts::instance("i-remote", hid, "v-remote", "h-remote");
        i.name = "服务器实例".into();
        i.env_overrides
            .insert("DSH_TELEMETRY_DISABLED".into(), "1".into());
        i.default_profile = Some("web".into());
        i.port = port;
        let cfg = Config {
            homes: vec![ts::home("h-remote", hid, REMOTE_HOME)],
            versions: vec![ts::version(
                "v-remote",
                "0.1.0-rc.6",
                hid,
                format!("{REMOTE_DATA}/versions/0.1.0-rc.6"),
            )],
            instances: vec![i.clone()],
            settings: LauncherSettings {
                proxy_enabled: true,
                proxy_apply_dsh: true,
                proxy_url: "http://127.0.0.1".into(),
                proxy_port: 7890,
                ..Default::default()
            },
            hosts: vec![Host::local(), h.clone()],
            ..Default::default()
        };
        let mut st = ts::state_with(PathBuf::from("/launcher"), cfg, fake.clone());
        st.config_path = std::env::temp_dir()
            .join(format!("dsh-proc-{}", uuid::Uuid::new_v4()))
            .join("config.json");
        (st, i, h)
    }
    fn lstate(homes: Vec<DshHome>, insts: Vec<DshInstance>, fake: Arc<FakeTransport>) -> AppState {
        ts::state_with(
            PathBuf::new(),
            Config {
                homes,
                instances: insts,
                hosts: vec![Host::local()],
                ..Default::default()
            },
            fake,
        )
    }
    fn rrun() -> RemoteRun {
        RemoteRun {
            public_url: None,
            explicit_port: None,
            host_id: "host-server".into(),
            host: RemoteHost {
                id: "host-server".into(),
                target: "zjq_aliyun".into(),
                socket: PathBuf::from("/launcher/ssh/abc.sock"),
            },
            remote_url: None,
            access_host: None,
            pid: 4242,
            started_at: Some(117384720),
            data_dir: PathBuf::from(REMOTE_DATA),
            log_path: format!("{REMOTE_DATA}/logs/i-remote.log"),
        }
    }
    fn rentry(h: &str, p: &str, u: Option<&str>) -> RunningInstance {
        let mut e = RunningInstance::new(h, p, None);
        e.url = u.map(str::to_string);
        e
    }
    fn web_pkg() -> Vec<u8> {
        br#"{"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","@deepseek-ai/dsh-web-app"]}}}"#
            .to_vec()
    }
    fn start_ans(node: &str, pnpm: Option<&str>, doc: Option<&[u8]>) -> Vec<FakeAnswer> {
        vec![
            FakeAnswer::stdout(marked(r#"{"checkout":false,"ready":true}"#)),
            FakeAnswer::stdout(files_stdout(&[
                doc,
                Some(b"new Command().option('--no-open', 'x')"),
                None,
                None,
                None,
                None,
            ])),
            FakeAnswer::Done,
            FakeAnswer::Done,
            FakeAnswer::stdout(environment_stdout(
                remote_tool(node, "v26.0.0", "system"),
                pnpm.map_or_else(
                    || remote_tool_missing(vec![]),
                    |p| remote_tool(p, "10.0.0", "system"),
                ),
                &[],
            )),
            FakeAnswer::stdout(marked(r#"{"offset":0}"#)),
            FakeAnswer::Pid(4242),
            FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)),
            FakeAnswer::failed(2, "远端没有这个文件：running.json"),
            FakeAnswer::Done,
        ]
    }
    fn rec_ans(url: Option<&str>) -> FakeAnswer {
        let s = serde_json::json!({"i-remote":{"url":url,"token":READY_TOKEN,"profile":"web","pid":4242,"started_at":117384720}}).to_string();
        FakeAnswer::stdout(file_stdout(s.as_bytes()))
    }
    fn occ_ans(pid: u32, cmd: &str, args: &str) -> FakeAnswer {
        FakeAnswer::stdout(marked(&format!(
            r#"{{"occupied":true,"pid":{pid},"command":"{cmd}","args":"{args}"}}"#
        )))
    }
    fn last_write(fake: &FakeTransport, path: &str) -> Vec<u8> {
        fake.calls()
            .into_iter()
            .rev()
            .find_map(|c| match c {
                FakeCall::WriteFile(p, b) if p == path => Some(b),
                _ => None,
            })
            .unwrap()
    }
    fn fwds(fake: &FakeTransport) -> Vec<(String, u16)> {
        fake.calls()
            .into_iter()
            .filter_map(|c| match c {
                FakeCall::OpenForward { forward, .. } => {
                    Some((forward.remote_host, forward.remote_port))
                }
                _ => None,
            })
            .collect()
    }
    fn recovery_ans(url: &str) -> Arc<FakeTransport> {
        use sha2::{Digest, Sha256};
        let p = reqwest::Url::parse(url).unwrap();
        let n =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(p.authority()));
        FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"path":null,"data":"","ready":"{}"}}"#,
                b64(url)
            ))))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"exists":true,"data":"{}"}}"#,
                b64("dsh web: http://127.0.0.1:3080/[已隐藏]\n")
            ))))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"status":303,"cookie":"dsh-auth-{n}=v1.payload.sig"}}"#
            ))))
            .answering(FakeAnswer::failed(2, "远端没有这个文件：running.json"))
            .answering(FakeAnswer::Done)
    }
    async fn listen_as_dsh(addr: SocketAddr) -> tokio::process::Child {
        let mut c = Command::new("node")
            .args(["-e", "process.title='dsh-test-listener';require('node:net').createServer().listen(Number(process.argv[1]),process.argv[2],()=>console.log('listening'));", &addr.port().to_string(), &addr.ip().to_string()])
            .kill_on_drop(true).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut lines = BufReader::new(c.stdout.take().unwrap()).lines();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .as_deref(),
            Some("listening")
        );
        c
    }

    struct LocalFx(TempDir);
    impl LocalFx {
        fn new() -> Self {
            Self(TempDir::new("proc-lc"))
        }
        fn ver(&self) -> DshVersion {
            let d = self.0.join("version");
            let bin = version_bin(&d);
            std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
            std::fs::write(bin, "// fixture\n").unwrap();
            ts::version("v1", "1.0.0", LOCAL_HOST_ID, d)
        }
        fn fixed(&self, port: u16, host: Option<&str>, script: &str) -> (AppState, DshInstance) {
            let node = self.0.write_exe("node", script);
            let h = ts::home("h1", LOCAL_HOST_ID, self.0.join("home"));
            let prof = h.path.join("profiles/web");
            std::fs::create_dir_all(&prof).unwrap();
            if let Some(lh) = host {
                std::fs::write(prof.join("cordis.patch.yml"), format!("# --- remote-web-ui lan-bind block (managed - do not edit) ---\n- id: webserver\n  config:\n    host: '{lh}'\n    port: {port}\n# --- end remote-web-ui lan-bind block ---\n")).unwrap();
            }
            let mut inst = ts::instance("local-fixed", LOCAL_HOST_ID, "v1", "h1");
            inst.port = Some(port);
            let mut cfg = Config {
                homes: vec![h],
                versions: vec![self.ver()],
                instances: vec![inst.clone()],
                hosts: vec![Host::local()],
                ..Default::default()
            };
            cfg.hosts[0].toolchain_overrides.node = Some(node.clone());
            cfg.hosts[0].toolchain.node = Some(crate::config::BoundTool {
                path: node,
                version: "22.0.0".into(),
            });
            (
                ts::state_with(self.0 .0.clone(), cfg, crate::remote::testing::idle()),
                inst,
            )
        }
        async fn wait_log(&self, needle: &str) {
            let log = self.0.join("logs/local-fixed.log");
            tokio::time::timeout(Duration::from_secs(9), async {
                while !std::fs::read_to_string(&log).is_ok_and(|s| s.contains(needle)) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("missing {needle:?} in {:?}", std::fs::read_to_string(&log))
            });
        }
    }

    #[test]
    fn remote_non_loopback_url_uses_access_host_and_public_url() {
        let mut run = rrun();
        assert!(!needs_direct_url(&run));
        run.access_host = Some("100.64.5.6".into());
        assert!(needs_direct_url(&run));
        assert_eq!(
            remote_display_url(&run, "http://127.0.0.1:3080/?token=abc"),
            "http://100.64.5.6:3080/?token=abc"
        );
        run.explicit_port = Some(8443);
        assert_eq!(
            remote_display_url(&run, "http://127.0.0.1:3080/?token=abc"),
            "http://100.64.5.6:8443/?token=abc"
        );
        run.public_url = Some("https://app.example.com/dsh/".into());
        assert_eq!(
            remote_display_url(&run, "http://127.0.0.1:3080/?token=abc"),
            "https://app.example.com/dsh/?token=abc"
        );
    }

    #[tokio::test]
    async fn helpers_and_remembered_urls_work() {
        assert!(
            looks_like_dsh("dsh", "")
                && looks_like_dsh("MainThread", NPM_ARGS)
                && !looks_like_dsh("node", "/opt/bar --profile web")
        );
        let ls = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = ls.local_addr().unwrap().port();
        assert_eq!(
            probe_local_owner(port, None, false).await.unwrap().0,
            std::process::id() as i32
        );
        drop(ls);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(probe_local_owner(port, None, false).await.is_none());

        let d = TempDir::new("proc-h");
        std::fs::create_dir_all(d.join("profiles/test")).unwrap();
        assert!(
            local_web_port(Some(&d), "test", Some(3080))
                .unwrap()
                .is_none()
                && local_web_port(Some(&d), "web", Some(3080)).unwrap() == Some(3080)
        );
        d.write("profiles/test/package.json", web_pkg());
        assert_eq!(
            local_web_port(Some(&d), "test", Some(3080)).unwrap(),
            Some(3080)
        );

        remember_url(&d, "i1", "http://127.0.0.1:3088/?token=a", "web");
        remember_url(&d, "i2", "http://127.0.0.1:3089/?token=b", "web");
        assert_eq!(
            recall(&d, "i1", "url").as_deref(),
            Some("http://127.0.0.1:3088/?token=a")
        );
        forget_url(&d, "i1");
        assert!(recall(&d, "i1", "url").is_none() && recall(&d, "i2", "url").is_some());

        let mk = |u: Option<&str>| RunningEntry {
            id: "i1".into(),
            url: u.map(str::to_string),
            remote_url: None,
            adopted: true,
            identity: Arc::default(),
        };
        assert!(
            manageable_url(&mk(Some("http://127.0.0.1:1/?token=a"))).is_some()
                && manageable_url(&mk(Some("http://127.0.0.1:1"))).is_none()
        );

        let lf = Arc::new(Mutex::new(std::fs::File::create(d.join("x.log")).unwrap()));
        let line = format!("dsh web: {READY_URL}");
        log_line(&lf, &line).await;
        assert_eq!(url_in(&line).as_deref(), Some(READY_URL));
        let stored = std::fs::read_to_string(d.join("x.log")).unwrap();
        assert!(
            stored.contains("dsh web: http://127.0.0.1:3080/") && !stored.contains(READY_TOKEN)
        );
    }

    #[tokio::test]
    async fn remote_prime_and_spawn_work() {
        let fake = FakeTransport::new();
        for a in prime_home_answers(READY_URL) {
            fake.answering(a);
        }
        let (st, _, host) = rcase(&fake, "h-prime", None);
        let ver = st.config.lock().unwrap().versions[0].clone();
        ensure_remote_web_profile_template(&st, &host, &ver, Path::new(REMOTE_HOME))
            .await
            .unwrap();
        let spawn = fake
            .calls()
            .into_iter()
            .find_map(|c| match c {
                FakeCall::Spawn(s) => Some(s),
                _ => None,
            })
            .unwrap();
        assert!(
            spawn.contains("nohup setsid")
                && spawn.contains("'--profile' 'web'")
                && spawn.contains("'--port' '0'")
        );
        let scrubbed = String::from_utf8(last_write(
            &fake,
            &format!("{REMOTE_HOME}/profiles/__temp__/cordis.patch.yml"),
        ))
        .unwrap();
        assert!(scrubbed.contains("port: 0") && !scrubbed.contains(PRIME_PINNED_PORT));

        let fake_fail = FakeTransport::new();
        for a in prime_home_answers(READY_URL).into_iter().take(6) {
            fake_fail.answering(a);
        }
        fake_fail
            .answering(FakeAnswer::failed(
                3,
                "read err http://127.0.0.1:3080/?token=sec",
            ))
            .answering(FakeAnswer::fail(HostErrorKind::Unreachable, "stop err"));
        let (st3, _, h3) = rcase(&fake_fail, "h-pf", None);
        let err = ensure_remote_web_profile_template(&st3, &h3, &ver, Path::new(REMOTE_HOME))
            .await
            .unwrap_err();
        assert!(
            err.contains("read err")
                && err.contains("stop err")
                && !err.contains("sec")
                && fake_fail
                    .last_script()
                    .contains(&format!("dsh_pid={PRIME_PID}"))
        );

        let wp = web_pkg();
        for (prof, doc, want) in [
            ("web", None, true),
            ("headless", None, false),
            ("custom", Some(wp.as_slice()), true),
        ] {
            let f = FakeTransport::new();
            for a in start_ans(
                "/home/linuxbrew/.linuxbrew/bin/node",
                Some("/home/demo/.local/share/pnpm/pnpm"),
                doc,
            ) {
                f.answering(a);
            }
            let (st, inst, host) = rcase(&f, &format!("h-sp-{prof}"), Some(3080));
            let cfg = st.config.lock().unwrap().clone();
            let res = spawn_remote_instance(&st, &cfg, &host, &inst, &cfg.versions[0], prof)
                .await
                .unwrap();
            let sc = f
                .calls()
                .into_iter()
                .find_map(|c| match c {
                    FakeCall::Spawn(s) => Some(s),
                    _ => None,
                })
                .unwrap();
            assert_eq!(sc.contains("'--port' '3080'"), want);
            if prof == "web" {
                assert!(
                    sc.contains("'--no-open'")
                        && !sc.contains("--host")
                        && sc.contains("'HTTPS_PROXY=http://10.0.0.9:3128'")
                        && !sc.contains("127.0.0.1:7890")
                );
                assert_eq!(
                    (res.0.pid, res.0.started_at, res.1),
                    (4242, Some(117384720), 0)
                );
            }
        }
    }

    #[tokio::test]
    async fn remote_logs_records_and_forwarding_work() {
        let f = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"offset":999,"data":"{}","alive":true,"ready":"{}"}}"#,
                b64("dsh web: http://127.0.0.1:3080/[已隐藏]\n"),
                b64(READY_URL)
            ))))
            .answering(FakeAnswer::stdout(tail_stdout(
                "dsh web: http://127.0.0.1:30",
                40,
            )))
            .answering(FakeAnswer::stdout(tail_stdout("80/?token=abc123\n", 60)))
            .answering(FakeAnswer::stdout(tail_stdout_after_exit("err\n", 25)));
        let st = lstate(vec![], vec![], f);
        let run = rrun();
        let mut p = String::new();
        assert_eq!(
            read_remote_log(&st, "i-remote", &run, 0, &mut p)
                .await
                .unwrap()
                .1
                .as_deref(),
            Some(READY_URL)
        );
        let r2 = read_remote_log(&st, "i-remote", &run, 0, &mut p)
            .await
            .unwrap();
        let r3 = read_remote_log(&st, "i-remote", &run, r2.0, &mut p)
            .await
            .unwrap();
        assert_eq!(
            (r2.1, r3.1.as_deref()),
            (None, Some("http://127.0.0.1:3080/?token=abc123"))
        );
        assert!(
            !read_remote_log(&st, "i-remote", &run, 0, &mut p)
                .await
                .unwrap()
                .2
        );

        let f2 = FakeTransport::new()
            .answering(FakeAnswer::failed(2, "missing"))
            .answering(FakeAnswer::stdout(marked(r#"{"replaced":false}"#)))
            .answering(FakeAnswer::stdout(file_stdout(br#"{"other":{"pid":7}}"#)))
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::failed(3, "denied"));
        let st2 = lstate(vec![], vec![], f2.clone());
        let val = rec_json("web", run.pid, run.started_at, Some(READY_URL), Some(&run));
        mutate_recs(&st2, &run, None, |m| {
            m.insert("i-remote".into(), val.clone());
            true
        })
        .await
        .unwrap();
        let w: serde_json::Value =
            serde_json::from_slice(&last_write(&f2, &format!("{REMOTE_DATA}/running.json")))
                .unwrap();
        assert_eq!(
            (&w["other"]["pid"], &w["i-remote"]["pid"]),
            (&serde_json::json!(7), &serde_json::json!(4242))
        );
        assert!(
            mutate_recs(&st2, &run, None, |m| m.remove("i-remote").is_some())
                .await
                .unwrap_err()
                .contains("denied")
        );

        let port = free_port();
        let rurl = format!("http://127.0.0.1:{port}/?token={READY_TOKEN}");
        let f3 = FakeTransport::new().answering(FakeAnswer::Done);
        let (st3, _, _) = rcase(&f3, "host-server", None);
        let mut r = rrun();
        r.remote_url = Some(rurl.clone());
        let mut e = rentry("h-remote", "web", Some("http://127.0.0.1:1/?token=old"));
        e.remote = Some(r);
        st3.running.lock().await.insert("i-remote".into(), e);
        let app = tauri::test::mock_app();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(STATUS_EVENT, move |ev| {
            tx.send(serde_json::from_str::<InstanceStatus>(ev.payload()).unwrap())
                .unwrap();
        });
        assert_eq!(
            reachable_url_and_emit(app.handle(), &st3, "i-remote")
                .await
                .unwrap(),
            rurl
        );
        assert_eq!(rx.try_recv().unwrap().url.as_deref(), Some(rurl.as_str()));
        assert_eq!(fwds(&f3), vec![("127.0.0.1".into(), port)]);

        let f4 = recovery_ans(READY_URL).answering(FakeAnswer::Done);
        let st4 = lstate(vec![], vec![], f4.clone());
        let mut e4 = rentry("h1", "web", None);
        e4.remote = Some(rrun());
        st4.running.lock().await.insert("i-remote".into(), e4);
        assert!(resolve_running_url(&st4, "i-remote", None)
            .await
            .unwrap()
            .contains(READY_TOKEN));
        assert_eq!(fwds(&f4).len(), 1);

        let f5 = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(r#"{"path":null,"data":""}"#)))
            .answering(FakeAnswer::stdout(marked(r#"{"exists":false,"data":""}"#)));
        let st5 = lstate(vec![], vec![], f5);
        let mut e5 = rentry("h1", "web", None);
        e5.remote = Some(rrun());
        st5.running.lock().await.insert("i-remote".into(), e5);
        let err = resolve_running_url(&st5, "i-remote", None)
            .await
            .unwrap_err();
        assert!(err.contains("不知道它的地址") && !err.contains("未在运行"));
    }

    fn local_lan_ipv4() -> Option<std::net::Ipv4Addr> {
        let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        s.connect("192.0.2.1:80").ok()?;
        match s.local_addr().ok()?.ip() {
            IpAddr::V4(v) if !v.is_loopback() => Some(v),
            _ => None,
        }
    }

    #[tokio::test]
    async fn custom_launch_address_binds_and_reports_non_loopback_host() {
        let Some(lan_ip) = local_lan_ipv4() else {
            return;
        };
        let d = LocalFx::new();
        let vdir = d.0.join("version");
        let startup = crate::launch::web_app_startup_for_layout(&vdir, false);
        std::fs::create_dir_all(startup.parent().unwrap()).unwrap();
        std::fs::write(
            &startup,
            "program.option('--no-open').option('--host <host>')",
        )
        .unwrap();
        let node = d.0.write_exe("fake-node", "#!/usr/bin/env python3\nimport signal, json, os, socket, sys\nopen(os.environ['DSH_HOME'] + '/argv.txt', 'w').write(json.dumps(sys.argv[1:]))\nargs = sys.argv[1:]\nhost = args[args.index('--host') + 1] if '--host' in args else '127.0.0.1'\nport = int(args[args.index('--port') + 1]) if '--port' in args else 0\nsrv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\nsrv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\nsrv.bind((host, port))\nsrv.listen(5)\nprint(f'dsh web: http://{host}:{srv.getsockname()[1]}/?token=custom-token-123', flush=True)\nsignal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\nimport time\nwhile True: time.sleep(1)\n");
        let port = free_port();
        let (st, mut inst) = d.fixed(port, None, "");
        inst.launch_address_mode = Some("custom".into());
        inst.launch_address_value = Some(lan_ip.to_string());
        {
            let mut c = st.config.lock().unwrap();
            c.instances[0] = inst.clone();
            c.hosts[0].toolchain_overrides.node = Some(node.clone());
            c.hosts[0].toolchain.node = Some(crate::config::BoundTool {
                path: node,
                version: "22.0.0".into(),
            });
        }
        let app = tauri::test::mock_app();
        app.manage(st);
        let s = app.state::<AppState>();
        start_instance_process(app.handle(), &s, &inst.id, "web")
            .await
            .unwrap();
        let expected_prefix = format!("http://{lan_ip}:");
        let ok = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let u = s.run().await.get(&inst.id).and_then(|e| e.url.clone());
                if let Some(u) = u {
                    if u.starts_with(&expected_prefix) && u.contains("token=custom-token-123") {
                        break true;
                    }
                }
                sleep(ms(50)).await;
            }
        })
        .await;
        assert!(
            ok.is_ok(),
            "expected running url on {lan_ip}, got {:?}",
            s.run().await.get(&inst.id).and_then(|e| e.url.clone())
        );
        let argv_txt = std::fs::read_to_string(d.0.join("home/argv.txt")).unwrap_or_default();
        assert!(
            argv_txt.contains("--host") && argv_txt.contains(&lan_ip.to_string()),
            "{argv_txt}"
        );
        stop_instance_process(app.handle(), &s, &inst.id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn local_lifecycle_adoption_and_shutdown_work() {
        let st = lstate(vec![], vec![], FakeTransport::new());
        let lk = Arc::new(Notify::new());
        let (mut l, mut r) = (rentry("h1", "web", None), rentry("h2", "web", None));
        (l.kill, r.remote) = (lk.clone(), Some(rrun()));
        st.running.lock().await.insert("i-local".into(), l);
        st.running.lock().await.insert("i-remote".into(), r);
        assert!(st.lifecycle.begin_shutdown());
        let shut = kill_all(&st);
        tokio::pin!(shut);
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut shut)
            .await
            .is_err());
        tokio::time::timeout(Duration::from_millis(300), lk.notified())
            .await
            .unwrap();
        st.running.lock().await.remove("i-local");
        tokio::time::timeout(Duration::from_secs(1), shut)
            .await
            .unwrap();
        assert!(
            st.lifecycle.shutdown_finished()
                && st.running.lock().await.contains_key("i-remote")
                && lock_lifecycle(&st).await.is_err()
        );

        let d1 = LocalFx::new();
        let (st1, i1) = d1.fixed(
            free_port(),
            Some("192.0.2.1"),
            "#!/bin/sh\ntouch \"$DSH_HOME/s\"\n",
        );
        let a1 = tauri::test::mock_app();
        a1.manage(st1);
        assert!(
            start_instance_process(a1.handle(), &a1.state::<AppState>(), &i1.id, "web")
                .await
                .unwrap_err()
                .contains("无法确认端口状态")
        );

        let d2 = LocalFx::new();
        let p2 = free_port();
        let (st2, i2) = d2.fixed(p2, Some("0.0.0.0"), &format!("#!/bin/sh\nwhile [ ! -f \"$DSH_HOME/c\" ]; do sleep 0.05; done\necho 'Error: listen EADDRINUSE: address already in use 0.0.0.0:{p2}' >&2\nexec /bin/sleep 20\n"));
        let a2 = tauri::test::mock_app();
        a2.manage(st2);
        start_instance_process(a2.handle(), &a2.state::<AppState>(), &i2.id, "web")
            .await
            .unwrap();
        let _dsh = listen_as_dsh(format!("127.0.0.1:{p2}").parse().unwrap()).await;
        std::fs::write(d2.0.join("home/c"), "").unwrap();
        d2.wait_log(&format!("本机端口 0.0.0.0:{p2} 已被占用"))
            .await;

        let d3 = LocalFx::new();
        let p3 = free_port();
        let (st3, i3) = d3.fixed(
            p3,
            None,
            "#!/bin/sh\nwhile [ ! -f \"$DSH_HOME/c\" ]; do sleep 0.05; done\nexit 17\n",
        );
        let a3 = tauri::test::mock_app();
        a3.manage(st3);
        let adopted = Arc::new(Notify::new());
        let obs = adopted.clone();
        a3.listen(STATUS_EVENT, move |ev| {
            if serde_json::from_str::<InstanceStatus>(ev.payload())
                .unwrap()
                .state
                == InstanceState::Running
            {
                obs.notify_one();
            }
        });
        let s3 = a3.state::<AppState>();
        start_instance_process(a3.handle(), &s3, &i3.id, "web")
            .await
            .unwrap();
        let mut succ = listen_as_dsh(format!("127.0.0.1:{p3}").parse().unwrap()).await;
        std::fs::write(d3.0.join("home/c"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(4), adopted.notified())
            .await
            .unwrap();
        assert_eq!(
            s3.running.lock().await[&i3.id].adopted.unwrap(),
            succ.id().unwrap() as i32
        );
        succ.kill().await.unwrap();
        stop_instance_process(a3.handle(), &s3, &i3.id)
            .await
            .unwrap();

        let d4 = LocalFx::new();
        let foreign = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p4 = foreign.local_addr().unwrap().port();
        let mut ext = listen_as_dsh(format!("[::1]:{p4}").parse().unwrap()).await;
        let (st4, i4) = d4.fixed(p4, Some("::1"), "#!/bin/sh\nexit 1\n");
        remember_url(
            &st4.data_dir,
            &i4.id,
            &format!("http://127.0.0.1:{p4}/?token=old"),
            "web",
        );
        let a4 = tauri::test::mock_app();
        a4.manage(st4);
        let s4 = a4.state::<AppState>();
        let (ad, req) = tokio::join!(
            start_instance_process(a4.handle(), &s4, &i4.id, "web"),
            tokio::time::timeout(Duration::from_secs(1), foreign.accept())
        );
        ad.unwrap();
        assert!(
            req.is_err()
                && resolve_running_url(&s4, &i4.id, None).await.unwrap()
                    == format!("http://[::1]:{p4}")
        );
        ext.kill().await.unwrap();
        stop_instance_process(a4.handle(), &s4, &i4.id)
            .await
            .unwrap();

        let mut sl = Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let spid = sl.id().unwrap() as i32;
        let st5 = lstate(vec![], vec![], FakeTransport::new());
        st5.lifecycle
            .local_adoptions
            .lock()
            .unwrap()
            .insert("old".into(), local_proc_info(spid).unwrap().1 - 1);
        assert!(
            signal_local_adoption(&st5, "old", spid).unwrap().is_none()
                && sl.try_wait().unwrap().is_none()
        );
        sl.kill().await.unwrap();
    }

    #[tokio::test]
    async fn local_random_port_and_remote_verdicts_work() {
        let d = LocalFx::new();
        let (mut st, inst) = d.fixed(free_port(), Some("localhost"), "#!/bin/sh\nexit 1\n");
        st.config.get_mut().unwrap().instances[0].port = None;
        let reqs = d.0.join("reqs");
        let mut dsh = Command::new("node")
            .args(["-e", "process.title='dsh-test-listener';const{createHash}=require('node:crypto'),fs=require('node:fs');const s=require('node:http').createServer((q,r)=>{fs.appendFileSync(process.argv[1],q.url+'\\n');const d=createHash('sha256').update(q.headers.host).digest('base64url');r.writeHead(303,{'Set-Cookie':`dsh-auth-${d}=v`,Location:'/'});r.end();});s.listen(0,'127.0.0.1',()=>console.log(s.address().port));"])
            .arg(&reqs).kill_on_drop(true).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let port = tokio::time::timeout(
            Duration::from_secs(3),
            BufReader::new(dsh.stdout.take().unwrap())
                .lines()
                .next_line(),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let url = format!("http://localhost:{port}/?token=remembered-token");
        remember_url(&st.data_dir, &inst.id, &url, "web");
        let app = tauri::test::mock_app();
        app.manage(st);
        adopt_surviving_instances(app.handle()).await;
        let s = app.state::<AppState>();
        assert_eq!(resolve_running_url(&s, &inst.id, None).await.unwrap(), url);
        assert_eq!(
            std::fs::read_to_string(reqs).unwrap(),
            "/?token=remembered-token\n"
        );
        dsh.kill().await.unwrap();
        stop_instance_process(app.handle(), &s, &inst.id)
            .await
            .unwrap();

        let f = FakeTransport::new()
            .answering(FakeAnswer::failed(2, "m"))
            .answering(occ_ans(4242, "node", NPM_ARGS))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)))
            .answering(FakeAnswer::failed(2, "m"))
            .answering(occ_ans(731, "nginx", ""))
            .answering(rec_ans(Some(READY_URL)))
            .answering(occ_ans(4242, "node", NPM_ARGS))
            .answering(FakeAnswer::stdout(marked(&format!(
                r#"{{"status":303,"cookie":"{REMOTE_COOKIE}"}}"#
            ))))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)))
            .answering(rec_ans(Some(READY_URL)))
            .answering(occ_ans(4242, "node", NPM_ARGS))
            .answering(FakeAnswer::stdout(marked(
                r#"{"status":401,"cookie":null}"#,
            )));
        let (st2, mut i2, h2) = rcase(&f, "h-v", Some(3080));
        assert!(matches!(
            check_remote(&st2, &i2, &h2, false).await,
            Verdict::Running(4242, _, _, _)
        ));
        assert!(
            matches!(check_remote(&st2, &i2, &h2, false).await, Verdict::Occupied(Some(731), ref c) if c == "nginx")
        );
        i2.port = None;
        assert!(matches!(
            check_remote(&st2, &i2, &h2, false).await,
            Verdict::Running(4242, _, Some(_), _)
        ));
        assert!(matches!(
            check_remote(&st2, &i2, &h2, false).await,
            Verdict::Stopped
        ));

        let f2 = FakeTransport::new()
            .answering(FakeAnswer::stdout(marked(
                r#"{"outcome":"stopped","started_at":117384720}"#,
            )))
            .answering(FakeAnswer::stdout(marked(
                r#"{"outcome":"reused","started_at":999}"#,
            )))
            .answering(FakeAnswer::fail(HostErrorKind::Unreachable, "offline"));
        let st3 = lstate(vec![], vec![], f2.clone());
        assert_eq!(stop_remote_run(&st3, &rrun()).await, RemoteStop::Stopped);
        assert!(matches!(
            stop_remote_run(&st3, &rrun()).await,
            RemoteStop::Reused(_)
        ));
        assert!(matches!(
            stop_remote_run(&st3, &rrun()).await,
            RemoteStop::Unreachable(_)
        ));
        let FakeCall::Run(sc) = &f2.calls()[1] else {
            panic!()
        };
        assert!(
            sc.find("dsh_current\" != \"$dsh_started\"").unwrap() < sc.find("kill -TERM").unwrap()
        );

        let f3 = FakeTransport::new()
            .answering(rec_ans(None))
            .answering(FakeAnswer::stdout(marked(
                r#"{"outcome":"stopped","started_at":117384720}"#,
            )))
            .answering(rec_ans(None))
            .answering(FakeAnswer::Done);
        let (st4, i4, h4) = rcase(&f3, "h-rm", None);
        let a4 = tauri::test::mock_app();
        a4.manage(st4);
        let s4 = a4.state::<AppState>();
        let _lc = lock_lifecycle(&s4).await.unwrap();
        stop_instance_for_removal(a4.handle(), &s4, &h4.id, &i4.id)
            .await
            .unwrap();
        assert_eq!(s4.host_status(&h4.id).unwrap().state, HostState::Reachable);

        let d2 = TempDir::new("proc-prof");
        std::fs::create_dir_all(d2.join("profiles/Web")).unwrap();
        let st5 = lstate(
            vec![
                ts::home("h1", LOCAL_HOST_ID, &d2.0),
                ts::home("h2", LOCAL_HOST_ID, "/tmp/h2"),
            ],
            vec![
                ts::instance("i1", LOCAL_HOST_ID, "v1", "h1"),
                ts::instance("i2", LOCAL_HOST_ID, "v1", "h1"),
            ],
            FakeTransport::new(),
        );
        {
            let mut r = st5.running.lock().await;
            r.insert(
                "i1".into(),
                rentry("h1", "Web", Some("http://127.0.0.1:1/?token=a")),
            );
            r.insert(
                "i2".into(),
                rentry("h1", "Web", Some("http://127.0.0.1:2/?token=b")),
            );
        }
        assert_eq!(
            running_for_profile(&st5, "h1", "Web", Some("i2"))
                .await
                .unwrap()
                .unwrap()
                .id,
            "i2"
        );
        assert!(ensure_profile_not_running(&st5, "h1", "Web").await.is_err());
        assert_eq!(
            ensure_profile_not_running(&st5, "h1", "WEB").await.is_err(),
            cfg!(target_os = "macos") && d2.join("profiles/WEB").is_dir()
        );
    }

    #[tokio::test]
    async fn stop_and_rebind_ignore_port_owned_by_another_running_instance() {
        let mut child = Command::new("node")
            .args([
                "-e",
                "process.title='dsh-test-shared-port';const s=require('node:net').createServer();s.listen(0,'127.0.0.1',()=>console.log(s.address().port));",
            ])
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id().unwrap() as i32;
        let started = proc_start(pid);
        let port: u16 = tokio::time::timeout(
            Duration::from_secs(3),
            BufReader::new(child.stdout.take().unwrap())
                .lines()
                .next_line(),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .trim()
        .parse()
        .unwrap();

        let mut old = ts::instance("i-old", LOCAL_HOST_ID, "v-old", "h1");
        old.port = Some(port);
        let mut cur = ts::instance("i-new", LOCAL_HOST_ID, "v-new", "h1");
        cur.port = Some(port);
        let st = lstate(
            vec![ts::home("h1", LOCAL_HOST_ID, "/tmp/h1")],
            vec![old.clone(), cur.clone()],
            FakeTransport::new(),
        );
        {
            let mut e = RunningInstance::new("h1", "web", Some(port));
            e.local_pid = Some(pid);
            e.local_started_at = started;
            e.url = Some(format!("http://127.0.0.1:{port}/?token=new"));
            st.running.lock().await.insert(cur.id.clone(), e);
        }
        let app = tauri::test::mock_app();
        app.manage(st);
        let s = app.state::<AppState>();

        {
            let _lc = lock_lifecycle(&s).await.unwrap();
            stop_instance_for_removal(app.handle(), &s, LOCAL_HOST_ID, &old.id)
                .await
                .unwrap();
        }
        ensure_instance_rebindable_for(&s, &old.id, "DSH_HOME")
            .await
            .unwrap();
        assert!(s.run().await.contains_key(&cur.id));
        assert!(pid_alive(pid));

        s.run().await.remove(&cur.id);
        {
            let _lc = lock_lifecycle(&s).await.unwrap();
            let err = stop_instance_for_removal(app.handle(), &s, LOCAL_HOST_ID, &old.id)
                .await
                .unwrap_err();
            assert!(err.contains(&port.to_string()), "unexpected error: {err}");
        }
        assert!(ensure_instance_rebindable_for(&s, &old.id, "DSH_HOME")
            .await
            .is_err());

        child.kill().await.unwrap();

        let recs_with_other = FakeAnswer::stdout(file_stdout(
            serde_json::json!({
                "i-new": {
                    "url": "http://127.0.0.1:3088/?token=new",
                    "token": "new",
                    "profile": "web",
                    "pid": 4242,
                    "started_at": 117384720u64
                }
            })
            .to_string()
            .as_bytes(),
        ));
        let f_rec = FakeTransport::new()
            .answering(recs_with_other)
            .answering(occ_ans(4242, "node", NPM_ARGS))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)));
        let (st_r1, i_r1, h_r1) = rcase(&f_rec, "h-rem-1", Some(3088));
        let a_r1 = tauri::test::mock_app();
        a_r1.manage(st_r1);
        let s_r1 = a_r1.state::<AppState>();
        {
            let _lc = lock_lifecycle(&s_r1).await.unwrap();
            stop_instance_for_removal(a_r1.handle(), &s_r1, &h_r1.id, &i_r1.id)
                .await
                .unwrap();
        }

        let f_run = FakeTransport::new()
            .answering(FakeAnswer::stdout(file_stdout(b"{}")))
            .answering(occ_ans(4242, "node", NPM_ARGS))
            .answering(FakeAnswer::stdout(marked(r#"{"started_at":117384720}"#)));
        let (st_r2, i_r2, h_r2) = rcase(&f_run, "h-rem-2", Some(3088));
        {
            let mut e = RunningInstance::new("h1", "web", Some(3088));
            e.remote = Some(rrun());
            st_r2.running.lock().await.insert("i-new".into(), e);
        }
        let a_r2 = tauri::test::mock_app();
        a_r2.manage(st_r2);
        let s_r2 = a_r2.state::<AppState>();
        {
            let _lc = lock_lifecycle(&s_r2).await.unwrap();
            stop_instance_for_removal(a_r2.handle(), &s_r2, &h_r2.id, &i_r2.id)
                .await
                .unwrap();
        }
    }
}
