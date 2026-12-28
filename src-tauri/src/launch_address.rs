use crate::config::{DshInstance, Host};
use crate::ssh::RemoteHost;
use crate::{pstr, AppState};
use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::time::Duration;

pub const MODE_PORT_FORWARD: &str = "default";
pub const MODE_DIRECT: &str = "direct";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchAddressSelection {
    PortForward,
    Direct,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LaunchAddressPreview {
    pub mode: String,
    pub address_kind: Option<String>,
    pub bind_host: Option<String>,
    pub access_host: Option<String>,
    pub listen_port: Option<u16>,
    pub error: Option<String>,
}

impl LaunchAddressSelection {
    pub fn from_instance(inst: &DshInstance) -> Self {
        Self::normalize(inst.launch_address_mode.as_deref())
    }

    pub fn normalize(mode: Option<&str>) -> Self {
        match mode.map(str::trim) {
            Some(MODE_DIRECT) | Some("tailscale") => Self::Direct,
            _ => Self::PortForward,
        }
    }

    pub fn storage(self) -> (Option<String>, Option<String>) {
        match self {
            Self::PortForward => (None, None),
            Self::Direct => (Some(MODE_DIRECT.into()), None),
        }
    }
}

pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

pub fn address_kind_of(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) if is_tailscale_ipv4(v4) => "Tailscale 地址".into(),
        IpAddr::V4(v4) if v4.is_private() => "局域网地址".into(),
        IpAddr::V6(v6) if v6.is_unicast_link_local() => "局域网地址".into(),
        _ => "公网地址".into(),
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

fn pick_direct_ip_from(
    host: &Host,
    ssh_ip: Option<IpAddr>,
    local_lan: Option<IpAddr>,
    local_ts: Option<IpAddr>,
) -> Result<IpAddr, String> {
    if !host.builtin {
        return ssh_ip.ok_or_else(|| {
            format!(
                "无法确定「{}」的 SSH 实际连接地址 IP，请检查 SSH 目标地址配置",
                host.display_name
            )
        });
    }
    local_lan.or(local_ts).ok_or_else(|| {
        "未探测到本机可用的局域网 IP 或 Tailscale IPv4 地址，无法使用 IP 直连".into()
    })
}

pub fn local_lan_ipv4() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:80").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(v) if !v.is_loopback() => Some(v),
        _ => None,
    }
}

pub fn parse_tailscale_ip_output(raw: &str) -> Option<String> {
    for tok in raw.split_whitespace() {
        if let Ok(ip) = tok.parse::<Ipv4Addr>() {
            if is_tailscale_ipv4(ip) {
                return Some(ip.to_string());
            }
        }
    }
    None
}

pub fn parse_tailscale_status_json(raw: &str) -> Option<String> {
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

pub(crate) async fn resolve_connection_ip(
    state: &AppState,
    host: &Host,
) -> Result<(IpAddr, String), String> {
    if host.builtin {
        let ts = detect_local_tailscale().await.0;
        let ts_ip = ts.and_then(|s| s.parse::<Ipv4Addr>().ok()).map(IpAddr::V4);
        let ip = pick_direct_ip_from(host, None, local_lan_ipv4().map(IpAddr::V4), ts_ip)?;
        let kind = address_kind_of(ip);
        return Ok((ip, kind));
    }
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

pub async fn resolve_plan_for_instance(
    state: &AppState,
    host: &Host,
    inst: &DshInstance,
    prof: &str,
    remote_home: Option<&Path>,
) -> Result<AddressPlan, String> {
    let sel = LaunchAddressSelection::from_instance(inst);
    if sel == LaunchAddressSelection::PortForward {
        return Ok(port_forward_plan());
    }
    let web = is_web_instance(inst, prof, state, host, remote_home).await;
    if !web {
        crate::bail!("IP 直连仅对 Web 类型的 Profile 生效（当前 Profile「{prof}」不是 Web 应用）");
    }
    let (ip, _) = resolve_connection_ip(state, host).await?;
    Ok(direct_plan_for_ip(ip))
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
    fn selection_legacy_migration_and_storage() {
        for m in [
            None,
            Some("default"),
            Some("custom"),
            Some("unknown"),
            Some(""),
        ] {
            assert_eq!(
                LaunchAddressSelection::normalize(m),
                LaunchAddressSelection::PortForward
            );
            assert_eq!(LaunchAddressSelection::normalize(m).storage(), (None, None));
        }
        assert_eq!(
            LaunchAddressSelection::normalize(Some("tailscale")),
            LaunchAddressSelection::Direct
        );
        assert_eq!(
            LaunchAddressSelection::normalize(Some("direct")),
            LaunchAddressSelection::Direct
        );
        assert_eq!(
            LaunchAddressSelection::Direct.storage(),
            (Some("direct".into()), None)
        );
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
        assert_eq!(address_kind_of("203.0.113.7".parse().unwrap()), "公网地址");
        for ip_s in ["100.64.5.6", "192.168.1.20", "203.0.113.7"] {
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

    #[test]
    fn direct_ip_pick_rules() {
        let mut local = Host::local();
        local.builtin = true;
        let lan: IpAddr = "192.168.31.9".parse().unwrap();
        let ts: IpAddr = "100.90.1.2".parse().unwrap();
        assert_eq!(
            pick_direct_ip_from(&local, None, Some(lan), Some(ts)).unwrap(),
            lan
        );
        assert_eq!(
            pick_direct_ip_from(&local, None, None, Some(ts)).unwrap(),
            ts
        );
        assert!(pick_direct_ip_from(&local, None, None, None).is_err());
        let rem = crate::test_support::host("h1", "lab", None);
        assert!(pick_direct_ip_from(&rem, None, Some(lan), Some(ts)).is_err());
        assert_eq!(
            pick_direct_ip_from(&rem, Some(ts), Some(lan), None).unwrap(),
            ts
        );
        assert!("not-an-ip".parse::<IpAddr>().is_err());
    }
}
