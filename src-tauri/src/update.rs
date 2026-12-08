use crate::plugins::{github_api_url, http_client, read_body};
use crate::{bail, ensure, err, ser};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use tauri::{ipc::Channel, AppHandle, Manager};
use tokio::io::AsyncWriteExt;
type Res<T> = Result<T, String>;
const RELEASES_API: &str = "/repos/tttnny/dsh-launcher/releases?per_page=100";
const LATEST_API: &str = "/repos/tttnny/dsh-launcher/releases/latest";
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
const SIGNED_LABEL: &str = "Signed macOS installer";
#[derive(Clone)]
struct DownloadedUpdate {
    path: PathBuf,
    version: semver::Version,
    prerelease: bool,
    url: String,
    published_at: Option<String>,
    size: u64,
    hash: String,
}
impl DownloadedUpdate {
    fn info(&self, ch: &str, dev: bool) -> Option<Value> {
        let v = self.version.to_string();
        (dev || (!self.prerelease && self.version.pre.is_empty())).then(|| {
            info_json(
                ch,
                Some((&v, &self.url, self.published_at.as_deref())),
                true,
                true,
            )
        })
    }
}
static DOWNLOADED: tokio::sync::Mutex<Option<DownloadedUpdate>> =
    tokio::sync::Mutex::const_new(None);
static RELAUNCH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
fn info_json(ch: &str, rel: Option<(&str, &str, Option<&str>)>, has: bool, ready: bool) -> Value {
    let (latest, url, published_at) =
        rel.map_or((None, None, None), |(l, u, p)| (Some(l), Some(u), p));
    json!({
        "current": env!("CARGO_PKG_VERSION"), "channel": ch, "up_to_date": rel.is_none(),
        "latest": latest, "url": url, "published_at": published_at,
        "has_installer": has, "ready_to_restart": ready,
    })
}
#[derive(Debug, Deserialize)]
struct ReleaseEntry {
    tag_name: String,
    html_url: String,
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}
#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    size: u64,
    digest: Option<String>,
    label: Option<String>,
}
fn parse_tag(tag: &str) -> Option<semver::Version> {
    semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}
