use crate::config::{DshInstance, Host};
use crate::ssh::RemoteHost;
use crate::{ensure, pstr, AppState};
use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::time::Duration;

pub const MODE_DEFAULT: &str = "default";
pub const MODE_TAILSCALE: &str = "tailscale";
pub const MODE_CUSTOM: &str = "custom";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchAddressSelection {
    Default,
    Tailscale(Option<String>),
    Custom(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LaunchAddressPreview {
    pub mode: String,
    pub tailscale_ip: Option<String>,
    pub tailscale_error: Option<String>,
    pub bind_host: Option<String>,
    pub public_url: Option<String>,
    pub trusted_hosts: Vec<String>,
    pub access_host: Option<String>,
    pub listen_port: Option<u16>,
    pub error: Option<String>,
}

impl LaunchAddressSelection {
    pub fn from_instance(inst: &DshInstance) -> Result<Self, String> {
        Self::parse(
            inst.launch_address_mode.as_deref(),
            inst.launch_address_value.as_deref(),
        )
    }

    pub fn parse(mode: Option<&str>, value: Option<&str>) -> Result<Self, String> {
        let m = mode
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(MODE_DEFAULT);
        let v = value.unwrap_or("").trim();
        match m {
            MODE_DEFAULT => Ok(Self::Default),
            MODE_TAILSCALE => {
                if v.is_empty() {
                    Ok(Self::Tailscale(None))
                } else {
                    Ok(Self::Tailscale(Some(normalize_tailscale_ip(v)?)))
                }
            }
            MODE_CUSTOM => {
                ensure!(
                    !v.is_empty(),
                    "启动地址不能为空：请填写公网 IP、域名或 http(s):// 地址"
                );
                Ok(Self::Custom(validate_custom_input(v)?))
            }
            other => Err(format!("未知的启动地址方式：{other}")),
        }
    }

    pub fn storage(&self) -> (Option<String>, Option<String>) {
        match self {
            Self::Default => (None, None),
            Self::Tailscale(Some(ip)) => (Some(MODE_TAILSCALE.into()), Some(ip.clone())),
            Self::Tailscale(None) => (Some(MODE_TAILSCALE.into()), None),
            Self::Custom(v) => (Some(MODE_CUSTOM.into()), Some(v.clone())),
        }
    }
}

pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

fn url_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

pub fn normalize_tailscale_ip(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    ensure!(!s.is_empty(), "Tailscale 地址为空");
    ensure!(
        s.parse::<Ipv4Addr>().ok().is_some_and(is_tailscale_ipv4),
        "「{s}」不是 Tailscale IPv4 地址（应在 100.64.0.0 到 100.127.255.255 之间），请核对"
    );
    Ok(s.to_string())
}

fn validate_public_url(raw: &str) -> Result<String, String> {
    ensure!(
        !raw.chars().any(|c| (c as u32) <= 0x20 || c as u32 == 0x7f),
        "地址不能包含空格或控制字符"
    );
    ensure!(
        raw.starts_with("http://") || raw.starts_with("https://"),
        "对外地址必须是 http:// 或 https:// 开头的绝对地址：{raw}"
    );
    ensure!(
        !raw.contains('?') && !raw.contains('#'),
        "对外地址不能包含 ? 或 #"
    );
    let after = &raw[raw.find("://").unwrap() + 3..];
    let authority = after.split(['/', '\\']).next().unwrap_or("");
    ensure!(
        !authority.is_empty(),
        "对外地址在 http(s):// 后必须带主机名"
    );
    ensure!(!authority.contains('@'), "对外地址不能包含用户名或密码");
    let mut u = reqwest::Url::parse(raw).map_err(|e| format!("对外地址无法解析：{e}"))?;
    ensure!(
        matches!(u.scheme(), "http" | "https"),
        "对外地址只支持 http 或 https"
    );
    let h = u.host_str().unwrap_or("");
    ensure!(!h.is_empty(), "对外地址缺少有效主机名");
    ensure!(
        !h.eq_ignore_ascii_case("localhost"),
        "对外地址不能是 localhost：跨设备访问请填写局域网/公网 IP 或域名"
    );
    if let Ok(ip) = h.parse::<IpAddr>() {
        ensure!(
            !ip.is_unspecified(),
            "对外地址不能是 0.0.0.0 或 :: 通配地址"
        );
    }
    u.set_query(None);
    u.set_fragment(None);
    if !u.path().ends_with('/') {
        let p = format!("{}/", u.path());
        u.set_path(&p);
    }
    Ok(u.to_string())
}

fn is_domain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.starts_with('.')
        && !s.ends_with('.')
        && !s.contains("..")
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

fn validate_port(raw: &str) -> Result<u16, String> {
    ensure!(
        !raw.is_empty()
            && raw.bytes().all(|b| b.is_ascii_digit())
            && (raw == "0" || !raw.starts_with('0')),
        "端口必须是数字：{raw}"
    );
    let p: u16 = raw
        .parse()
        .map_err(|_| format!("端口超出范围（1-65535）：{raw}"))?;
    ensure!(p > 0, "端口必须在 1-65535 之间");
    Ok(p)
}

pub fn validate_custom_input(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.starts_with("http://") || s.starts_with("https://") {
        return validate_public_url(s);
    }
    ensure!(
        !s.chars().any(|c| (c as u32) <= 0x20 || c as u32 == 0x7f),
        "地址不能包含空格或控制字符"
    );
    ensure!(
        !s.contains(['/', '\\', '@', '?', '#']),
        "自定义地址只能是 IP、域名（可带端口）或 http(s):// 地址，不能包含路径或多余字符"
    );
    if let Ok(ip) = s.parse::<IpAddr>() {
        ensure!(
            !ip.is_unspecified(),
            "监听地址不能是 {s} 通配地址（dsh 拒绝 0.0.0.0 / ::）"
        );
        return Ok(ip.to_string());
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (ip_s, port_part) = rest
            .split_once(']')
            .ok_or_else(|| format!("IPv6 地址的方括号没有闭合：{s}"))?;
        let ip: Ipv6Addr = ip_s.parse().map_err(|_| format!("无效的 IPv6 地址：{s}"))?;
        ensure!(!ip.is_unspecified(), "监听地址不能是 :: 通配地址");
        if port_part.is_empty() {
            return Ok(format!("[{ip}]"));
        }
        let port_s = port_part
            .strip_prefix(':')
            .ok_or_else(|| format!("IPv6 地址括号后只能跟端口：{s}"))?;
        return Ok(format!("[{ip}]:{}", validate_port(port_s)?));
    }
    ensure!(s.matches(':').count() <= 1, "无效的地址格式：{s}");
    let (host_s, port_opt) = match s.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (s, None),
    };
    ensure!(
        host_s.parse::<Ipv4Addr>().is_ok()
            || (is_domain(host_s) && !host_s.eq_ignore_ascii_case("localhost")),
        "「{host_s}」不是有效的非本机 IP 或域名"
    );
    let host_out = host_s
        .parse::<Ipv4Addr>()
        .map(|v| v.to_string())
        .unwrap_or_else(|_| host_s.to_ascii_lowercase());
    match port_opt {
        Some(p) => Ok(format!("{host_out}:{}", validate_port(p)?)),
        None => Ok(host_out),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressPlan {
    pub bind_host: Option<String>,
    pub public_url: Option<String>,
    pub trusted_hosts: Vec<String>,
    pub access_host: Option<String>,
    pub explicit_port: Option<u16>,
}

impl AddressPlan {
    pub fn listen_port(&self, configured: Option<u16>) -> u16 {
        configured.or(self.explicit_port).unwrap_or(0)
    }

    pub fn format_url(&self, raw: &str) -> String {
        let Ok(mut u) = reqwest::Url::parse(raw.trim()) else {
            return raw.to_string();
        };
        if let Some(pub_root) = &self.public_url {
            if let Ok(mut target) = reqwest::Url::parse(pub_root) {
                target.set_query(u.query());
                return target.to_string();
            }
        }
        if let Some(ah) = self.access_host.as_deref() {
            if u.set_host(Some(ah)).is_err() {
                return raw.to_string();
            }
            let _ = u.set_port(self.explicit_port.or_else(|| u.port()));
            return u.to_string();
        }
        raw.to_string()
    }

    pub fn is_custom(&self) -> bool {
        self.bind_host.is_some() || self.public_url.is_some() || !self.trusted_hosts.is_empty()
    }
}

pub(crate) fn remote_url_plan(
    access_host: Option<&str>,
    public_url: Option<String>,
    explicit_port: Option<u16>,
) -> Option<AddressPlan> {
    access_host.map(|ah| AddressPlan {
        bind_host: None,
        public_url,
        trusted_hosts: Vec::new(),
        access_host: Some(ah.to_string()),
        explicit_port,
    })
}

pub fn plan_for_selection(
    sel: &LaunchAddressSelection,
    port: u16,
    tailscale_ip: Option<&str>,
) -> Result<AddressPlan, String> {
    match sel {
        LaunchAddressSelection::Default => Ok(AddressPlan {
            bind_host: None,
            public_url: None,
            trusted_hosts: Vec::new(),
            access_host: None,
            explicit_port: None,
        }),
        LaunchAddressSelection::Tailscale(manual) => {
            let ip = match manual {
                Some(m) => normalize_tailscale_ip(m)?,
                None => normalize_tailscale_ip(tailscale_ip.ok_or("未探测到 Tailscale IPv4 地址：请确认 Tailscale 已启动并连接，或在输入框手动填写 100.x.x.x 地址")?)?,
            };
            Ok(AddressPlan {
                bind_host: Some(ip.clone()),
                public_url: None,
                trusted_hosts: Vec::new(),
                access_host: Some(ip),
                explicit_port: None,
            })
        }
        LaunchAddressSelection::Custom(v) => plan_custom(v, port),
    }
}

fn plan_custom(raw: &str, port: u16) -> Result<AddressPlan, String> {
    let v = validate_custom_input(raw)?;
    if v.starts_with("http://") || v.starts_with("https://") {
        let pub_url = validate_public_url(&v)?;
        let u = reqwest::Url::parse(&pub_url).map_err(|e| format!("对外地址无法解析：{e}"))?;
        let host = u.host_str().unwrap_or("");
        let bare = host.trim_matches(['[', ']']).to_string();
        let is_ip = bare.parse::<IpAddr>().is_ok();
        return Ok(AddressPlan {
            bind_host: None,
            public_url: Some(pub_url),
            trusted_hosts: if is_ip {
                Vec::new()
            } else {
                vec![bare.clone()]
            },
            access_host: Some(bare),
            explicit_port: u.port(),
        });
    }
    let (host_part, port_opt) = if let Some(rest) = v.strip_prefix('[') {
        let end = rest.find(']').unwrap();
        let ip = &rest[..end];
        let p = rest[end + 1..]
            .strip_prefix(':')
            .map(validate_port)
            .transpose()?;
        (ip.to_string(), p)
    } else if let Some((h, p)) = v.split_once(':') {
        (h.to_string(), Some(validate_port(p)?))
    } else {
        (v.clone(), None)
    };
    let is_ip = host_part.parse::<IpAddr>().is_ok();
    let eff_port = if port != 0 { Some(port) } else { port_opt };
    let (bind_host, public_url, trusted_hosts) = if is_ip {
        (Some(host_part.clone()), None, Vec::new())
    } else {
        let pub_u = eff_port.map(|p| root_url(&host_part, p));
        (None, pub_u, vec![host_part.clone()])
    };
    Ok(AddressPlan {
        bind_host,
        public_url,
        trusted_hosts,
        access_host: Some(host_part),
        explicit_port: port_opt,
    })
}

fn root_url(host: &str, port: u16) -> String {
    if port == 80 {
        format!("http://{}/", url_host(host))
    } else {
        format!("http://{}:{port}/", url_host(host))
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
    format!("{scope}Tailscale 未连接（当前状态 {state}），请先开启 Tailscale 或在输入框手动填写 100.x.x.x 地址")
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
                Some(format!("{scope}Tailscale 状态为 Running，但未分配到可用的 IPv4 地址，可手动填写 100.x.x.x 地址")),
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
        (None, Some("未能获取 Tailscale IPv4 地址（Tailscale 可能未连接），可在输入框手动填写 100.x.x.x 地址".into()))
    } else {
        (None, Some("未找到 Tailscale 命令（未安装或不在常见路径），可在输入框手动填写 Tailscale 的 100.x.x.x 地址".into()))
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
            return (None, Some("远程机器上未找到 Tailscale（tailscale CLI 不存在），可手动填写该机的 Tailscale 100.x.x.x 地址".into()));
        }
    }
    if let Some(d) = decide_tailscale_probe(js.as_deref(), &ip, &st, "远程机器的 ") {
        return d;
    }
    if let Some(found) = parse_ts_probe(&ip).or_else(|| js.as_deref().and_then(parse_ts_probe)) {
        return (Some(found), None);
    }
    if js.is_some() || !st.is_empty() || !ip.is_empty() {
        return (None, Some("远程机器的 Tailscale 未连接或未分配 IPv4 地址，请在那台机器上连接 Tailscale，或手动填写 100.x.x.x 地址".into()));
    }
    (
        None,
        Some(
            "远程机器上探测 Tailscale 没有返回结果，可手动填写该机的 Tailscale 100.x.x.x 地址"
                .into(),
        ),
    )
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
                Some(format!(
                    "无法连接远程主机探测 Tailscale：{}（可手动填写）",
                    e.message
                )),
            )
        }
    };
    match state.rem(&rh).tailscale_probe().await {
        Ok(o) if o.status == 0 => parse_remote_ts_script_output(&o.stdout),
        Ok(o) => (
            None,
            Some(format!(
                "在「{}」上探测 Tailscale 失败（退出码 {}），可手动填写 100.x.x.x 地址",
                host.display_name, o.status
            )),
        ),
        Err(e) => (
            None,
            Some(format!(
                "无法通过 SSH 探测「{}」的 Tailscale：{e}（可手动填写）",
                host.display_name
            )),
        ),
    }
}

