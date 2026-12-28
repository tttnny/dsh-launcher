use crate::config::{DshInstance, Host};
use crate::ssh::RemoteHost;
use crate::{pstr, AppState};
use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::time::Duration;

pub const MODE_PORT_FORWARD: &str = "forward";
pub const MODE_DIRECT: &str = "direct";
pub const MODE_LOOPBACK: &str = "loopback";
pub const MODE_LAN: &str = "lan";
pub const MODE_PUBLIC: &str = "public";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LaunchAddressPreview {
    pub mode: String,
    pub address_kind: Option<String>,
    pub bind_host: Option<String>,
    pub access_host: Option<String>,
    pub listen_port: Option<u16>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchAddressSelection {
    Loopback,
    Lan,
    Public,
    PortForward,
    Direct,
}

impl LaunchAddressSelection {
    pub fn default_for(is_local: bool) -> Self {
        if is_local {
            Self::Loopback
        } else {
            Self::Direct
        }
    }

    pub fn from_mode(mode: Option<&str>, is_local: bool) -> Self {
        match mode.map(str::trim).filter(|m| !m.is_empty()) {
            None => Self::default_for(is_local),
            Some(MODE_LOOPBACK) => {
                if is_local {
                    Self::Loopback
                } else {
                    Self::PortForward
                }
            }
            Some(MODE_LAN) | Some(MODE_TAILSCALE_LEGACY) => {
                if is_local {
                    Self::Lan
                } else {
                    Self::Direct
                }
            }
            Some(MODE_PUBLIC) => {
                if is_local {
                    Self::Public
                } else {
                    Self::Direct
                }
            }
            Some(MODE_DIRECT) => {
                if is_local {
                    Self::Lan
                } else {
                    Self::Direct
                }
            }
            Some(MODE_PORT_FORWARD) | Some("default") | Some("custom") => {
                if is_local {
                    Self::Loopback
                } else {
                    Self::PortForward
                }
            }
            Some(_) => Self::default_for(is_local),
        }
    }

    pub fn for_host(mode: Option<&str>, host: &Host) -> Self {
        Self::from_mode(mode, host.builtin)
    }

    pub fn from_instance(inst: &DshInstance, host: &Host) -> Self {
        Self::for_host(inst.launch_address_mode.as_deref(), host)
    }

    pub fn storage(self) -> (Option<String>, Option<String>) {
        let m = match self {
            Self::Loopback => MODE_LOOPBACK,
            Self::Lan => MODE_LAN,
            Self::Public => MODE_PUBLIC,
            Self::PortForward => MODE_PORT_FORWARD,
            Self::Direct => MODE_DIRECT,
        };
        (Some(m.into()), None)
    }
}

const MODE_TAILSCALE_LEGACY: &str = "tailscale";

pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

pub fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || is_tailscale_ipv4(ip)
        || o[0] == 0
        || (o[0] == 192 && o[1] == 88 && o[2] == 99))
}

pub fn address_kind_of(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) if is_tailscale_ipv4(v4) => "Tailscale 地址".into(),
        IpAddr::V4(v4) if v4.is_private() => "局域网地址".into(),
        IpAddr::V4(v4) if is_public_ipv4(v4) => "公网地址".into(),
        IpAddr::V6(v6) if v6.is_unicast_link_local() => "局域网地址".into(),
        _ => "其他地址".into(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressPlan {
    pub bind_host: Option<String>,
    pub access_host: Option<String>,
}

impl AddressPlan {
    pub fn listen_port(&self, configured: Option<u16>) -> u16 {
        configured.unwrap_or(0)
    }

    pub fn format_url(&self, raw: &str) -> String {
        format_url_with_host(raw, self.access_host.as_deref())
    }

    pub fn is_direct(&self) -> bool {
        self.bind_host.is_some()
    }
}

pub fn format_url_with_host(raw: &str, access_host: Option<&str>) -> String {
    let (Some(ah), Ok(mut u)) = (access_host, reqwest::Url::parse(raw.trim())) else {
        return raw.to_string();
    };
    if u.set_host(Some(ah)).is_err() {
        return raw.to_string();
    }
    u.to_string()
}

pub fn port_forward_plan() -> AddressPlan {
    AddressPlan {
        bind_host: None,
        access_host: None,
    }
}

fn direct_plan_for_ip(ip: IpAddr) -> AddressPlan {
    let s = ip.to_string();
    AddressPlan {
        bind_host: Some(s.clone()),
        access_host: Some(s),
    }
}

pub fn local_lan_ipv4() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:80").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(v) if !v.is_loopback() => Some(v),
        _ => None,
    }
}

