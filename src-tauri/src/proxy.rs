use crate::config::LauncherSettings;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

const INVALID_ADDRESS: &str = "代理地址无效，请在设置中填写有效的 http:// 或 https:// 地址。";
const INVALID_PORT: &str = "代理端口无效，请在设置中填写 1 至 65535 之间的端口。";
struct ProxyConf(String, String, reqwest::Proxy);
impl ProxyConf {
    fn env(&self) -> [(&'static str, &str); 6] {
        [
            ("HTTP_PROXY", &self.0),
            ("HTTPS_PROXY", &self.0),
            ("http_proxy", &self.0),
            ("https_proxy", &self.0),
            ("NO_PROXY", &self.1),
            ("no_proxy", &self.1),
        ]
    }
}
enum ProxyState {
    Disabled,
    Configured(Box<ProxyConf>),
    Invalid(&'static str),
}
fn parse_proxy_url(url: &str, port: u16) -> Result<String, &'static str> {
    let t = url.trim();
    let exp = t.split_once("://").is_some_and(|(_, r)| {
        r.split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .rsplit_once(':')
            .is_some_and(|(_, p)| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    });
    let mut p = reqwest::Url::parse(t).map_err(|_| INVALID_ADDRESS)?;
    if !matches!(p.scheme(), "http" | "https") {
        return Err(INVALID_ADDRESS);
    }
    if !exp {
        p.set_port(Some(port)).map_err(|_| INVALID_PORT)?;
    }
    if p.port() == Some(0) {
        return Err(INVALID_PORT);
    }
    Ok(p.as_str().trim_end_matches('/').into())
}
impl ProxyState {
    fn from_settings(s: &LauncherSettings) -> Self {
        if !s.proxy_enabled {
            return Self::Disabled;
        }
        match (|| -> Result<ProxyConf, &'static str> {
            let srv = parse_proxy_url(&s.proxy_url, s.proxy_port)?;
            let np = s.no_proxy.trim().to_string();
            let px = reqwest::Proxy::all(&srv)
                .map_err(|_| INVALID_ADDRESS)?
                .no_proxy(reqwest::NoProxy::from_string(&np));
            Ok(ProxyConf(srv, np, px))
        })() {
            Ok(c) => Self::Configured(Box::new(c)),
            Err(m) => Self::Invalid(m),
        }
    }
    fn conf(&self) -> Result<Option<&ProxyConf>, String> {
        match self {
            Self::Disabled => Ok(None),
            Self::Configured(c) => Ok(Some(c)),
            Self::Invalid(m) => Err((*m).into()),
        }
    }
}
static CURRENT: RwLock<ProxyState> = RwLock::new(ProxyState::Disabled);
static PROXY_GEN: AtomicU64 = AtomicU64::new(1);
pub(crate) fn generation() -> u64 {
    PROXY_GEN.load(Ordering::Acquire)
}
pub fn validate_settings(s: &LauncherSettings) -> Result<(), String> {
    ProxyState::from_settings(s).conf().map(drop)
}
pub fn sync_from_settings(s: &LauncherSettings) {
    *CURRENT.write().unwrap() = ProxyState::from_settings(s);
    PROXY_GEN.fetch_add(1, Ordering::AcqRel);
}
pub(crate) fn status() -> Value {
    match &*CURRENT.read().unwrap() {
        ProxyState::Disabled => json!({"state": "disabled"}),
        ProxyState::Configured(_) => json!({"state": "configured"}),
        ProxyState::Invalid(message) => json!({"state": "invalid", "message": message}),
    }
}
pub fn apply(b: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder, String> {
    Ok(match CURRENT.read().unwrap().conf()? {
        Some(c) => b.proxy(c.2.clone()),
        None => b,
    })
}
pub fn override_env(env: &mut Vec<(String, String)>, s: &LauncherSettings) -> Result<(), String> {
    if let Some(c) = ProxyState::from_settings(s).conf()? {
        let pairs = c.env();
        env.retain(|(k, _)| !pairs.iter().any(|(n, _)| n.eq_ignore_ascii_case(k)));
        env.extend(pairs.map(|(k, v)| (k.into(), v.into())));
    }
    Ok(())
}
pub fn apply_to_command(cmd: &mut tokio::process::Command) -> Result<(), String> {
    if let Some(c) = CURRENT.read().unwrap().conf()? {
        cmd.envs(c.env());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proxy_validation_and_env_override_work() {
        let bad = LauncherSettings {
            proxy_enabled: true,
            proxy_url: "no-scheme".into(),
            ..Default::default()
        };
        assert_eq!(validate_settings(&bad).unwrap_err(), INVALID_ADDRESS);
        assert!(validate_settings(&LauncherSettings {
            proxy_enabled: false,
            ..bad
        })
        .is_ok());
        assert_eq!(
            parse_proxy_url("http://[::1]", 7890),
            Ok("http://[::1]:7890".into())
        );
        assert_eq!(parse_proxy_url("http://[::1]", 0), Err(INVALID_PORT));
        let ok = LauncherSettings {
            proxy_enabled: true,
            proxy_url: "https://[::1]:443/".into(),
            no_proxy: " localhost ".into(),
            ..Default::default()
        };
        let mut env = vec![("Http_Proxy".into(), "old".into())];
        override_env(&mut env, &ok).unwrap();
        assert_eq!(env.len(), 6);
        assert!(env.contains(&("HTTP_PROXY".into(), "https://[::1]".into())));
    }
}
