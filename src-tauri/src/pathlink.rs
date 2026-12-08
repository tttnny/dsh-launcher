use crate::{ensure, launch, pstr};
use std::fs;
use std::path::{Path, PathBuf};

type Res<T> = Result<T, String>;
pub const MARKER: &str = "# dsh-launcher path link: ";
static LINK_MUTATION: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    Absent,
    Symlink(PathBuf),
    Script(PathBuf),
    Foreign,
}
pub fn home_dir() -> Res<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "读不到本机的 HOME，无法定位 ~/.local/bin".into())
}
pub fn link_path(home: &Path) -> PathBuf {
    home.join(".local/bin/dsh")
}
pub fn inspect(home: &Path) -> LinkState {
    let link = link_path(home);
    let Ok(m) = fs::symlink_metadata(&link) else {
        return LinkState::Absent;
    };
    if m.file_type().is_symlink() {
        return match fs::read_link(&link) {
            Ok(t) if t.is_absolute() => LinkState::Symlink(t),
            Ok(t) => LinkState::Symlink(link.parent().unwrap_or(Path::new("/")).join(t)),
            Err(_) => LinkState::Foreign,
        };
    }
    if !m.is_file() {
        return LinkState::Foreign;
    }
    fs::read_to_string(&link)
        .ok()
        .and_then(|s| {
            s.lines()
                .take(3)
                .find_map(|l| l.strip_prefix(MARKER))
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
        })
        .map_or(LinkState::Foreign, LinkState::Script)
}
pub fn linked_to(st: &LinkState, vers: &[&Path]) -> Option<PathBuf> {
    match st {
        LinkState::Symlink(t) => vers
            .iter()
            .copied()
            .find(|d| t.starts_with(d))
            .map(Path::to_path_buf),
        LinkState::Script(d) => vers
            .iter()
            .copied()
            .find(|v| crate::config::paths_equal(v, d))
            .map(Path::to_path_buf),
        _ => None,
    }
}
fn ensure_replaceable(st: &LinkState, vers: &[&Path], act: &str) -> Res<()> {
    match st {
        LinkState::Absent => Ok(()),
        _ if linked_to(st, vers).is_some() => Ok(()),
        LinkState::Symlink(t) => Err(format!(
            "~/.local/bin/dsh 指向 {}，不是启动器登记的版本{act}",
            t.display()
        )),
        _ => Err(format!("~/.local/bin/dsh 不是启动器登记的{act}")),
    }
}
pub fn register(home: &Path, vdir: &Path, vers: &[&Path]) -> Res<()> {
    let _g = LINK_MUTATION.lock().unwrap();
    ensure_replaceable(&inspect(home), vers, "；先把它移走再登记")?;
    let entry = launch::version_bin_dir(vdir).join("dsh");
    let tgt = if entry.is_file() {
        entry
    } else {
        launch::version_bin(vdir)
    };
    ensure!(
        tgt.is_file(),
        "这个版本没有 dsh 启动文件（{}），先把它装好再登记",
        tgt.display()
    );
    let link = link_path(home);
    let par = link.parent().ok_or("无法定位 dsh 命令目录")?;
    fs::create_dir_all(par).map_err(|e| format!("建立 {} 失败：{e}", par.display()))?;
    let stage = par.join(format!(".dsh-launcher-link-{}", uuid::Uuid::new_v4()));
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(&stage)
        .map_err(|e| format!("准备 dsh 命令失败：{e}"))?;
    let staged = stage.join("dsh");
    let res = (|| {
        if is_exec(&tgt) {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&tgt, &staged)
                .map_err(|e| format!("在 {} 建立 dsh 命令失败：{e}", staged.display()))?;
            #[cfg(not(unix))]
            return Err(format!(
                "在 {} 建立 dsh 命令失败：这个系统不支持符号链接",
                staged.display()
            ));
        } else {
            let body = format!(
                "#!/bin/sh\n{MARKER}{}\nexec node {} \"$@\"\n",
                vdir.display(),
                crate::remote::quote(&pstr(&tgt))
            );
            fs::write(&staged, body)
                .map_err(|e| format!("在 {} 建立 dsh 命令失败：{e}", staged.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("设置 {} 的可执行权限失败：{e}", staged.display()))?;
            }
        }
        ensure_replaceable(&inspect(home), vers, "；先把它移走再登记")?;
        fs::rename(&staged, &link).map_err(|e| format!("替换 {} 失败：{e}", link.display()))
    })();
    let _ = (fs::remove_file(&staged), fs::remove_dir(&stage));
    res
}
pub fn unregister(home: &Path, vers: &[&Path]) -> Res<()> {
    let _g = LINK_MUTATION.lock().unwrap();
    let st = inspect(home);
    if st == LinkState::Absent {
        return Ok(());
    }
    ensure_replaceable(&st, vers, "，没有改动它")?;
    remove_link(home)
}
pub fn unlink_version(home: &Path, vdir: &Path) -> Res<()> {
    let _g = LINK_MUTATION.lock().unwrap();
    let ours = match inspect(home) {
        LinkState::Symlink(t) => t.starts_with(vdir),
        LinkState::Script(d) => crate::config::paths_equal(&d, vdir),
        _ => false,
    };
    if ours {
        remove_link(home)
    } else {
        Ok(())
    }
}
fn remove_link(home: &Path) -> Res<()> {
    let link = link_path(home);
    match fs::remove_file(&link) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("删除 {} 失败：{e}", link.display())),
    }
}
fn is_exec(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    p.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn register_unregister_script_and_foreign_guards_work() {
        let d = TempDir::new("pl");
        let (v1, v2) = (d.join("v1"), d.join("v2"));
        let b1 = launch::version_bin(&v1);
        d.write_exe(b1.strip_prefix(&d.0).unwrap(), "#!/bin/sh\n");
        let b2 = launch::version_bin(&v2);
        d.write(b2.strip_prefix(&d.0).unwrap(), "console.log(1)\n");
        let vs = [v1.as_path(), v2.as_path()];

        register(&d.0, &v1, &vs).unwrap();
        assert_eq!(linked_to(&inspect(&d.0), &vs), Some(v1.clone()));
        register(&d.0, &v2, &vs).unwrap();
        assert!(matches!(inspect(&d.0), LinkState::Script(_)));
        unlink_version(&d.0, &v1).unwrap();
        assert_eq!(linked_to(&inspect(&d.0), &vs), Some(v2.clone()));
        unregister(&d.0, &vs).unwrap();
        assert_eq!(inspect(&d.0), LinkState::Absent);

        d.write(".local/bin/dsh", "user-script");
        assert!(register(&d.0, &v1, &vs).is_err() && unregister(&d.0, &vs).is_err());
    }
}