fn local_iface_ipv4s() -> Vec<Ipv4Addr> {
    #[cfg(unix)]
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut cur = head;
        while !cur.is_null() {
            let a = &*cur;
            if !a.ifa_addr.is_null() && (*a.ifa_addr).sa_family as libc::c_int == libc::AF_INET {
                let sa = &*(a.ifa_addr as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
                out.push(ip);
            }
            cur = a.ifa_next;
        }
        libc::freeifaddrs(head);
        out
    }
    #[cfg(not(unix))]
    {
        local_lan_ipv4().into_iter().collect()
    }
}

pub fn pick_local_public_ipv4(candidates: &[Ipv4Addr]) -> Option<Ipv4Addr> {
    candidates.iter().copied().find(|ip| is_public_ipv4(*ip))
}

pub fn local_public_ipv4() -> Option<Ipv4Addr> {
    pick_local_public_ipv4(&local_iface_ipv4s())
}

fn parse_tailscale_ip_output(raw: &str) -> Option<String> {
    for tok in raw.split_whitespace() {
        if let Ok(ip) = tok.parse::<Ipv4Addr>() {
            if is_tailscale_ipv4(ip) {
                return Some(ip.to_string());
            }
        }
    }
    None
}

fn parse_tailscale_status_json(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    if let Some(s) = v.get("BackendState").and_then(|b| b.as_str()) {
        if s != "Running" {
            return None;
        }
    }
    for ptr in ["/TailscaleIPs", "/Self/TailscaleIPs"] {
        if let Some(arr) = v.pointer(ptr).and_then(|a| a.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if let Some(ip) = parse_tailscale_ip_output(s) {
                        return Some(ip);
                    }
                }
            }
        }
    }
    None
}

const TS_LOCAL_CANDIDATES: [&str; 4] = [
    "tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
];

fn parse_ts_probe(raw: &str) -> Option<String> {
    parse_tailscale_ip_output(raw).or_else(|| parse_tailscale_status_json(raw))
}

pub fn parse_tailscale_backend_state(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    v.get("BackendState")
        .and_then(|b| b.as_str())
        .map(str::to_string)
}

fn tailscale_stopped_message(scope: &str, state: &str) -> String {
    format!("{scope}Tailscale 未连接（当前状态 {state}），请先开启 Tailscale 后重试")
}

pub fn decide_tailscale_probe(
    status_json: Option<&str>,
    ip_out: &str,
    status_text: &str,
    scope: &str,
) -> Option<(Option<String>, Option<String>)> {
    if let Some(js) = status_json {
        if let Some(bs) = parse_tailscale_backend_state(js) {
            if bs != "Running" {
                return Some((None, Some(tailscale_stopped_message(scope, &bs))));
            }
            if let Some(ip) = parse_tailscale_status_json(js).or_else(|| parse_ts_probe(ip_out)) {
                return Some((Some(ip), None));
            }
            return Some((
                None,
                Some(format!(
                    "{scope}Tailscale 状态为 Running，但未分配到可用的 IPv4 地址"
                )),
            ));
        }
    }
    if status_text.contains("Tailscale is stopped") || status_text.contains("Logged out") {
        return Some((None, Some(tailscale_stopped_message(scope, "Stopped"))));
    }
    None
}