fn mac_installer<'a>(r: &'a ReleaseEntry, arch: &str) -> Option<(&'a ReleaseAsset, &'a str)> {
    let ver = parse_tag(&r.tag_name)?;
    ["universal", arch].into_iter().find_map(|a| {
        let name = format!("dsh-launcher_{ver}_{a}.dmg");
        let x = r
            .assets
            .iter()
            .find(|x| x.name == name && x.label.as_deref() == Some(SIGNED_LABEL))?;
        let h = x.digest.as_deref()?.strip_prefix("sha256:")?;
        (h.len() == 64
            && h.bytes().all(|b| b.is_ascii_hexdigit())
            && (1..=MAX_INSTALLER_BYTES).contains(&x.size))
        .then_some((x, h))
    })
}
fn eligible(r: &ReleaseEntry, cur: &semver::Version, dev: bool) -> Option<semver::Version> {
    let v = parse_tag(&r.tag_name)?;
    (!r.draft && (dev || (!r.prerelease && v.pre.is_empty())) && &v > cur).then_some(v)
}
struct ReleaseFeed {
    releases: Vec<ReleaseEntry>,
    err: Option<String>,
}
impl ReleaseFeed {
    fn find(
        &self,
        cur: &semver::Version,
        dev: bool,
        req: Option<&semver::Version>,
    ) -> Res<Option<&ReleaseEntry>> {
        let p = self
            .releases
            .iter()
            .filter_map(|r| {
                eligible(r, cur, dev)
                    .filter(|v| req.is_none_or(|x| v == x))
                    .map(|v| (v, r))
            })
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, r)| r);
        match (p, &self.err) {
            (None, Some(e)) => Err(e.clone()),
            _ => Ok(p),
        }
    }
}
fn current_version() -> Res<semver::Version> {
    let v = env!("CARGO_PKG_VERSION");
    semver::Version::parse(v).map_err(|e| format!("当前版本号无效 {v}: {e}"))
}
async fn fetch_releases() -> Res<ReleaseFeed> {
    let cli = http_client(15)?;
    let (u1, u2) = (github_api_url(LATEST_API), github_api_url(RELEASES_API));
    let (lat, list) = tokio::join!(
        fetch_opt::<ReleaseEntry>(&cli, &u1, "GitHub Releases Latest"),
        fetch_opt::<Vec<ReleaseEntry>>(&cli, &u2, "GitHub Releases 列表"),
    );
    let list = list.and_then(|v| v.ok_or_else(|| "GitHub Releases 列表 返回 HTTP 404".into()));
    let (releases, err) = match (lat, list) {
        (Ok(lat), Ok(mut rels)) => {
            if let Some(l) = lat {
                rels.retain(|r| r.tag_name != l.tag_name);
                rels.push(l);
            }
            (rels, None)
        }
        (Ok(lat), Err(e)) => (lat.into_iter().collect(), Some(e)),
        (Err(e), Ok(rels)) => (rels, Some(e)),
        (Err(a), Err(b)) => bail!("{a}；{b}"),
    };
    Ok(ReleaseFeed { releases, err })
}
async fn fetch_opt<T: serde::de::DeserializeOwned>(
    cli: &reqwest::Client,
    url: &str,
    src: &str,
) -> Res<Option<T>> {
    let r = cli
        .get(url)
        .send()
        .await
        .map_err(|e| format!("请求 {src} 失败: {e}"))?;
    let st = r.status();
    if st == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    ensure!(st.is_success(), "{src} 返回 HTTP {st}");
    let b = read_body(r, MAX_BYTES, &format!("{src} 响应过大")).await?;
    serde_json::from_slice(&b)
        .map(Some)
        .map_err(|e| format!("解析 {src} JSON 失败: {e}"))
}
fn cache_dir(app: &AppHandle) -> Res<PathBuf> {
    app.path()
        .app_cache_dir()
        .map(|d| d.join("launcher-update"))
        .map_err(ser)
}
fn release_installer<'a>(
    dir: &Path,
    r: &'a ReleaseEntry,
    version: semver::Version,
) -> Option<(DownloadedUpdate, &'a ReleaseAsset)> {
    let (a, h) = mac_installer(r, std::env::consts::ARCH)?;
    let u = DownloadedUpdate {
        path: dir.join(&a.name),
        version,
        prerelease: r.prerelease,
        url: r.html_url.clone(),
        published_at: r.published_at.clone(),
        size: a.size,
        hash: h.into(),
    };
    Some((u, a))
}
fn hash_file(path: &Path, limit: Option<u64>) -> std::io::Result<(u64, String)> {
    let (mut f, mut dig) = (std::fs::File::open(path)?, Sha256::new());
    let n = match limit {
        Some(lim) => std::io::copy(&mut f.take(lim), &mut dig)?,
        None => std::io::copy(&mut f, &mut dig)?,
    };
    Ok((n, format!("{:x}", dig.finalize())))
}
fn sha256_matches(path: &Path, size: u64, hash: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size)
        && hash_file(path, Some(size + 1))
            .is_ok_and(|(n, h)| n == size && h.eq_ignore_ascii_case(hash))
}
fn recover_cached(
    dir: &Path,
    cur: &semver::Version,
    dev: bool,
    rels: &[ReleaseEntry],
) -> Option<DownloadedUpdate> {
    let mut cs: Vec<_> = rels
        .iter()
        .filter_map(|r| release_installer(dir, r, eligible(r, cur, dev)?).map(|(u, _)| u))
        .collect();
    cs.sort_by(|a, b| b.version.cmp(&a.version));
    cs.into_iter()
        .find(|u| sha256_matches(&u.path, u.size, &u.hash))
}
fn parse_channel(raw: Option<&str>, cur: &semver::Version) -> Res<bool> {
    match raw.map(|c| c.trim().to_ascii_lowercase()).as_deref() {
        None => Ok(!cur.pre.is_empty()),
        Some("dev") => Ok(true),
        Some("release") => Ok(false),
        Some(o) => bail!("无效的更新渠道: {o}"),
    }
}
#[tauri::command]
pub async fn check_launcher_update(app: AppHandle, channel: Option<String>) -> Res<Value> {
    let (cur, cur_raw) = (current_version()?, env!("CARGO_PKG_VERSION"));
    let dev = parse_channel(channel.as_deref(), &cur)?;
    let ch = if dev { "dev" } else { "stable" };
    if let Some(info) = DOWNLOADED
        .lock()
        .await
        .as_ref()
        .and_then(|u| u.info(ch, dev))
    {
        return Ok(info);
    }
    let feed = fetch_releases().await?;
    crate::log_debug!(
        "GitHub Releases API 解析出 {} 条发布记录",
        feed.releases.len()
    );
    let Some(r) = feed.find(&cur, dev, None)? else {
        crate::log_info!("启动器已是最新（{cur_raw}）");
        return Ok(info_json(ch, None, false, false));
    };
    crate::log_info!("发现新版本 {}（当前 {cur_raw}，{ch} 渠道）", r.tag_name);
    let has = mac_installer(r, std::env::consts::ARCH).is_some();
    let cdir = cache_dir(&app).ok().filter(|d| d.is_dir());
    let can = (has || cdir.is_some()) && can_update_in_place().await;
    let info = info_json(
        ch,
        Some((
            r.tag_name.trim_start_matches('v'),
            &r.html_url,
            r.published_at.as_deref(),
        )),
        has && can,
        false,
    );
    if let Some(dir) = cdir.filter(|_| can) {
        let mut dl = DOWNLOADED.lock().await;
        if let Some(u) = dl.as_ref() {
            return Ok(u.info(ch, dev).unwrap_or(info));
        }
        let allow_pre = dev && !cur.pre.is_empty();
        let rec = tauri::async_runtime::spawn_blocking(move || {
            recover_cached(&dir, &cur, allow_pre, &feed.releases)
        })
        .await
        .map_err(|e| format!("校验已下载的安装包失败：{e}"))?;
        if let Some(u) = rec {
            let ready = u.info(ch, dev).unwrap_or(info);
            *dl = Some(u);
            return Ok(ready);
        }
    }
    Ok(info)
}
#[tauri::command]
pub async fn download_launcher_update(
    app: AppHandle,
    version: String,
    on_progress: Channel<u8>,
) -> Res<()> {
    let mut dl = DOWNLOADED
        .try_lock()
        .map_err(|_| "启动器正在下载或安装更新")?;
    ensure!(
        can_update_in_place().await,
        "当前启动器无法原位更新，请打开发布页面手动安装签名版"
    );
    let cur = current_version()?;
    let ver = semver::Version::parse(&version).map_err(err("无效的版本号"))?;
    ensure!(
        ver > cur && (!cur.pre.is_empty() || ver.pre.is_empty()),
        "该版本不适用于当前启动器"
    );
    let feed = fetch_releases().await?;
    let rel = feed
        .find(&cur, !cur.pre.is_empty(), Some(&ver))?
        .ok_or("找不到该版本，请重新检查更新")?;
    let dir = cache_dir(&app)?;
    let (up, asset) =
        release_installer(&dir, rel, ver).ok_or("该版本没有适用于本机且可校验的安装包")?;
    let url = format!(
        "https://github.com/tttnny/dsh-launcher/releases/download/{}/{}",
        rel.tag_name, asset.name
    );
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(err("创建下载目录失败"))?;
    let part = dir.join(format!("{}.part", uuid::Uuid::new_v4()));
    let mut res = download_file(&url, up.size, &up.hash, &part, &on_progress).await;
    if res.is_ok() {
        res = tokio::fs::rename(&part, &up.path)
            .await
            .map_err(err("保存安装包失败"));
    }
    if let Err(e) = res {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(e);
    }
    let path = up.path.clone();
    if let Some(prev) = dl.replace(up).filter(|p| p.path != path) {
        let _ = tokio::fs::remove_file(prev.path).await;
    }
    Ok(())
}
async fn download_file(
    url: &str,
    size: u64,
    hash: &str,
    path: &Path,
    prog: &Channel<u8>,
) -> Res<()> {
    let mut resp = http_client(600)?
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(err("请求安装包失败"))?;
    let mut f = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(err("创建下载文件失败"))?;
    let (mut got, mut last, mut dig) = (0u64, 0u8, Sha256::new());
    while let Some(c) = resp.chunk().await.map_err(err("下载中断"))? {
        got += c.len() as u64;
        ensure!(got <= size, "安装包大小与 GitHub 发布信息不符");
        f.write_all(&c).await.map_err(err("写入安装包失败"))?;
        dig.update(&c);
        let pct = (got * 100 / size).min(99) as u8;
        if pct > last {
            let _ = prog.send(pct);
            last = pct;
        }
    }
    f.flush().await.map_err(err("写入安装包失败"))?;
    ensure!(
        got == size && format!("{:x}", dig.finalize()).eq_ignore_ascii_case(hash),
        "安装包校验失败，请重新下载"
    );
    Ok(())
}
async fn can_update_in_place() -> bool {
    #[cfg(target_os = "macos")]
    {
        tauri::async_runtime::spawn_blocking(macos::installed_identity)
            .await
            .is_ok_and(|r| r.is_ok())
    }
    #[cfg(not(target_os = "macos"))]
    false
}
#[derive(Debug, Serialize)]
pub struct RestartError {
    message: String,
    action: &'static str,
}
fn re(message: impl Into<String>, action: &'static str) -> RestartError {
    RestartError {
        message: message.into(),
        action,
    }
}
impl From<String> for RestartError {
    fn from(m: String) -> Self {
        re(m, "retry")
    }
}
pub fn relaunch_after_exit() {
    if let Some(exe) = RELAUNCH.get() {
        crate::warn(
            std::process::Command::new(exe).spawn(),
            "更新安装完成，重新打开启动器失败",
        );
    }
}
#[tauri::command]
pub async fn restart_launcher_update(app: AppHandle) -> Result<(), RestartError> {
    let mut dl = DOWNLOADED
        .try_lock()
        .map_err(|_| "启动器正在下载或安装更新".to_string())?;
    let up = dl
        .as_ref()
        .ok_or_else(|| re("请先下载启动器更新", "download"))?;
    #[cfg(target_os = "macos")]
    {
        let copy = up.clone();
        match tauri::async_runtime::spawn_blocking(move || macos::install(&copy))
            .await
            .map_err(|e| format!("安装更新失败：{e}"))?
        {
            Ok(exe) => {
                let _ = RELAUNCH.set(exe);
                let _ = tokio::fs::remove_file(&up.path).await;
                *dl = None;
                app.exit(0);
                Ok(())
            }
            Err(e) => {
                if e.action != "retry" {
                    let _ = tokio::fs::remove_file(&up.path).await;
                    *dl = None;
                }
                Err(e)
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, up, &mut dl);
        Err("当前平台无法原位更新".to_string().into())
    }
}
#[cfg(target_os = "macos")]
mod macos {
    use super::{hash_file, re, DownloadedUpdate, Res, RestartError};
    use crate::{ensure, err2, lossy, ser};
    use std::ffi::{CString, OsStr};
    use std::fs::{self, DirBuilder, File};
    use std::io::{self, Read};
    use std::os::unix::{ffi::OsStrExt, fs::DirBuilderExt};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    const BUNDLE_ID: &str = "in.dsh-plug.dsh-launcher";
    const BUNDLE_NAME: &str = "dsh-launcher.app";
    fn manual(m: impl Into<String>) -> RestartError {
        re(m, "manual")
    }
    fn run(bin: &str, flags: &str, extra: &[&OsStr], act: &str) -> Res<Output> {
        let o = Command::new(bin)
            .args(flags.split_whitespace())
            .args(extra)
            .output()
            .map_err(|e| format!("{act}失败：{e}"))?;
        if o.status.success() {
            Ok(o)
        } else {
            Err(format!("{act}失败：{}", lossy(&o.stderr)))
        }
    }
    struct Staging(PathBuf);
    impl Drop for Staging {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.join(BUNDLE_NAME));
            let _ = fs::remove_file(self.0.join("update.dmg"));
            let _ = fs::remove_dir(self.0.join("image"));
            let _ = fs::remove_dir(&self.0);
        }
    }
    struct Mount(PathBuf);
    impl Drop for Mount {
        fn drop(&mut self) {
            crate::warn(
                run(
                    "/usr/bin/hdiutil",
                    "detach",
                    &[self.0.as_os_str()],
                    "卸载更新磁盘映像",
                ),
                "清理启动器更新磁盘映像失败",
            );
        }
    }
    fn plist(b: &Path, k: &str) -> Res<String> {
        let (c, p) = (format!("Print :{k}"), b.join("Contents/Info.plist"));
        let o = run(
            "/usr/libexec/PlistBuddy",
            "-c",
            &[OsStr::new(&c), p.as_os_str()],
            "读取应用信息",
        )?;
        Ok(lossy(&o.stdout))
    }
    fn signed_req(b: &Path) -> Res<String> {
        run(
            "/usr/bin/codesign",
            "--verify --deep --strict --all-architectures",
            &[b.as_os_str()],
            "验证应用签名",
        )?;
        let o = run(
            "/usr/bin/codesign",
            "-d -r-",
            &[b.as_os_str()],
            "读取应用签名身份",
        )?;
        [&o.stdout, &o.stderr]
            .iter()
            .find_map(|s| {
                String::from_utf8_lossy(s).lines().find_map(|l| {
                    l.trim_start_matches("# ")
                        .strip_prefix("designated => ")
                        .map(str::to_string)
                })
            })
            .filter(|r| r.contains("anchor apple") && !r.contains("cdhash"))
            .ok_or_else(|| "应用缺少可跨版本保留授权的签名身份".into())
    }
    pub(super) fn installed_identity() -> Res<(PathBuf, String)> {
        let exe = tauri::process::current_binary(&tauri::Env::default())
            .map_err(err2("找不到当前启动器"))?;
        let b = exe
            .ancestors()
            .nth(3)
            .filter(|b| {
                b.extension() == Some(OsStr::new("app"))
                    && exe == b.join("Contents/MacOS/dsh-launcher")
            })
            .ok_or("请从已安装的启动器应用检查更新")?;
        ensure!(
            plist(b, "CFBundleIdentifier")? == BUNDLE_ID,
            "当前应用标识无效"
        );
        let par = CString::new(
            b.parent()
                .ok_or("找不到应用安装目录")?
                .as_os_str()
                .as_bytes(),
        )
        .map_err(ser)?;
        ensure!(
            unsafe { libc::access(par.as_ptr(), libc::W_OK) } == 0,
            "应用安装目录不可写"
        );
        Ok((b.to_path_buf(), signed_req(b)?))
    }
    pub(super) fn install(up: &DownloadedUpdate) -> Result<PathBuf, RestartError> {
        let (inst, req) = installed_identity()?;
        install_bundle(up, &inst, &req)
    }
    fn install_bundle(
        up: &DownloadedUpdate,
        inst: &Path,
        req: &str,
    ) -> Result<PathBuf, RestartError> {
        let par = inst
            .parent()
            .ok_or_else(|| "找不到应用安装目录".to_string())?;
        let sp = par.join(format!(".dsh-launcher-update-{}", uuid::Uuid::new_v4()));
        DirBuilder::new()
            .mode(0o700)
            .create(&sp)
            .map_err(err2("无法在应用安装目录准备更新"))?;
        let stage = Staging(sp);
        let img = stage.0.join("update.dmg");
        let src = File::open(&up.path).map_err(|e| {
            let a = if e.kind() == io::ErrorKind::NotFound {
                "download"
            } else {
                "retry"
            };
            re(format!("读取安装包失败：{e}"), a)
        })?;
        let mut dst = File::create_new(&img).map_err(err2("准备安装包失败"))?;
        let sz = io::copy(&mut src.take(up.size + 1), &mut dst).map_err(err2("复制安装包失败"))?;
        drop(dst);
        let (_, hash) = hash_file(&img, None).map_err(err2("校验安装包失败"))?;
        if sz != up.size || !hash.eq_ignore_ascii_case(&up.hash) {
            return Err(re("安装包校验失败，请重新下载", "download"));
        }
        let mnt = stage.0.join("image");
        fs::create_dir(&mnt).map_err(err2("准备更新磁盘映像失败"))?;
        let staged = stage.0.join(BUNDLE_NAME);
        {
            run(
                "/usr/bin/hdiutil",
                "attach -readonly -nobrowse -noautoopen -mountpoint",
                &[mnt.as_os_str(), img.as_os_str()],
                "挂载更新磁盘映像",
            )?;
            let mounted = Mount(mnt);
            let src = mounted.0.join(BUNDLE_NAME);
            if !fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()) {
                return Err(manual("安装包缺少启动器应用，请在发布页面查看安装说明"));
            }
            run(
                "/usr/bin/ditto",
                "",
                &[src.as_os_str(), staged.as_os_str()],
                "复制新版本",
            )?;
        }
        let ver = up.version.to_string();
        for (k, v) in [
            ("CFBundleIdentifier", BUNDLE_ID),
            ("CFBundleExecutable", "dsh-launcher"),
            ("CFBundleShortVersionString", ver.as_str()),
        ] {
            if plist(&staged, k).map_err(manual)? != v {
                return Err(manual("安装包中的应用标识、入口或版本与发布信息不符"));
            }
        }
        if signed_req(&staged).map_err(manual)? != req {
            return Err(manual(
                "新版应用签名身份与当前版本不同，请在发布页面查看安装说明",
            ));
        }
        let rarg = format!("-R={req}");
        run(
            "/usr/bin/codesign",
            "--verify --all-architectures",
            &[OsStr::new(&rarg), staged.as_os_str()],
            "验证新版本的签名身份",
        )
        .map_err(manual)?;
        let cstr =
            |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(err2("替换启动器失败"));
        let (a, b) = (cstr(inst)?, cstr(&staged)?);
        if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } != 0 {
            return Err(format!("替换启动器失败：{}", io::Error::last_os_error()).into());
        }
        Ok(inst.join("Contents/MacOS/dsh-launcher"))
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::MetadataExt;

        #[test]
        #[ignore = "需要可热更新的同身份签名 .app 与 DMG，发布流程提供"]
        fn signed_dmg_replaces_an_isolated_launcher() {
            let source = std::env::var_os("DSH_TEST_UPDATE_APP").expect("DSH_TEST_UPDATE_APP");
            let image = PathBuf::from(
                std::env::var_os("DSH_TEST_UPDATE_DMG").expect("DSH_TEST_UPDATE_DMG"),
            );
            let root = crate::test_scratch_path("signed-update");
            fs::create_dir(&root).unwrap();
            let installed = root.join(BUNDLE_NAME);
            run(
                "/usr/bin/ditto",
                "",
                &[source.as_os_str(), installed.as_os_str()],
                "复制测试启动器",
            )
            .unwrap();
            let req = signed_req(&installed).unwrap();
            let orig_ino = fs::metadata(&installed).unwrap().ino();
            let (size, hash) = hash_file(&image, None).unwrap();
            let up = DownloadedUpdate {
                path: image,
                version: crate::update::current_version().unwrap(),
                prerelease: false,
                url: String::new(),
                published_at: None,
                size,
                hash,
            };
            let mut bad = up.clone();
            bad.hash = "0".repeat(64);
            assert_eq!(
                install_bundle(&bad, &installed, &req).unwrap_err().action,
                "download"
            );
            assert_eq!(orig_ino, fs::metadata(&installed).unwrap().ino());
            let exe = install_bundle(&up, &installed, &req).unwrap();
            assert_ne!(orig_ino, fs::metadata(&installed).unwrap().ino());
            assert!(exe.is_file() && signed_req(&installed).unwrap() == req);
            assert_eq!(
                plist(&installed, "CFBundleShortVersionString").unwrap(),
                up.version.to_string()
            );
            fs::remove_dir_all(root).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn rel(tag: &str, pre: bool, dmg: Option<(&str, &str, u64)>) -> ReleaseEntry {
        ReleaseEntry {
            tag_name: tag.into(),
            html_url: format!("https://example.com/{tag}"),
            published_at: None,
            draft: false,
            prerelease: pre,
            assets: dmg
                .into_iter()
                .map(|(n, h, s)| ReleaseAsset {
                    name: n.into(),
                    size: s,
                    digest: Some(format!("sha256:{h}")),
                    label: Some(SIGNED_LABEL.into()),
                })
                .collect(),
        }
    }

    #[test]
    fn channel_selection_and_cached_recovery_work() {
        let cur = semver::Version::parse("1.0.0").unwrap();
        assert!(!parse_channel(None, &cur).unwrap());
        assert!(parse_channel(Some("dev"), &cur).unwrap());
        assert!(parse_channel(Some("bad"), &cur).is_err());

        let d = TempDir::new("upd");
        let body = b"dmg-bytes";
        let hash = format!("{:x}", Sha256::digest(body));
        let fname = "dsh-launcher_1.1.0_universal.dmg";
        d.write(fname, std::str::from_utf8(body).unwrap());
        let feed = ReleaseFeed {
            releases: vec![
                rel("v1.0.0", false, None),
                rel("v1.2.0-rc.1", true, None),
                rel("v1.1.0", false, Some((fname, &hash, body.len() as u64))),
            ],
            err: None,
        };
        assert_eq!(
            feed.find(&cur, false, None).unwrap().unwrap().tag_name,
            "v1.1.0"
        );
        assert_eq!(
            feed.find(&cur, true, None).unwrap().unwrap().tag_name,
            "v1.2.0-rc.1"
        );
        assert!(recover_cached(&d.0, &cur, false, &feed.releases).is_some());
    }
}
