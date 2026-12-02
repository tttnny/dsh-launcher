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

fn package_version(pkg_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(pkg_dir.join("package.json")).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let version = doc.get("version")?.as_str()?;
    semver::Version::parse(version).ok()?;
    Some(version.to_owned())
}

fn is_core_package(name: &str) -> bool {
    let short = name.strip_prefix("@deepseek-ai/").unwrap_or(name);
    short == "dsh" || short.starts_with("dsh-") || short == "cordis" || short.starts_with("cordis-")
}

fn resolve_cli_dependency(
    real_entry_dir: &Path,
    version_root: &Path,
    package: &str,
) -> Option<PathBuf> {
    for dir in real_entry_dir
        .ancestors()
        .take_while(|dir| dir.starts_with(version_root))
    {
        if dir.file_name().is_some_and(|name| name == "node_modules") {
            continue;
        }
        let candidate = dir.join("node_modules").join(package);
        match std::fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_dir() => return candidate.canonicalize().ok(),
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        }
    }

    None
}

fn profile_core_paths(profile_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let scope = profile_dir.join("node_modules").join("@deepseek-ai");
    let entries = match std::fs::read_dir(&scope) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(&scope) {
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new())
                }
                _ => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        if is_core_package(&entry.file_name().to_string_lossy()) {
            let kind = entry.file_type()?;
            if kind.is_dir() || kind.is_symlink() {
                paths.push(entry.path());
            }
        }
    }
    paths.sort();
    Ok(paths)
}

pub fn inspect(
    instance_id: &str,
    profile: &str,
    version_dir: &Path,
    selected_version: &str,
    profile_dir: &Path,
) -> DoctorReport {
    let mut findings = Vec::new();
    let cli_bin = crate::launch::version_bin(version_dir);
    let cli_dir = cli_bin
        .parent()
        .and_then(Path::parent)
        .and_then(|dir| dir.canonicalize().ok());
    let cli_entry_dir = cli_bin
        .canonicalize()
        .ok()
        .and_then(|entry| entry.parent().map(Path::to_path_buf))
        .or_else(|| cli_dir.clone());
    let version_root = version_dir.canonicalize().ok();
    let cli_core = cli_dir.as_deref().and_then(package_version);

    match &cli_core {
        Some(actual) if actual != selected_version => findings.push(DoctorFinding {
            level: FindingLevel::Warn,
            code: "core-version-mismatch".to_string(),
            message: format!(
                "实例选择的 DSH 版本为 {selected_version}，但 CLI 依赖树中的 @deepseek-ai/dsh 实际为 {actual}"
            ),
        }),
        None => findings.push(DoctorFinding {
            level: FindingLevel::Warn,
            code: "core-missing".to_string(),
            message: format!(
                "未能在版本目录中读取 @deepseek-ai/dsh 的版本信息：{}",
                version_dir.display()
            ),
        }),
        _ => {}
    }

    let paths = profile_core_paths(profile_dir).unwrap_or_else(|error| {
        findings.push(DoctorFinding {
            level: FindingLevel::Warn,
            code: "profile-core-unreadable".to_string(),
            message: format!("无法检查 Profile「{profile}」的核心依赖：{error}"),
        });
        Vec::new()
    });
    for path in paths {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let pkg = format!("@deepseek-ai/{name}");
        let target = match std::fs::canonicalize(&path) {
            Ok(target) => target,
            Err(error) => {
                findings.push(DoctorFinding {
                    level: FindingLevel::Warn,
                    code: "profile-core-unreadable".to_string(),
                    message: format!("无法检查 Profile「{profile}」的核心包 {pkg}：{error}"),
                });
                continue;
            }
        };
        let cli_target = if name == "dsh" {
            cli_dir.clone()
        } else {
            cli_entry_dir
                .as_deref()
                .zip(version_root.as_deref())
                .and_then(|(from, root)| resolve_cli_dependency(from, root, &pkg))
        };
        if !target.is_dir() || cli_target.as_ref() == Some(&target) {
            continue;
        }
        let version = package_version(&target);
        let cli_version = if name == "dsh" {
            cli_core.clone()
        } else {
            cli_target.as_deref().and_then(package_version)
        };
        let shown = version.as_deref().unwrap_or("未知版本");
        findings.push(match (&version, &cli_version) {
            (Some(local), Some(core)) if local != core => DoctorFinding {
                level: FindingLevel::Error,
                code: "profile-core-mixed".to_string(),
                message: format!(
                    "Profile「{profile}」的 node_modules 中存在核心包 {pkg}@{shown}，与 CLI 树中的 {core} 不同代；\
                     该 profile 的工具调用可能全部失败，请卸载该包后重装插件"
                ),
            },
            _ => DoctorFinding {
                level: FindingLevel::Warn,
                code: "profile-core-copy".to_string(),
                message: format!(
                    "Profile「{profile}」的 node_modules 中存在核心包 {pkg}@{shown}；\
                     核心包应由 CLI 依赖树提供，profile 中不应出现"
                ),
            },
        });
    }

    DoctorReport {
        instance_id: instance_id.to_string(),
        profile: profile.to_string(),
        findings,
    }
}