async fn run_ts_cmd(bin: &str, args: &[&str]) -> Option<String> {
    let res = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::process::Command::new(bin)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match res {
        Ok(Ok(o)) if o.status.success() => Some(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(Ok(o)) => {
            let s = String::from_utf8_lossy(&o.stdout).into_owned();
            (!s.trim().is_empty()).then_some(s)
        }
        _ => None,
    }
}

pub async fn detect_local_tailscale() -> (Option<String>, Option<String>) {
    let mut saw_binary = false;
    for bin in TS_LOCAL_CANDIDATES {
        let st_json = run_ts_cmd(bin, &["status", "--json"]).await;
        if st_json.is_some() {
            saw_binary = true;
        }
        let ip_out = run_ts_cmd(bin, &["ip", "-4"]).await.unwrap_or_default();
        if !ip_out.is_empty() {
            saw_binary = true;
        }
        if let Some(d) = decide_tailscale_probe(st_json.as_deref(), &ip_out, "", "") {
            return d;
        }
        let st_txt = run_ts_cmd(bin, &["status"]).await.unwrap_or_default();
        if !st_txt.is_empty() {
            saw_binary = true;
        }
        if let Some(d) = decide_tailscale_probe(None, &ip_out, &st_txt, "") {
            return d;
        }
        if let Some(ip) = parse_ts_probe(&ip_out) {
            return (Some(ip), None);
        }
        if let Some(js) = &st_json {
            if let Some(ip) = parse_ts_probe(js) {
                return (Some(ip), None);
            }
        }
    }
    if saw_binary {
        (
            None,
            Some("未能获取 Tailscale IPv4 地址（Tailscale 可能未连接）".into()),
        )
    } else {
        (
            None,
            Some("未找到 Tailscale 命令（未安装或不在常见路径）".into()),
        )
    }
}

pub fn parse_remote_ts_script_output(raw: &str) -> (Option<String>, Option<String>) {
    let (mut js, mut ip, mut st) = (None::<String>, String::new(), String::new());
    for line in raw.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("__DSH_TS_JSON__") {
            js = Some(rest.to_string());
        } else if let Some(rest) = l.strip_prefix("__DSH_TS_IP__") {
            ip = rest.to_string();
        } else if let Some(rest) = l.strip_prefix("__DSH_TS_STATUS__") {
            st = rest.to_string();
        } else if l.starts_with("__DSH_TS_MISSING__") {
            return (
                None,
                Some("远程机器上未找到 Tailscale（tailscale CLI 不存在）".into()),
            );
        }
    }
    if let Some(d) = decide_tailscale_probe(js.as_deref(), &ip, &st, "远程机器的 ") {
        return d;
    }
    if let Some(found) = parse_ts_probe(&ip).or_else(|| js.as_deref().and_then(parse_ts_probe)) {
        return (Some(found), None);
    }
    if js.is_some() || !st.is_empty() || !ip.is_empty() {
        return (
            None,
            Some(
                "远程机器的 Tailscale 未连接或未分配 IPv4 地址，请在那台机器上开启 Tailscale"
                    .into(),
            ),
        );
    }
    (None, Some("远程机器上探测 Tailscale 没有返回结果".into()))
}

pub async fn detect_tailscale_for_host(
    state: &AppState,
    host: &Host,
) -> (Option<String>, Option<String>) {
    if host.builtin {
        return detect_local_tailscale().await;
    }
    let rh = match RemoteHost::of(host, &state.data_dir) {
        Ok(r) => r,
        Err(e) => {
            return (
                None,
                Some(format!("无法连接远程主机探测 Tailscale：{}", e.message)),
            );
        }
    };
    match state.rem(&rh).tailscale_probe().await {
        Ok(o) if o.status == 0 => parse_remote_ts_script_output(&o.stdout),
        Ok(o) => (
            None,
            Some(format!(
                "在「{}」上探测 Tailscale 失败（退出码 {}）",
                host.display_name, o.status
            )),
        ),
        Err(e) => (
            None,
            Some(format!(
                "无法通过 SSH 探测「{}」的 Tailscale：{e}",
                host.display_name
            )),
        ),
    }
}

pub(crate) async fn resolve_remote_ip(
    state: &AppState,
    host: &Host,
) -> Result<(IpAddr, String), String> {
    let rh = RemoteHost::of(host, &state.data_dir).map_err(|e| e.to_string())?;
    let target = rh.target.clone();
    let ip = tokio::task::spawn_blocking(move || crate::ssh::ssh_connection_ip(&target))
        .await
        .map_err(|e| format!("解析 SSH 连接地址任务异常：{e}"))??;
    if !ip.is_loopback() {
        if let IpAddr::V4(v4) = ip {
            if is_tailscale_ipv4(v4) {
                let (ts_ip, ts_err) = detect_tailscale_for_host(state, host).await;
                if ts_ip.is_none() {
                    return Err(ts_err.unwrap_or_else(|| {
                        "SSH 使用 Tailscale 地址连接，但远程机器的 Tailscale 未连接或未分配到 IPv4 地址".into()
                    }));
                }
            }
        }
    }
    if ip.is_loopback() {
        return Err(format!(
            "SSH 目标解析为回环地址 {ip}（可能通过 ProxyCommand 转发），不支持 IP 直连，请改用端口转发"
        ));
    }
    let kind = address_kind_of(ip);
    Ok((ip, kind))
}

