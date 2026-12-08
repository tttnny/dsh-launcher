use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingLevel {
    Warn,
    Error,
}
#[derive(Clone, Debug, Serialize)]
pub struct DoctorFinding {
    pub level: FindingLevel,
    pub code: String,
    pub message: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct DoctorReport {
    pub instance_id: String,
    pub profile: String,
    pub findings: Vec<DoctorFinding>,
}
fn pkg_version(dir: &Path) -> Option<String> {
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).ok()?).ok()?;
    let v = doc.get("version")?.as_str()?;
    semver::Version::parse(v).ok()?;
    Some(v.into())
}
fn resolve_cli_dep(from: &Path, root: &Path, pkg: &str) -> Option<PathBuf> {
    for d in from.ancestors().take_while(|d| d.starts_with(root)) {
        if d.file_name().is_some_and(|n| n == "node_modules") {
            continue;
        }
        let c = d.join("node_modules").join(pkg);
        match std::fs::metadata(&c) {
            Ok(m) if m.is_dir() => return c.canonicalize().ok(),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}
fn profile_core_paths(pdir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let sc = pdir.join("node_modules/@deepseek-ai");
    let rd = match std::fs::read_dir(&sc) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return match std::fs::symlink_metadata(&sc) {
                Err(me) if me.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
                _ => Err(e),
            };
        }
        Err(e) => return Err(e),
    };
    let mut out = vec![];
    for e in rd {
        let e = e?;
        let nm = e.file_name().to_string_lossy().into_owned();
        let s = nm.strip_prefix("@deepseek-ai/").unwrap_or(&nm);
        let core = s == "dsh" || s.starts_with("dsh-") || s == "cordis" || s.starts_with("cordis-");
        if core && {
            let k = e.file_type()?;
            k.is_dir() || k.is_symlink()
        } {
            out.push(e.path());
        }
    }
    out.sort();
    Ok(out)
}
pub fn inspect(iid: &str, prof: &str, vdir: &Path, sel: &str, pdir: &Path) -> DoctorReport {
    let mut fs = vec![];
    let add = |fs: &mut Vec<DoctorFinding>, level, code: &str, message| {
        fs.push(DoctorFinding {
            level,
            code: code.into(),
            message,
        })
    };
    let bin = crate::launch::version_bin(vdir);
    let cli_dir = bin
        .parent()
        .and_then(Path::parent)
        .and_then(|d| d.canonicalize().ok());
    let entry_dir = bin
        .canonicalize()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .or_else(|| cli_dir.clone());
    let vroot = vdir.canonicalize().ok();
    let cli_core = cli_dir.as_deref().and_then(pkg_version);
    match &cli_core {
        Some(a) if a != sel => add(
            &mut fs,
            FindingLevel::Warn,
            "core-version-mismatch",
            format!("实例选择的 DSH 版本为 {sel}，但 CLI 依赖树中的 @deepseek-ai/dsh 实际为 {a}"),
        ),
        None => add(
            &mut fs,
            FindingLevel::Warn,
            "core-missing",
            format!(
                "未能在版本目录中读取 @deepseek-ai/dsh 的版本信息：{}",
                vdir.display()
            ),
        ),
        _ => {}
    }
    let paths = profile_core_paths(pdir).unwrap_or_else(|e| {
        add(
            &mut fs,
            FindingLevel::Warn,
            "profile-core-unreadable",
            format!("无法检查 Profile「{prof}」的核心依赖：{e}"),
        );
        vec![]
    });
    for p in paths {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        let pkg = format!("@deepseek-ai/{name}");
        let tgt = match std::fs::canonicalize(&p) {
            Ok(t) => t,
            Err(e) => {
                add(
                    &mut fs,
                    FindingLevel::Warn,
                    "profile-core-unreadable",
                    format!("无法检查 Profile「{prof}」的核心包 {pkg}：{e}"),
                );
                continue;
            }
        };
        let cli_t = if name == "dsh" {
            cli_dir.clone()
        } else {
            entry_dir
                .as_deref()
                .zip(vroot.as_deref())
                .and_then(|(f, r)| resolve_cli_dep(f, r, &pkg))
        };
        if !tgt.is_dir() || cli_t.as_ref() == Some(&tgt) {
            continue;
        }
        let ver = pkg_version(&tgt);
        let cli_v = if name == "dsh" {
            cli_core.clone()
        } else {
            cli_t.as_deref().and_then(pkg_version)
        };
        let sh = ver.as_deref().unwrap_or("未知版本");
        match (&ver, &cli_v) {
            (Some(l), Some(c)) if l != c => add(&mut fs, FindingLevel::Error, "profile-core-mixed", format!("Profile「{prof}」的 node_modules 中存在核心包 {pkg}@{sh}，与 CLI 树中的 {c} 不同代；该 profile 的工具调用可能全部失败，请卸载该包后重装插件")),
            _ => add(&mut fs, FindingLevel::Warn, "profile-core-copy", format!("Profile「{prof}」的 node_modules 中存在核心包 {pkg}@{sh}；核心包应由 CLI 依赖树提供，profile 中不应出现")),
        }
    }
    DoctorReport {
        instance_id: iid.into(),
        profile: prof.into(),
        findings: fs,
    }
}
pub fn log_report(r: &DoctorReport) {
    for f in &r.findings {
        match f.level {
            FindingLevel::Error => crate::log_error!("[依赖自检] {} ({})", f.message, f.code),
            FindingLevel::Warn => crate::log_warn!("[依赖自检] {} ({})", f.message, f.code),
        }
    }
    if r.findings.is_empty() {
        crate::log_debug!(
            "[依赖自检] 实例 {} / profile {} 未发现异常",
            r.instance_id,
            r.profile
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn inspect_detects_missing_mismatch_copy_and_mixed_core_packages() {
        let d = TempDir::new("doc");
        let (vd, pd) = (d.join("v"), d.join("p"));
        d.write(
            "v/node_modules/@deepseek-ai/dsh/package.json",
            r#"{"version":"1.0.0"}"#,
        );
        d.write("v/node_modules/@deepseek-ai/dsh/lib/bin.js", "x");
        assert!(inspect("i", "web", &vd, "1.0.0", &pd).findings.is_empty());
        assert_eq!(
            inspect("i", "web", &vd, "2.0.0", &pd).findings[0].code,
            "core-version-mismatch"
        );

        d.write(
            "p/node_modules/@deepseek-ai/dsh/package.json",
            r#"{"version":"1.0.0"}"#,
        );
        assert_eq!(
            inspect("i", "web", &vd, "1.0.0", &pd).findings[0].code,
            "profile-core-copy"
        );
        d.write(
            "p/node_modules/@deepseek-ai/dsh/package.json",
            r#"{"version":"0.9.0"}"#,
        );
        let rep = inspect("i", "web", &vd, "1.0.0", &pd);
        assert_eq!(
            (rep.findings[0].level, rep.findings[0].code.as_str()),
            (FindingLevel::Error, "profile-core-mixed")
        );
    }
}