pub fn log_report(report: &DoctorReport) {
    for f in &report.findings {
        match f.level {
            FindingLevel::Error => {
                crate::log_error!("[依赖自检] {} ({})", f.message, f.code)
            }
            FindingLevel::Warn => {
                crate::log_warn!("[依赖自检] {} ({})", f.message, f.code)
            }
        }
    }
    if report.findings.is_empty() {
        crate::log_debug!(
            "[依赖自检] 实例 {} / profile {} 未发现异常",
            report.instance_id,
            report.profile
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: std::path::PathBuf,
        version_dir: std::path::PathBuf,
        profile_dir: std::path::PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = crate::test_scratch_path("doctor");
            let version_dir = root.join("versions").join("0.1.1-rc.2");
            let profile_dir = root.join("home").join("profiles").join("web");
            std::fs::create_dir_all(&version_dir).unwrap();
            std::fs::create_dir_all(&profile_dir).unwrap();
            Self {
                root,
                version_dir,
                profile_dir,
            }
        }

        fn write_pkg(&self, dir: &Path, name: &str, version: &str) {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join("package.json"),
                format!(r#"{{"name":"{name}","version":"{version}"}}"#),
            )
            .unwrap();
        }

        fn cli_core(&self, version: &str) {
            let dir = self
                .version_dir
                .join("node_modules")
                .join("@deepseek-ai")
                .join("dsh");
            self.write_pkg(&dir, "@deepseek-ai/dsh", version);
        }

        fn profile_core(&self, short_name: &str, version: &str) {
            let dir = self
                .profile_dir
                .join("node_modules")
                .join("@deepseek-ai")
                .join(short_name);
            self.write_pkg(&dir, &format!("@deepseek-ai/{short_name}"), version);
        }

        fn run(&self, selected: &str) -> DoctorReport {
            inspect("i-1", "web", &self.version_dir, selected, &self.profile_dir)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).ok();
        }
    }

    #[test]
    fn healthy_tree_reports_nothing() {
        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        let report = fx.run("0.1.1-rc.2");
        assert!(
            report.findings.is_empty(),
            "unexpected findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn selected_version_mismatch_is_reported() {
        let fx = Fixture::new();
        fx.cli_core("0.1.0-rc.8");
        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "core-version-mismatch");
        assert_eq!(report.findings[0].level, FindingLevel::Warn);
    }

    #[test]
    fn missing_cli_core_is_reported() {
        let fx = Fixture::new();
        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "core-missing");
    }

    #[test]
    fn same_generation_profile_copy_is_a_warning() {
        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        fx.write_pkg(
            &fx.version_dir.join("node_modules/@deepseek-ai/dsh-tools"),
            "@deepseek-ai/dsh-tools",
            "2.1.0",
        );
        fx.profile_core("dsh-tools", "2.1.0");
        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "profile-core-copy");
        assert_eq!(report.findings[0].level, FindingLevel::Warn);
        assert!(report.findings[0]
            .message
            .contains("@deepseek-ai/dsh-tools"));
    }

    #[test]
    fn mixed_generation_profile_copy_is_an_error() {
        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        fx.write_pkg(
            &fx.version_dir.join("node_modules/@deepseek-ai/dsh-tools"),
            "@deepseek-ai/dsh-tools",
            "2.1.0",
        );
        fx.profile_core("dsh-tools", "0.1.0-rc.8");
        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "profile-core-mixed");
        assert_eq!(report.findings[0].level, FindingLevel::Error);
        assert!(report.findings[0].message.contains("2.1.0"));
    }

    #[test]
    fn unlinked_pnpm_package_does_not_prove_a_cli_version() {
        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        fx.profile_core("dsh-tools", "2.1.0");
        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "profile-core-copy");

        fx.write_pkg(
            &fx.version_dir.join(
                "node_modules/.pnpm/@deepseek-ai+dsh-tools@1.0.0/node_modules/@deepseek-ai/dsh-tools",
            ),
            "@deepseek-ai/dsh-tools",
            "1.0.0",
        );

        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "profile-core-copy");
        assert_eq!(report.findings[0].level, FindingLevel::Warn);
    }

    #[test]
    fn unreadable_cli_manifest_does_not_borrow_another_version() {
        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        fx.profile_core("dsh-tools", "2.1.0");
        let nearer = fx
            .version_dir
            .join("node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/dsh-tools");
        std::fs::create_dir_all(&nearer).unwrap();
        fx.write_pkg(
            &fx.version_dir.join("node_modules/@deepseek-ai/dsh-tools"),
            "@deepseek-ai/dsh-tools",
            "1.0.0",
        );

        for manifest in ["{", r#"{"version":"^1.0.0"}"#] {
            std::fs::write(nearer.join("package.json"), manifest).unwrap();
            let report = fx.run("0.1.1-rc.2");
            assert_eq!(report.findings.len(), 1);
            assert_eq!(report.findings[0].code, "profile-core-copy");
            assert_eq!(report.findings[0].level, FindingLevel::Warn);
        }
    }

    #[cfg(unix)]
    #[test]
    fn pnpm_dependency_link_from_the_cli_beats_a_root_copy() {
        use std::os::unix::fs::symlink;

        let fx = Fixture::new();
        let modules = fx.version_dir.join("node_modules");
        let cli_scope = modules.join(".pnpm/@deepseek-ai+dsh@0.1.1-rc.2/node_modules/@deepseek-ai");
        let tools =
            modules.join(".pnpm/@deepseek-ai+dsh-tools@2.1.0/node_modules/@deepseek-ai/dsh-tools");
        fx.write_pkg(&cli_scope.join("dsh"), "@deepseek-ai/dsh", "0.1.1-rc.2");
        std::fs::create_dir(cli_scope.join("dsh/lib")).unwrap();
        std::fs::write(cli_scope.join("dsh/lib/bin.js"), "// dsh").unwrap();
        fx.write_pkg(&tools, "@deepseek-ai/dsh-tools", "2.1.0");
        fx.write_pkg(
            &modules.join("@deepseek-ai/dsh-tools"),
            "@deepseek-ai/dsh-tools",
            "1.0.0",
        );
        symlink(cli_scope.join("dsh"), modules.join("@deepseek-ai/dsh")).unwrap();
        symlink(&tools, cli_scope.join("dsh-tools")).unwrap();

        let profile_scope = fx.profile_dir.join("node_modules/@deepseek-ai");
        std::fs::create_dir_all(&profile_scope).unwrap();
        symlink(&tools, profile_scope.join("dsh-tools")).unwrap();
        assert!(fx.run("0.1.1-rc.2").findings.is_empty());
    }

    #[test]
    fn checkout_preflight_uses_the_same_cli_as_launch() {
        let fx = Fixture::new();
        fx.cli_core("1.0.0");
        let cli = fx.version_dir.join("apps/cli");
        fx.write_pkg(&cli, "@deepseek-ai/dsh", "0.1.1-rc.2");
        fx.write_pkg(
            &cli.join("node_modules/@deepseek-ai/dsh-tools"),
            "@deepseek-ai/dsh-tools",
            "2.1.0",
        );
        fx.profile_core("dsh-tools", "2.0.0");

        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "profile-core-mixed");
        assert!(report.findings[0].message.contains("2.1.0"));
    }

    #[cfg(unix)]
    #[test]
    fn profile_links_borrowing_the_cli_are_healthy_but_separate_copies_are_reported() {
        use std::os::unix::fs::symlink;

        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        let scope = fx.profile_dir.join("node_modules/@deepseek-ai");
        std::fs::create_dir_all(&scope).unwrap();
        let link = scope.join("dsh");
        symlink(fx.version_dir.join("node_modules/@deepseek-ai/dsh"), &link).unwrap();
        assert!(fx.run("0.1.1-rc.2").findings.is_empty());

        std::fs::remove_file(&link).unwrap();
        let private_copy = fx.profile_dir.join("node_modules/.pnpm/dsh");
        fx.write_pkg(&private_copy, "@deepseek-ai/dsh", "0.1.0-rc.8");
        symlink("../.pnpm/dsh", &link).unwrap();
        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "profile-core-mixed");
    }

    #[cfg(unix)]
    #[test]
    fn a_profile_can_borrow_the_cli_package_from_a_source_checkout() {
        let fx = Fixture::new();
        let cli = fx.version_dir.join("apps/cli");
        fx.write_pkg(&cli, "@deepseek-ai/dsh", "0.1.1-rc.2");
        let scope = fx.profile_dir.join("node_modules/@deepseek-ai");
        std::fs::create_dir_all(&scope).unwrap();
        std::os::unix::fs::symlink(cli, scope.join("dsh")).unwrap();
        assert!(fx.run("0.1.1-rc.2").findings.is_empty());
    }

    #[test]
    fn an_unreadable_scope_is_reported_instead_of_treated_as_empty() {
        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        let node_modules = fx.profile_dir.join("node_modules");
        std::fs::create_dir_all(&node_modules).unwrap();
        std::fs::write(node_modules.join("@deepseek-ai"), "not a directory").unwrap();
        let report = fx.run("0.1.1-rc.2");
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "profile-core-unreadable");
    }

    #[test]
    fn empty_scope_dir_is_not_a_finding() {
        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        std::fs::create_dir_all(fx.profile_dir.join("node_modules").join("@deepseek-ai")).unwrap();
        let report = fx.run("0.1.1-rc.2");
        assert!(report.findings.is_empty());
    }

    #[test]
    fn utility_libraries_in_profile_are_not_flagged() {
        let fx = Fixture::new();
        fx.cli_core("0.1.1-rc.2");
        fx.profile_core("cosmokit", "1.8.3");
        fx.profile_core("schemastery", "3.18.2");
        let report = fx.run("0.1.1-rc.2");
        assert!(report.findings.is_empty());
    }
}