pub async fn resolve_plan_for_instance(
    state: &AppState,
    host: &Host,
    inst: &DshInstance,
    prof: &str,
    remote_home: Option<&Path>,
) -> Result<AddressPlan, String> {
    let sel = LaunchAddressSelection::from_instance(inst)?;
    if sel == LaunchAddressSelection::Default {
        return plan_for_selection(&sel, 0, None);
    }
    let web = is_web_instance(inst, prof, state, host, remote_home).await;
    if !web {
        crate::bail!("启动地址仅对 Web 类型的 Profile 生效（当前 Profile「{prof}」不是 Web 应用）");
    }
    let port = inst.port.unwrap_or(0);
    let ts = match &sel {
        LaunchAddressSelection::Tailscale(Some(ip)) => Some(ip.clone()),
        LaunchAddressSelection::Tailscale(None) => {
            let (ip, err) = detect_tailscale_for_host(state, host).await;
            if ip.is_none() {
                crate::bail!(
                    "{}",
                    err.unwrap_or_else(|| "未探测到 Tailscale 地址".into())
                );
            }
            ip
        }
        LaunchAddressSelection::Custom(_) | LaunchAddressSelection::Default => None,
    };
    let mut plan = plan_for_selection(&sel, port, ts.as_deref())?;
    if let Some(eport) = plan.explicit_port {
        if inst.port.is_none() {
            plan.explicit_port = Some(eport);
        }
    }
    Ok(plan)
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
    fn selection_parse_and_storage_roundtrip() {
        assert_eq!(
            LaunchAddressSelection::parse(None, None).unwrap(),
            LaunchAddressSelection::Default
        );
        assert_eq!(
            LaunchAddressSelection::parse(Some("tailscale"), None).unwrap(),
            LaunchAddressSelection::Tailscale(None)
        );
        assert_eq!(
            LaunchAddressSelection::parse(Some("tailscale"), Some("100.101.2.3")).unwrap(),
            LaunchAddressSelection::Tailscale(Some("100.101.2.3".into()))
        );
        assert!(LaunchAddressSelection::parse(Some("tailscale"), Some("192.168.1.5")).is_err());
        assert!(LaunchAddressSelection::parse(Some("custom"), Some("")).is_err());
        assert!(LaunchAddressSelection::parse(Some("bogus"), None).is_err());
        assert_eq!(
            LaunchAddressSelection::Tailscale(None).storage(),
            (Some("tailscale".into()), None)
        );
        assert_eq!(LaunchAddressSelection::Default.storage(), (None, None));
    }

    #[test]
    fn custom_validation_accepts_valid_and_rejects_bad() {
        for ok in [
            "1.2.3.4",
            "example.com",
            "example.com:8443",
            "https://app.example.com/harness",
            "http://203.0.113.7:8080",
            "[2001:db8::1]:3080",
        ] {
            assert!(validate_custom_input(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "0.0.0.0",
            "::",
            "localhost",
            "http://localhost/",
            "https://",
            "http://u:p@example.com/",
            "http://example.com/?x=1",
            "example.com/path",
            "example.com:0",
            "example.com:65536",
            "-evil.com",
        ] {
            assert!(validate_custom_input(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn plans_bind_public_and_access_correctly() {
        let d = plan_for_selection(&LaunchAddressSelection::Default, 0, None).unwrap();
        assert_eq!(d.bind_host, None);
        assert_eq!(d.public_url, None);

        let ts = plan_for_selection(
            &LaunchAddressSelection::Tailscale(None),
            3088,
            Some("100.64.5.6"),
        )
        .unwrap();
        assert_eq!(ts.bind_host.as_deref(), Some("100.64.5.6"));
        assert_eq!(ts.public_url, None);
        assert_eq!(ts.access_host.as_deref(), Some("100.64.5.6"));
        assert!(ts.trusted_hosts.is_empty());
        assert!(plan_for_selection(&LaunchAddressSelection::Tailscale(None), 3088, None).is_err());

        let cip = plan_for_selection(
            &LaunchAddressSelection::Custom("203.0.113.7".into()),
            3088,
            None,
        )
        .unwrap();
        assert_eq!(cip.bind_host.as_deref(), Some("203.0.113.7"));
        assert_eq!(cip.access_host.as_deref(), Some("203.0.113.7"));

        let curl = plan_for_selection(
            &LaunchAddressSelection::Custom("https://app.example.com/dsh".into()),
            3088,
            None,
        )
        .unwrap();
        assert_eq!(
            curl.public_url.as_deref(),
            Some("https://app.example.com/dsh/")
        );
        assert_eq!(curl.trusted_hosts, vec!["app.example.com"]);
        assert_eq!(curl.access_host.as_deref(), Some("app.example.com"));
        assert_eq!(
            curl.format_url("http://127.0.0.1:3088/?token=abc"),
            "https://app.example.com/dsh/?token=abc"
        );

        let ts_fmt = ts.format_url("http://100.64.5.6:3123/?token=t1");
        assert_eq!(ts_fmt, "http://100.64.5.6:3123/?token=t1");
    }

    #[test]
    fn tailscale_parsing_and_script_parsing_work() {
        assert_eq!(
            parse_tailscale_ip_output("100.101.102.103\n"),
            Some("100.101.102.103".into())
        );
        assert_eq!(parse_tailscale_ip_output("fd7a:115c::1 192.168.1.2"), None);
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
        let (ip_none, err_msg) = parse_remote_ts_script_output("__DSH_TS_MISSING__1\n");
        assert!(ip_none.is_none() && err_msg.unwrap().contains("Tailscale"));
        let ts_p = plan_for_selection(
            &LaunchAddressSelection::Tailscale(None),
            3088,
            Some("100.64.5.6"),
        )
        .unwrap();
        assert_eq!(
            ts_p.format_url("http://127.0.0.1:3088/?token=abc"),
            "http://100.64.5.6:3088/?token=abc"
        );
        let ts0 = plan_for_selection(
            &LaunchAddressSelection::Tailscale(None),
            0,
            Some("100.64.5.6"),
        )
        .unwrap();
        assert_eq!(
            ts0.format_url("http://127.0.0.1:3123/?token=abc"),
            "http://100.64.5.6:3123/?token=abc"
        );
        let dom = plan_for_selection(
            &LaunchAddressSelection::Custom("dsh.example.com".into()),
            0,
            None,
        )
        .unwrap();
        assert_eq!(
            dom.format_url("http://127.0.0.1:45123/?token=abc"),
            "http://dsh.example.com:45123/?token=abc"
        );
        let dp = plan_for_selection(&LaunchAddressSelection::Default, 0, None).unwrap();
        assert!(ts0.is_custom() && !dp.is_custom());
    }

    #[test]
    fn tailscale_cached_ip_with_non_running_state_reports_error() {
        let stopped_json = r#"{"BackendState":"Stopped","TailscaleIPs":["100.65.204.99"]}"#;
        let (ip, err) =
            decide_tailscale_probe(Some(stopped_json), "100.65.204.99\n", "", "").unwrap();
        assert_eq!(ip, None);
        let msg = err.unwrap();
        assert!(
            msg.contains("Stopped") && msg.contains("Tailscale 未连接"),
            "{msg}"
        );

        let (ip, err) =
            decide_tailscale_probe(Some(stopped_json), "100.65.204.99\n", "", "远程机器的 ")
                .unwrap();
        assert!(ip.is_none());
        assert!(err
            .unwrap()
            .contains("远程机器的 Tailscale 未连接（当前状态 Stopped）"));

        let remote_out = format!("__DSH_TS_JSON__{stopped_json}\n__DSH_TS_IP__100.65.204.99\n");
        let (ip, err) = parse_remote_ts_script_output(&remote_out);
        assert_eq!(ip, None);
        assert!(err.unwrap().contains("Stopped"));

        let (ip, err) =
            decide_tailscale_probe(None, "100.65.204.99\n", "Tailscale is stopped.\n", "").unwrap();
        assert!(ip.is_none());
        assert!(err.unwrap().contains("Stopped"));

        let running_json = r#"{"BackendState":"Running","TailscaleIPs":["100.65.204.99"]}"#;
        let (ip, err) =
            decide_tailscale_probe(Some(running_json), "100.65.204.99\n", "", "").unwrap();
        assert_eq!(ip.as_deref(), Some("100.65.204.99"));
        assert_eq!(err, None);
        assert_eq!(
            parse_tailscale_backend_state(running_json).as_deref(),
            Some("Running")
        );
        assert_eq!(parse_tailscale_backend_state("not json"), None);

        let remote_running = format!("__DSH_TS_JSON__{running_json}\n__DSH_TS_IP__100.65.204.99\n");
        assert_eq!(
            parse_remote_ts_script_output(&remote_running).0.as_deref(),
            Some("100.65.204.99")
        );
    }
}