pub(crate) async fn resolve_selection_target(
    state: &AppState,
    host: &Host,
    sel: LaunchAddressSelection,
) -> Result<(Option<IpAddr>, String), String> {
    match sel {
        LaunchAddressSelection::Loopback => {
            Ok((Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), "回环地址".into()))
        }
        LaunchAddressSelection::PortForward => Ok((None, String::new())),
        LaunchAddressSelection::Lan => {
            if let Some(ip) = local_lan_ipv4().map(IpAddr::V4) {
                return Ok((Some(ip), address_kind_of(ip)));
            }
            let ts = detect_local_tailscale().await.0;
            let ts_ip = ts.and_then(|s| s.parse::<Ipv4Addr>().ok()).map(IpAddr::V4);
            ts_ip
                .map(|ip| {
                    let k = address_kind_of(ip);
                    (Some(ip), k)
                })
                .ok_or_else(|| "未探测到本机可用的局域网 IPv4 地址，无法使用局域网模式".to_string())
        }
        LaunchAddressSelection::Public => {
            let ip = local_public_ipv4()
                .map(IpAddr::V4)
                .ok_or_else(|| "本机未检测到公网 IP，请改用局域网".to_string())?;
            Ok((Some(ip), address_kind_of(ip)))
        }
        LaunchAddressSelection::Direct => {
            let (ip, kind) = resolve_remote_ip(state, host).await?;
            Ok((Some(ip), kind))
        }
    }
}

pub async fn resolve_plan_for_instance(
    state: &AppState,
    host: &Host,
    inst: &DshInstance,
    prof: &str,
    remote_home: Option<&Path>,
) -> Result<AddressPlan, String> {
    let sel = LaunchAddressSelection::from_instance(inst, host);
    if matches!(
        sel,
        LaunchAddressSelection::PortForward | LaunchAddressSelection::Loopback
    ) {
        return Ok(port_forward_plan());
    }
    let web = is_web_instance(inst, prof, state, host, remote_home).await;
    if !web {
        crate::bail!(
            "启动地址直连仅对 Web 类型的 Profile 生效（当前 Profile「{prof}」不是 Web 应用）"
        );
    }
    let (ip, _) = resolve_selection_target(state, host, sel).await?;
    Ok(match ip {
        Some(ip) => direct_plan_for_ip(ip),
        None => port_forward_plan(),
    })
}

