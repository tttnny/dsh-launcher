use crate::config::{Config, Host};
use crate::{ensure, pstr};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::process::Command;

pub fn is_repo_checkout(vdir: &Path) -> bool {
    vdir.join("apps/cli/package.json").exists()
}
pub fn version_bin(vdir: &Path) -> PathBuf {
    version_bin_for_layout(vdir, is_repo_checkout(vdir))
}
pub(crate) fn version_bin_for_layout(vdir: &Path, co: bool) -> PathBuf {
    vdir.join(if co {
        "apps/cli/lib/bin.js"
    } else {
        "node_modules/@deepseek-ai/dsh/lib/bin.js"
    })
}
pub fn version_bin_ready(vdir: &Path) -> bool {
    std::fs::metadata(version_bin(vdir)).is_ok_and(|m| m.is_file() && m.len() > 0)
}
pub fn web_app_supports_no_open(vdir: &Path) -> bool {
    std::fs::read_to_string(web_app_startup_for_layout(vdir, is_repo_checkout(vdir)))
        .is_ok_and(|s| supports_no_open(&s))
}
pub(crate) fn web_app_startup_for_layout(vdir: &Path, co: bool) -> PathBuf {
    vdir.join(if co {
        "packages/bundle/web-app/lib/startup.js"
    } else {
        "node_modules/.pnpm/node_modules/@deepseek-ai/dsh-web-app/lib/startup.js"
    })
}
pub fn supports_no_open(raw: &str) -> bool {
    raw.contains("--no-open") || raw.contains("no-open")
}
fn dsh_base(node: &Path, vdir: &Path) -> Result<Command, String> {
    let bin = version_bin(vdir);
    ensure!(
        version_bin_ready(vdir),
        "版本安装不完整（缺少 {}），请重新安装该 DSH 版本",
        bin.display()
    );
    let mut cmd = Command::new(node);
    cmd.arg(&bin);
    Ok(cmd)
}
pub fn instance_env(cfg: &Config, iid: &str) -> Result<Vec<(String, String)>, String> {
    instance_env_for(cfg, iid, &Host::local())
}
pub fn instance_env_for(
    cfg: &Config,
    iid: &str,
    host: &Host,
) -> Result<Vec<(String, String)>, String> {
    let inst = cfg.inst(iid)?;
    let home = cfg.home(&inst.home_id)?;
    let mut env = vec![
        ("DSH_HOME".into(), pstr(&home.path)),
        ("DSH_LAUNCHER_INSTANCE".into(), inst.name.clone()),
    ];
    env.extend(
        inst.env_overrides
            .iter()
            .filter(|(k, _)| *k != "DSH_HOME")
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    if host.builtin {
        if cfg.settings.proxy_enabled && cfg.settings.proxy_apply_dsh {
            crate::proxy::override_env(&mut env, &cfg.settings)?;
        }
    } else {
        env.extend(
            host.extra_env
                .iter()
                .filter(|(k, _)| *k != "DSH_HOME")
                .map(|(k, v)| (k.clone(), v.clone())),
        );
    }
    Ok(env)
}
pub fn instance_flags(profile: &str, web_port: Option<u16>, no_open: bool) -> Vec<String> {
    let mut args = vec!["--profile".into(), profile.into()];
    if let Some(p) = web_port {
        args.extend(["--port".into(), p.to_string()]);
        if no_open {
            args.push("--no-open".into());
        }
    }
    args
}
pub fn instance_command(
    node: &Path,
    vdir: &Path,
    profile: &str,
    port: Option<u16>,
) -> Result<Command, String> {
    let mut cmd = dsh_base(node, vdir)?;
    cmd.args(instance_flags(
        profile,
        port,
        port.is_some() && web_app_supports_no_open(vdir),
    ));
    Ok(cmd)
}
pub fn instance_argv(
    node: &Path,
    bin: &Path,
    profile: &str,
    port: Option<u16>,
    no_open: bool,
) -> Vec<String> {
    let mut out = vec![pstr(node), pstr(bin)];
    out.extend(instance_flags(profile, port, no_open));
    out
}
fn boot_flags(port: u16) -> Vec<String> {
    ["--profile", "web", "--host", "127.0.0.1", "--port"]
        .into_iter()
        .map(String::from)
        .chain([port.to_string()])
        .collect()
}
pub fn template_boot_command(
    node: &Path,
    vdir: &Path,
    home: &Path,
    port: u16,
) -> Result<Command, String> {
    let mut cmd = dsh_base(node, vdir)?;
    cmd.args(boot_flags(port))
        .env("DSH_HOME", home)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    Ok(cmd)
}
pub fn template_boot_argv(node: &Path, bin: &Path, port: u16) -> Vec<String> {
    let mut out = vec![pstr(node), pstr(bin)];
    out.extend(boot_flags(port));
    out
}
pub fn version_bin_dir(vdir: &Path) -> PathBuf {
    vdir.join("node_modules/.bin")
}
pub fn terminal_path_dirs(vdir: Option<&Path>) -> Vec<PathBuf> {
    let Some(vdir) = vdir else { return vec![] };
    let bdir = version_bin_dir(vdir);
    #[cfg(unix)]
    {
        let tgt = version_bin(vdir);
        if tgt.exists() && std::fs::create_dir_all(&bdir).is_ok() {
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let dsh = bdir.join("dsh");
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o755)
                .open(&dsh)
            {
                let body = format!(
                    "#!/bin/sh\nexec node {} \"$@\"\n",
                    crate::remote::quote(&pstr(&tgt))
                );
                if f.write_all(body.as_bytes()).is_err() {
                    let _ = std::fs::remove_file(&dsh);
                }
            }
        }
    }
    bdir.exists().then_some(bdir).into_iter().collect()
}
pub fn terminal_env_pairs(
    home: &Path,
    name: &str,
    ov: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut out = vec![
        ("DSH_HOME".into(), pstr(home)),
        ("DSH_LAUNCHER_INSTANCE".into(), name.into()),
    ];
    out.extend(
        ov.iter()
            .filter(|(k, _)| *k != "DSH_HOME" && *k != "PATH")
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{self as ts, TempDir};

    #[test]
    fn launch_bins_flags_env_and_wrapper_work() {
        let d = TempDir::new("launch");
        assert!(!version_bin_ready(&d.0));
        d.write("node_modules/@deepseek-ai/dsh/lib/bin.js", "ok");
        assert!(version_bin_ready(&d.0));
        assert_eq!(
            instance_flags("web", Some(3000), true),
            vec!["--profile", "web", "--port", "3000", "--no-open"]
        );
        assert!(!instance_argv(
            Path::new("node"),
            Path::new("bin.js"),
            "web",
            Some(3000),
            false
        )
        .contains(&"--host".into()));
        assert!(
            template_boot_argv(Path::new("node"), Path::new("bin.js"), 0)
                .contains(&"--host".into())
        );

        let mut h = ts::host("r", "lab", None);
        h.extra_env.insert("DSH_HOME".into(), "/bad".into());
        h.extra_env.insert("FOO".into(), "1".into());
        let mut i = ts::instance("i1", "r", "v1", "h1");
        i.env_overrides.insert("DSH_HOME".into(), "/bad2".into());
        let cfg = Config {
            homes: vec![ts::home("h1", "r", "/good")],
            instances: vec![i],
            ..Default::default()
        };
        let env = instance_env_for(&cfg, "i1", &h).unwrap();
        assert!(
            env.contains(&("DSH_HOME".into(), "/good".into()))
                && env.contains(&("FOO".into(), "1".into()))
        );
        assert!(!terminal_path_dirs(Some(&d.0)).is_empty());
    }
}
