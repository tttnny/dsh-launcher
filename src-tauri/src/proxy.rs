use crate::config::LauncherSettings;
use std::sync::RwLock;

const INVALID_ADDRESS: &str = "代理地址无效，请在设置中填写有效的 http:// 或 https:// 地址。";
const INVALID_PORT: &str = "代理端口无效，请在设置中填写 1 至 65535 之间的端口。";

struct ProxyConf {
    server: String,
    no_proxy: String,
    proxy: reqwest::Proxy,
}

impl ProxyConf {
    fn env(&self) -> [(&'static str, &str); 6] {
        [
            ("HTTP_PROXY", &self.server),
            ("HTTPS_PROXY", &self.server),
            ("http_proxy", &self.server),
            ("https_proxy", &self.server),
            ("NO_PROXY", &self.no_proxy),
            ("no_proxy", &self.no_proxy),
        ]
    }
}

enum ProxyState {
    Disabled,
    Configured(Box<ProxyConf>),
    Invalid(&'static str),
}

#[derive(serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum ProxyStatus {
    Disabled,
    Configured,
    Invalid { message: &'static str },
}

fn parse_proxy_url(url: &str, port: u16) -> Result<String, &'static str> {
    let trimmed = url.trim();
    let explicit_port = has_explicit_port(trimmed);
    let mut parsed = reqwest::Url::parse(trimmed).map_err(|_| INVALID_ADDRESS)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(INVALID_ADDRESS);
    }
    if !explicit_port {
        parsed.set_port(Some(port)).map_err(|_| INVALID_PORT)?;
    }
    if parsed.port() == Some(0) {
        return Err(INVALID_PORT);
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

fn has_explicit_port(url: &str) -> bool {
    let Some((_, after_scheme)) = url.split_once("://") else {
        return false;
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    match authority.rsplit_once(':') {
        Some((_, port)) => !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}

fn conf_from_settings(settings: &LauncherSettings) -> Result<ProxyConf, &'static str> {
    let server = parse_proxy_url(&settings.proxy_url, settings.proxy_port)?;
    let no_proxy = settings.no_proxy.trim().to_string();
    let proxy = reqwest::Proxy::all(&server)
        .map_err(|_| INVALID_ADDRESS)?
        .no_proxy(reqwest::NoProxy::from_string(&no_proxy));
    Ok(ProxyConf {
        server,
        no_proxy,
        proxy,
    })
}

impl ProxyState {
    fn from_settings(settings: &LauncherSettings) -> Self {
        if !settings.proxy_enabled {
            return Self::Disabled;
        }
        match conf_from_settings(settings) {
            Ok(conf) => Self::Configured(Box::new(conf)),
            Err(message) => Self::Invalid(message),
        }
    }

    fn conf(&self) -> Result<Option<&ProxyConf>, String> {
        match self {
            Self::Disabled => Ok(None),
            Self::Configured(conf) => Ok(Some(conf)),
            Self::Invalid(message) => Err((*message).into()),
        }
    }

    fn status(&self) -> ProxyStatus {
        match self {
            Self::Disabled => ProxyStatus::Disabled,
            Self::Configured(_) => ProxyStatus::Configured,
            Self::Invalid(message) => ProxyStatus::Invalid { message },
        }
    }

    fn apply(&self, builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder, String> {
        match self.conf()? {
            Some(conf) => Ok(builder.proxy(conf.proxy.clone())),
            None => Ok(builder),
        }
    }
}

static CURRENT: RwLock<ProxyState> = RwLock::new(ProxyState::Disabled);

pub fn validate_settings(settings: &LauncherSettings) -> Result<(), String> {
    ProxyState::from_settings(settings).conf().map(|_| ())
}

pub fn sync_from_settings(settings: &LauncherSettings) {
    *CURRENT.write().unwrap() = ProxyState::from_settings(settings);
}

pub(crate) fn status() -> ProxyStatus {
    CURRENT.read().unwrap().status()
}

pub fn apply(builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder, String> {
    CURRENT.read().unwrap().apply(builder)
}

pub fn override_env(
    env: &mut Vec<(String, String)>,
    settings: &LauncherSettings,
) -> Result<(), String> {
    let state = ProxyState::from_settings(settings);
    let Some(conf) = state.conf()? else {
        return Ok(());
    };
    let pairs = conf.env();
    env.retain(|(key, _)| !pairs.iter().any(|(name, _)| name.eq_ignore_ascii_case(key)));
    env.extend(pairs.map(|(key, value)| (key.into(), value.into())));
    Ok(())
}

pub fn apply_to_command(cmd: &mut tokio::process::Command) -> Result<(), String> {
    let guard = CURRENT.read().unwrap();
    if let Some(conf) = guard.conf()? {
        cmd.envs(conf.env());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_saved_proxy_blocks_http_client() {
        let settings: LauncherSettings = serde_json::from_value(serde_json::json!({
            "proxy_enabled": true,
            "proxy_url": "missing-scheme"
        }))
        .unwrap();
        let state = ProxyState::from_settings(&settings);

        assert!(
            matches!(state.status(), ProxyStatus::Invalid { message } if message == INVALID_ADDRESS)
        );
        assert_eq!(
            state.apply(reqwest::Client::builder()).unwrap_err(),
            INVALID_ADDRESS
        );
        assert_eq!(
            override_env(&mut Vec::new(), &settings).unwrap_err(),
            INVALID_ADDRESS
        );
    }

    #[test]
    fn disabled_proxy_ignores_saved_invalid_address() {
        let state = ProxyState::from_settings(&LauncherSettings {
            proxy_enabled: false,
            proxy_url: "missing-scheme".into(),
            ..Default::default()
        });

        assert!(matches!(state.status(), ProxyStatus::Disabled));
        assert!(state.apply(reqwest::Client::builder()).is_ok());
    }

    #[test]
    fn configured_proxy_prefers_explicit_port_and_preserves_exclusions() {
        let settings = LauncherSettings {
            proxy_enabled: true,
            proxy_url: "https://[::1]:443/".into(),
            proxy_port: 7890,
            no_proxy: " localhost,127.0.0.1 ".into(),
            ..Default::default()
        };
        let state = ProxyState::from_settings(&settings);

        assert!(matches!(state.status(), ProxyStatus::Configured));
        let mut env = vec![("Http_Proxy".into(), "old".into())];
        override_env(&mut env, &settings).unwrap();
        assert_eq!(env.len(), 6);
        assert!(env.contains(&("HTTP_PROXY".into(), "https://[::1]".into())));
        assert!(env.contains(&("NO_PROXY".into(), "localhost,127.0.0.1".into())));
        assert_eq!(
            parse_proxy_url("http://[::1]", 7890),
            Ok("http://[::1]:7890".into())
        );
        assert_eq!(parse_proxy_url("http://[::1]", 0), Err(INVALID_PORT));
    }
}