async fn is_web_instance(
    inst: &DshInstance,
    prof: &str,
    state: &AppState,
    host: &Host,
    remote_home: Option<&Path>,
) -> bool {
    if prof == "web" {
        return true;
    }
    if host.builtin {
        let cfg = state.cfg();
        if let Some(h) = cfg.homes.iter().find(|h| h.id == inst.home_id) {
            return crate::process::local_profile_is_web(&h.path, prof);
        }
        return prof != "headless";
    }
    if let (Some(rh), Some(hp)) = (
        RemoteHost::of(host, &state.data_dir).ok(),
        remote_home.map(pstr),
    ) {
        let pkg = format!("{hp}/profiles/{prof}/package.json");
        if let Ok(files) = state.rem(&rh).read_files(&[pkg]).await {
            return crate::process::remote_pkg_is_web(files.first().and_then(|b| b.as_deref()));
        }
    }
    prof != "headless"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_local_and_remote_modes_and_legacy_migration() {
        assert_eq!(
            LaunchAddressSelection::from_mode(None, true),
            LaunchAddressSelection::Loopback
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some(""), true),
            LaunchAddressSelection::Loopback
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("default"), true),
            LaunchAddressSelection::Loopback
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("custom"), true),
            LaunchAddressSelection::Loopback
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("direct"), true),
            LaunchAddressSelection::Lan
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("tailscale"), true),
            LaunchAddressSelection::Lan
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("lan"), true),
            LaunchAddressSelection::Lan
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("public"), true),
            LaunchAddressSelection::Public
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("loopback"), true),
            LaunchAddressSelection::Loopback
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("forward"), true),
            LaunchAddressSelection::Loopback
        );

        assert_eq!(
            LaunchAddressSelection::from_mode(None, false),
            LaunchAddressSelection::Direct
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some(""), false),
            LaunchAddressSelection::Direct
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("default"), false),
            LaunchAddressSelection::PortForward
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("forward"), false),
            LaunchAddressSelection::PortForward
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("direct"), false),
            LaunchAddressSelection::Direct
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("tailscale"), false),
            LaunchAddressSelection::Direct
        );
        assert_eq!(
            LaunchAddressSelection::from_mode(Some("loopback"), false),
            LaunchAddressSelection::PortForward
        );

        assert_eq!(
            LaunchAddressSelection::Loopback.storage().0.as_deref(),
            Some("loopback")
        );
        assert_eq!(
            LaunchAddressSelection::Lan.storage().0.as_deref(),
            Some("lan")
        );
        assert_eq!(
            LaunchAddressSelection::Public.storage().0.as_deref(),
            Some("public")
        );
        assert_eq!(
            LaunchAddressSelection::PortForward.storage().0.as_deref(),
            Some("forward")
        );
        assert_eq!(
            LaunchAddressSelection::Direct.storage().0.as_deref(),
            Some("direct")
        );
    }

    #[test]
    fn public_ipv4_classification_excludes_private_and_tailscale() {
        for s in [
            "8.8.8.8",
            "47.98.1.2",
            "93.184.216.34",
            "100.63.1.5",
            "100.128.1.5",
        ] {
            assert!(is_public_ipv4(s.parse().unwrap()), "{s} should be public");
        }
        for s in [
            "127.0.0.1",
            "10.0.0.7",
            "172.20.148.15",
            "192.168.1.20",
            "169.254.1.5",
            "100.64.0.1",
            "100.100.1.2",
            "100.127.255.255",
            "0.0.0.0",
            "224.0.0.1",
        ] {
            assert!(
                !is_public_ipv4(s.parse().unwrap()),
                "{s} should not be public"
            );
        }
        assert_eq!(
            pick_local_public_ipv4(&[
                "127.0.0.1".parse().unwrap(),
                "172.20.10.2".parse().unwrap(),
                "100.90.1.2".parse().unwrap(),
                "47.98.1.9".parse().unwrap(),
            ])
            .map(|ip| ip.to_string()),
            Some("47.98.1.9".into())
        );
        assert!(pick_local_public_ipv4(&[
            "192.168.1.10".parse().unwrap(),
            "100.64.1.2".parse().unwrap(),
        ])
        .is_none());
    }

    #[test]
    fn direct_ip_classification_and_url_rewrite() {
        assert_eq!(
            address_kind_of("100.64.5.6".parse().unwrap()),
            "Tailscale 地址"
        );
        assert_eq!(
            address_kind_of("192.168.1.20".parse().unwrap()),
            "局域网地址"
        );
        assert_eq!(address_kind_of("10.0.0.7".parse().unwrap()), "局域网地址");
        assert_eq!(address_kind_of("47.98.1.2".parse().unwrap()), "公网地址");
        for ip_s in ["100.64.5.6", "192.168.1.20", "47.98.1.2", "127.0.0.1"] {
            let plan = direct_plan_for_ip(ip_s.parse().unwrap());
            assert_eq!(plan.bind_host.as_deref(), Some(ip_s));
            assert_eq!(
                plan.format_url("http://127.0.0.1:3123/?token=abc"),
                format!("http://{ip_s}:3123/?token=abc")
            );
            assert!(plan.is_direct());
        }
        assert!(!port_forward_plan().is_direct());
    }

    #[test]
    fn tailscale_backend_state_and_script_parsing() {
        assert_eq!(
            parse_tailscale_status_json(
                r#"{"BackendState":"Running","TailscaleIPs":["100.90.1.2","fd7a::1"]}"#
            ),
            Some("100.90.1.2".into())
        );
        assert_eq!(
            parse_tailscale_status_json(
                r#"{"BackendState":"Stopped","TailscaleIPs":["100.90.1.2"]}"#
            ),
            None
        );
        assert_eq!(
            parse_remote_ts_script_output("__DSH_TS_IP__100.120.30.40\n")
                .0
                .as_deref(),
            Some("100.120.30.40")
        );
        assert!(parse_remote_ts_script_output("__DSH_TS_MISSING__1\n")
            .0
            .is_none());
        let stopped_json = r#"{"BackendState":"Stopped","TailscaleIPs":["100.65.204.99"]}"#;
        let (ip, err) =
            decide_tailscale_probe(Some(stopped_json), "100.65.204.99\n", "", "远程机器的 ")
                .unwrap();
        assert!(ip.is_none());
        assert!(err.unwrap().contains("Stopped"));
        let remote_out = format!("__DSH_TS_JSON__{stopped_json}\n__DSH_TS_IP__100.65.204.99\n");
        assert_eq!(parse_remote_ts_script_output(&remote_out).0, None);
        assert!(parse_tailscale_backend_state("not json").is_none());
    }
}
