use crate::ensure;
use std::path::{Path, PathBuf};
use std::{io, net::IpAddr};

pub(crate) fn profiles_dir(home: &Path) -> PathBuf {
    home.join("profiles")
}
pub(crate) fn is_single_path_segment(n: &str) -> bool {
    !n.is_empty() && !n.contains(['/', '\\']) && !matches!(n, "." | "..")
}
pub(crate) fn profile_dir(home: &Path, prof: &str) -> Result<PathBuf, String> {
    ensure!(is_single_path_segment(prof), "Profile 名称不合法: {prof}");
    Ok(profiles_dir(home).join(prof))
}
pub(crate) fn validate_profile_name(name: &str) -> Result<(), String> {
    let n = name.trim();
    ensure!(!n.is_empty(), "Profile 名称不能为空");
    ensure!(
        !matches!(n, "__temp__" | "node_modules"),
        "「{n}」为保留名称，不能使用"
    );
    ensure!(
        n.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "Profile 名称只能包含字母、数字、-、_、."
    );
    Ok(())
}
fn patch_path(pdir: &Path) -> PathBuf {
    pdir.join("cordis.patch.yml")
}
pub(crate) fn web_listen_ip(home: &Path, prof: &str) -> Result<IpAddr, String> {
    let def = IpAddr::from([127, 0, 0, 1]);
    let raw = match std::fs::read_to_string(patch_path(&profile_dir(home, prof)?)) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(def),
        Err(e) => return Err(format!("读取 Profile {prof} 的监听配置失败：{e}")),
    };
    let rows = serde_yaml::from_str::<Option<Vec<serde_yaml::Value>>>(&raw)
        .map_err(|e| format!("读取 Profile {prof} 的监听配置失败：{e}"))?;
    let mut addr = def;
    for row in rows.into_iter().flatten() {
        if row.get("id").and_then(serde_yaml::Value::as_str) == Some("webserver") {
            if let Some(h) = row.get("config").and_then(|c| c.get("host")) {
                addr = h.as_str().and_then(|s| s.parse().ok()).ok_or_else(|| {
                    format!("Profile {prof} 的 webserver.config.host 无法解析为 IP 地址")
                })?;
            }
        }
    }
    Ok(addr)
}

pub(crate) fn patch_has_webserver_host(raw: &str) -> bool {
    let Ok(Some(rows)) = serde_yaml::from_str::<Option<Vec<serde_yaml::Value>>>(raw) else {
        return false;
    };
    rows.iter().any(|row| {
        row.get("id").and_then(serde_yaml::Value::as_str) == Some("webserver")
            && row.get("config").and_then(|c| c.get("host")).is_some()
    })
}

const LAN_BEGIN: &str = "# --- remote-web-ui lan-bind block (managed - do not edit) ---";
const LAN_END: &str = "# --- end remote-web-ui lan-bind block ---";
fn rewrite_port(raw: &str, port: &str, mut track: impl FnMut(&str, &mut bool) -> bool) -> String {
    let (mut inside, mut ch) = (false, false);
    let ls: Vec<String> = raw
        .lines()
        .map(|l| {
            let t = l.trim_start();
            if track(t, &mut inside) {
                return l.into();
            }
            if inside && t.starts_with("port:") {
                let new = format!("{}port: {port}", " ".repeat(l.len() - t.len()));
                ch |= new != l;
                return new;
            }
            l.into()
        })
        .collect();
    if !ch {
        return raw.into();
    }
    let mut out = ls.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}
pub(crate) fn scrub_port_pin(raw: &str) -> String {
    rewrite_port(raw, "0", |t, ins| {
        if t.starts_with("- id:") {
            *ins = t.starts_with("- id: webserver");
            true
        } else {
            false
        }
    })
}
pub(crate) fn set_lan_bind_port(raw: &str, port: u16) -> String {
    rewrite_port(raw, &port.to_string(), |t, ins| {
        if t.starts_with(LAN_BEGIN) {
            *ins = true;
            true
        } else if t.starts_with(LAN_END) {
            *ins = false;
            true
        } else {
            false
        }
    })
}
pub(crate) fn scrub_profile_port_pin(pdir: &Path) {
    let p = patch_path(pdir);
    if let Ok(raw) = std::fs::read_to_string(&p) {
        let out = scrub_port_pin(&raw);
        if out != raw {
            let _ = std::fs::write(&p, out);
        }
    }
}
pub(crate) fn assert_profile_lan_bind_port(
    home: &Path,
    prof: &str,
    port: u16,
) -> Result<(), String> {
    let p = patch_path(&profile_dir(home, prof)?);
    let raw = match std::fs::read_to_string(&p) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("读取 {} 失败：{e}", p.display())),
    };
    let out = set_lan_bind_port(&raw, port);
    if out != raw {
        std::fs::write(&p, out)
            .map_err(|e| format!("写入 {} 的监听端口 {port} 失败：{e}", p.display()))?;
    }
    Ok(())
}
pub(crate) fn lan_bind_patch_path(home: &Path, prof: &str) -> Option<PathBuf> {
    profile_dir(home, prof).ok().map(|d| patch_path(&d))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn port_rewrites_and_validation_work() {
        let raw = format!("- id: webserver\n  port: 8080\n- id: other\n  port: 9090\n{LAN_BEGIN}\nport: 7070\n{LAN_END}\n");
        let s = scrub_port_pin(&raw);
        assert!(s.contains("port: 0") && s.contains("port: 9090"));
        let l = set_lan_bind_port(&raw, 1234);
        assert!(l.contains("port: 1234") && l.contains("port: 8080"));
        assert!(
            profile_dir(Path::new("/h"), "../x").is_err()
                && profile_dir(Path::new("/h"), "web").is_ok()
        );
    }
}
