use crate::config::{resolve_host, DshHome, Host};
use crate::native::{
    bundle_from_native, bundle_offline, pick_text, NativeClient, NativeTransport, ReqwestTransport,
};
use crate::process::{lock_lifecycle, manageable_url, running_for_profile, RunningEntry};
use crate::{bail, ensure, err, pstr, AppState};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::State;
type Res<T> = Result<T, String>;
const GITHUB_CLIENT_ID: &str = "Ov23li6vtlVd83282YL6";
pub(crate) fn github_api_url(path: &str) -> String {
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("https://api.github.com{path}{sep}client_id={GITHUB_CLIENT_ID}")
}
pub(crate) fn http_client(secs: u64) -> Res<reqwest::Client> {
    crate::proxy::apply(reqwest::Client::builder())?
        .timeout(std::time::Duration::from_secs(secs))
        .user_agent("dsh-launcher")
        .build()
        .map_err(err("创建 HTTP 客户端失败"))
}
pub(crate) async fn read_body(mut r: reqwest::Response, limit: usize, over: &str) -> Res<Vec<u8>> {
    ensure!(
        r.content_length().is_none_or(|n| n <= limit as u64),
        "{over}"
    );
    let mut out = vec![];
    while let Some(c) = r
        .chunk()
        .await
        .map_err(|e| format!("读取 HTTP 响应失败：{e}"))?
    {
        ensure!(c.len() <= limit - out.len(), "{over}");
        out.extend_from_slice(&c);
    }
    Ok(out)
}
pub(crate) async fn fetch_json(url: &str, cap: usize) -> Res<Value> {
    let r = http_client(30)?
        .get(url)
        .send()
        .await
        .map_err(|e| format!("请求失败 {url}: {e}"))?;
    let st = r.status();
    ensure!(st.is_success(), "请求失败 {url}: HTTP {st}");
    let b = read_body(r, cap, "响应过大")
        .await
        .map_err(|e| format!("{url}：{e}"))?;
    serde_json::from_slice(&b).map_err(|e| format!("解析 JSON 失败 {url}: {e}"))
}
#[tauri::command(rename_all = "snake_case")]
pub async fn list_plugins(
    state: State<'_, AppState>,
    home_id: String,
    profile: String,
    instance_id: Option<String>,
) -> Res<Value> {
    list_plugins_via(
        &state,
        Arc::new(ReqwestTransport::new()?),
        &home_id,
        &profile,
        instance_id.as_deref(),
    )
    .await
}
fn view_json(mode: &str, iid: Option<&str>, reason: Option<&str>, bundles: Vec<Value>) -> Value {
    json!({"mode": mode, "instanceId": iid, "reason": reason, "bundles": bundles})
}
async fn list_plugins_via(
    s: &AppState,
    tr: Arc<dyn NativeTransport>,
    hid: &str,
    prof: &str,
    iid: Option<&str>,
) -> Res<Value> {
    const NOT_RUN: &str = "实例未在运行：启动该实例后即可在这里管理它的补丁层。";
    const ADOPTED: &str = "该实例由系统接管（DSH 自行重启），没有可用的启动 token，无法管理补丁层。请从启动器重启该实例。";
    let (home, host) = home_and_host(s, hid)?;
    if let Some(why) = unreachable_note(s, &host) {
        return Ok(view_json("unreachable", None, Some(&why), vec![]));
    }
    let (mode, why) = match running_for_profile(s, hid, prof, iid).await? {
        None => ("not-running", NOT_RUN.into()),
        Some(e) if manageable_url(&e).is_none() => {
            if e.adopted {
                ("adopted", ADOPTED.into())
            } else {
                ("not-running", NOT_RUN.into())
            }
        }
        Some(e) => match connect_run(s, tr, e).await {
            Ok((entry, url, cli)) => {
                let bs = cli
                    .list_bundles()
                    .await?
                    .iter()
                    .map(|b| bundle_from_native(b, "zh-CN"))
                    .collect();
                entry.check_url(s, &url).await?;
                return Ok(view_json("managed", Some(&entry.id), None, bs));
            }
            Err(e) => ("unreachable", e),
        },
    };
    Ok(view_json(
        mode,
        None,
        Some(&why),
        profile_projection(s, &host, &home, prof).await,
    ))
}
fn home_and_host(s: &AppState, hid: &str) -> Res<(DshHome, Host)> {
    let c = s.cfg();
    let hm = c.home(hid)?.clone();
    Ok((hm.clone(), resolve_host(&c, Some(&hm.host_id))?.clone()))
}
fn unreachable_note(s: &AppState, h: &Host) -> Option<String> {
    let r = s.host_unreachable_reason(&h.id)?;
    Some(format!("主机「{}」现在连不上（{r}）。那台机器上的实例问不到，Profile 文件也读不到；恢复连接后点「重试」。", h.display_name))
}
async fn profile_projection(s: &AppState, h: &Host, hm: &DshHome, prof: &str) -> Vec<Value> {
    let Ok(dir) = crate::profile::profile_dir(&hm.path, prof) else {
        return vec![];
    };
    if h.builtin {
        let raw = std::fs::read_to_string(dir.join("package.json")).ok();
        return offline_bundles_from(raw.as_deref(), |n| {
            let s = std::fs::read_to_string(dir.join("node_modules").join(n).join("package.json"))
                .ok()?;
            serde_json::from_str::<Value>(&s)
                .ok()?
                .get("version")?
                .as_str()
                .map(String::from)
        });
    }
    let Ok(rh) = crate::ssh::RemoteHost::of(h, &s.data_dir) else {
        return vec![];
    };
    let Ok(files) = s.rem(&rh).profile_packages(&pstr(&dir)).await else {
        return vec![];
    };
    let raw = files
        .manifest
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok());
    offline_bundles_from(raw, |n| files.installed.get(n).cloned())
}
pub(crate) fn offline_bundles_from(
    manifest: Option<&str>,
    ver: impl Fn(&str) -> Option<String>,
) -> Vec<Value> {
    let Some(doc) = manifest.and_then(|r| serde_json::from_str::<Value>(r).ok()) else {
        return vec![];
    };
    let sel: Vec<String> = doc
        .pointer("/dsh/profile/bundles")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let deps = doc.get("dependencies").and_then(Value::as_object);
    let mut names = sel.clone();
    if let Some(m) = deps {
        for k in m.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
    }
    names
        .into_iter()
        .map(|n| {
            bundle_offline(
                &n,
                sel.contains(&n),
                deps.is_some_and(|m| m.contains_key(&n)),
                ver(&n),
            )
        })
        .collect()
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveBundleInput {
    #[serde(alias = "home_id")]
    pub home_id: String,
    pub profile: String,
    #[serde(default)]
    pub instance_id: Option<String>,
    pub name: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetBundleEnabledInput {
    #[serde(flatten)]
    pub base: RemoveBundleInput,
    pub enabled: bool,
}
#[tauri::command(rename_all = "snake_case")]
pub async fn set_bundle_enabled(
    state: State<'_, AppState>,
    input: SetBundleEnabledInput,
) -> Res<Value> {
    mutate_bundle(
        &state,
        Arc::new(ReqwestTransport::new()?),
        &input.base,
        Some(input.enabled),
    )
    .await
}
#[tauri::command(rename_all = "snake_case")]
pub async fn remove_bundle(state: State<'_, AppState>, input: RemoveBundleInput) -> Res<Value> {
    mutate_bundle(&state, Arc::new(ReqwestTransport::new()?), &input, None).await
}
async fn mutate_bundle(
    s: &AppState,
    tr: Arc<dyn NativeTransport>,
    inp: &RemoveBundleInput,
    en: Option<bool>,
) -> Res<Value> {
    let (_, host) = home_and_host(s, &inp.home_id)?;
    if let Some(why) = unreachable_note(s, &host) {
        return Err(why);
    }
    let entry = running_for_profile(s, &inp.home_id, &inp.profile, inp.instance_id.as_deref())
        .await?
        .ok_or("实例未在运行，请先启动实例")?;
    if manageable_url(&entry).is_none() {
        bail!(
            "{}",
            if entry.adopted {
                "该实例由系统接管，无法管理插件"
            } else {
                "实例未在运行，请先启动实例"
            }
        );
    }
    let (entry, url, cli) = connect_run(s, tr, entry).await?;
    let _lc = lock_lifecycle(s).await?;
    entry.check_url(s, &url).await?;
    let (r, what) = match en {
        Some(v) => (
            cli.call("setBundleEnabled", json!({"name": inp.name, "enabled": v}))
                .await?,
            "解析改动结果失败",
        ),
        None => (
            cli.call("removeBundle", json!({"name": inp.name})).await?,
            "解析卸载结果失败",
        ),
    };
    let changed = r.get("changed").and_then(Value::as_bool).ok_or(what)?;
    let (app, stage, target) = (
        r.get("application").and_then(Value::as_str).ok_or(what)?,
        r.get("stage").and_then(Value::as_str).ok_or(what)?,
        r.get("target").and_then(Value::as_str).ok_or(what)?,
    );
    let code = r
        .pointer("/error/code")
        .and_then(Value::as_str)
        .map(String::from);
    let mut diag = r
        .pointer("/error/diagnostic")
        .and_then(|d| pick_text(d, "zh-CN"));
    if !changed {
        if let Some(c) = &code {
            diag = Some(refusal_reason(c, diag.as_deref()));
        }
    }
    let warnings: Vec<String> = r
        .get("warnings")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "instanceId": entry.id, "changed": changed, "application": app, "stage": stage,
        "target": target, "errorCode": code, "diagnostic": diag, "warnings": warnings,
    }))
}
async fn connect_run(
    s: &AppState,
    tr: Arc<dyn NativeTransport>,
    e: RunningEntry,
) -> Res<(RunningEntry, String, NativeClient)> {
    let url = e.reachable_url(s).await?;
    e.check_url(s, &url).await?;
    let cli = NativeClient::connect_with(tr, &url).await?;
    e.check_url(s, &url).await?;
    Ok((e, url, cli))
}
fn refusal_reason(code: &str, diag: Option<&str>) -> String {
    let base = match code {
        "management-required" | "unaddressable" => "该条目由 DSH 自身管理，不能在这里改动",
        "not-removable" => "该补丁层随 DSH 发布，只能停用不能移除",
        "unknown-plugin" => "实例里找不到这个插件",
        "" => "实例未说明原因",
        o => o,
    };
    diag.filter(|d| !d.trim().is_empty())
        .map_or_else(|| base.into(), |d| format!("{base}（{d}）"))
}
pub(crate) fn linked_store_document(raw: &str) -> Option<String> {
    raw.lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("storeDir:")
                .map(|v| v.trim().trim_matches(['"', '\'']))
                .filter(|v| !v.is_empty())
                .map(String::from)
        })
        .or_else(|| {
            serde_json::from_str::<Value>(raw)
                .ok()?
                .get("storeDir")?
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
}
pub(crate) fn profile_store_target(pdir: &Path, store: &Path) -> PathBuf {
    let linked = std::fs::read_to_string(pdir.join("node_modules/.modules.yaml"))
        .ok()
        .and_then(|r| linked_store_document(&r));
    store_target_from(linked.as_deref(), store)
}
pub(crate) fn store_target_from(linked: Option<&str>, store: &Path) -> PathBuf {
    let Some(l) = linked else {
        return store.to_path_buf();
    };
    let st = store.to_string_lossy();
    let (a, b) = (l.trim_end_matches('/'), st.trim_end_matches('/'));
    if a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/")) {
        store.to_path_buf()
    } else {
        l.into()
    }
}
fn yaml_dq(v: &str) -> String {
    format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
}
fn edit_file(
    dir: &Path,
    name: &str,
    mk: bool,
    f: impl FnOnce(Option<&str>) -> Option<String>,
) -> Res<()> {
    let p = dir.join(name);
    let raw = match std::fs::read_to_string(&p) {
        Ok(r) => Some(r),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => bail!("读取 {name} 失败: {e}"),
    };
    if let Some(out) = f(raw.as_deref()) {
        if mk {
            std::fs::create_dir_all(dir).map_err(err("创建 profile 目录失败"))?;
        }
        std::fs::write(&p, out).map_err(|e| format!("写入 {name} 失败: {e}"))?;
    }
    Ok(())
}
pub(crate) fn ensure_profile_store_pin(dir: &Path, store: &Path) -> Res<()> {
    edit_file(dir, "pnpm-workspace.yaml", true, |r| {
        store_pin_document(r, store)
    })
}
pub(crate) fn store_pin_document(raw: Option<&str>, store: &Path) -> Option<String> {
    let raw = raw.unwrap_or("packages:\n  - .\n\nnodeLinker: hoisted\nautoInstallPeers: false\n");
    let pin = format!("storeDir: {}", yaml_dq(&store.to_string_lossy()));
    let mut ls: Vec<String> = raw.lines().map(String::from).collect();
    let (mut found, mut ch) = (false, false);
    for l in &mut ls {
        let t = l.trim_start();
        if l.len() == t.len() && t.starts_with("storeDir:") {
            found = true;
            if t != pin {
                (*l, ch) = (pin.clone(), true);
            }
        }
    }
    if !found {
        if ls.last().is_some_and(|l| !l.trim().is_empty()) {
            ls.push(String::new());
        }
        ls.push(pin);
        ch = true;
    }
    ch.then(|| format!("{}\n", ls.join("\n")))
}
pub(crate) fn ensure_profile_npmrc(dir: &Path) -> Res<()> {
    edit_file(dir, ".npmrc", false, |r| npmrc_document(r.unwrap_or("")))
}
pub(crate) fn npmrc_document(raw: &str) -> Option<String> {
    const KEY: &str = "auto-install-peers";
    let mut ls: Vec<String> = raw.lines().map(String::from).collect();
    let (mut found, mut ch) = (false, false);
    for l in &mut ls {
        let t = l.trim();
        if !t.starts_with(['#', ';']) {
            if let Some((_, v)) = t.split_once('=').filter(|(k, _)| k.trim() == KEY) {
                found = true;
                if v.trim() != "false" {
                    (*l, ch) = (format!("{KEY}=false"), true);
                }
            }
        }
    }
    if !found {
        if ls.last().is_some_and(|l| !l.trim().is_empty()) {
            ls.push(String::new());
        }
        ls.extend([
            "# DSH: core packages come from the CLI dependency tree;".into(),
            "# a profile must never resolve its own copy.".into(),
            format!("{KEY}=false"),
        ]);
        ch = true;
    }
    ch.then(|| format!("{}\n", ls.join("\n")))
}
pub(crate) fn ensure_build_scripts_allowed(dir: &Path, approve: &[String]) -> Res<()> {
    edit_file(dir, "pnpm-workspace.yaml", false, |r| {
        build_scripts_manifest(r.unwrap_or(""), approve)
    })
}
pub(crate) fn build_scripts_manifest(raw: &str, approve: &[String]) -> Option<String> {
    let mut ls: Vec<String> = if raw.trim().is_empty() {
        vec!["packages:".into(), "  - .".into()]
    } else {
        raw.lines().map(String::from).collect()
    };
    let mut ch = false;
    for l in &mut ls {
        if l.contains("set this to true or false") {
            *l = l.replace("set this to true or false", "true");
            ch = true;
        }
    }
    if !ls.iter().any(|l| l.contains("onlyBuiltDependencies")) {
        ls.extend([
            String::new(),
            "onlyBuiltDependencies:".into(),
            "  - '*'".into(),
        ]);
        ch = true;
    }
    let hdr = ls
        .iter()
        .position(|l| l.trim_start().starts_with("allowBuilds:"))
        .unwrap_or_else(|| {
            ls.extend([String::new(), "allowBuilds:".into()]);
            ch = true;
            ls.len() - 1
        });
    let named: Vec<String> = ls[hdr + 1..]
        .iter()
        .take_while(|l| l.trim().is_empty() || l.starts_with([' ', '\t']))
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, _)| k.trim().trim_matches(['\'', '"']).into())
        })
        .collect();
    let miss: Vec<_> = approve
        .iter()
        .filter(|n| !named.iter().any(|x| x == *n))
        .collect();
    if !miss.is_empty() {
        let mut at = ls[hdr + 1..]
            .iter()
            .position(|l| !l.trim().is_empty() && !l.starts_with([' ', '\t']))
            .map_or(ls.len(), |o| hdr + 1 + o);
        while at > hdr + 1 && ls[at - 1].trim().is_empty() {
            at -= 1;
        }
        for (i, n) in miss.iter().enumerate() {
            let ok = n.starts_with(|c: char| c.is_ascii_alphanumeric())
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/'));
            ls.insert(
                at + i,
                format!("  {}: true", if ok { (*n).clone() } else { yaml_dq(n) }),
            );
        }
        ch = true;
    }
    ch.then(|| {
        let out = ls.join("\n");
        if out.ends_with('\n') {
            out
        } else {
            format!("{out}\n")
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::testing::FakeTransport as NativeFake;
    use crate::test_support::{self as ts, TempDir};

    #[test]
    fn offline_bundles_and_manifest_editors_work() {
        let bs = offline_bundles_from(
            Some(r#"{"dsh":{"profile":{"bundles":["a"]}},"dependencies":{"a":"^1","b":"^2"}}"#),
            |n| (n == "a").then(|| "1.2.3".into()),
        );
        assert_eq!(bs.len(), 2);
        assert!(bs[0]["name"] == "a" && bs[0]["enabled"] == true && bs[0]["version"] == "1.2.3");
        assert!(bs[1]["name"] == "b" && bs[1]["enabled"] == false && bs[1]["installed"] == true);

        let pin = store_pin_document(None, Path::new("/s/p")).unwrap();
        assert!(pin.contains("storeDir: \"/s/p\""));
        assert!(store_pin_document(Some(&pin), Path::new("/s/p")).is_none());
        assert_eq!(
            linked_store_document("storeDir: '/x'\n").as_deref(),
            Some("/x")
        );
        assert_eq!(
            store_target_from(Some("/a/v10"), Path::new("/a")),
            Path::new("/a")
        );
        assert_eq!(
            store_target_from(Some("/other"), Path::new("/a")),
            Path::new("/other")
        );

        let rc = npmrc_document("auto-install-peers=true\n").unwrap();
        assert!(rc.contains("auto-install-peers=false") && npmrc_document(&rc).is_none());

        let m = build_scripts_manifest("", &["esbuild".into(), "@scope/pkg".into()]).unwrap();
        assert!(m.contains("esbuild: true") && m.contains("\"@scope/pkg\": true"));
        assert!(build_scripts_manifest(&m, &["esbuild".into(), "@scope/pkg".into()]).is_none());
    }

    #[tokio::test]
    async fn live_and_offline_plugin_views_and_refusals_work() {
        let d = TempDir::new("plg");
        let hdir = d.join("home");
        std::fs::create_dir_all(hdir.join("profiles/web")).unwrap();
        std::fs::write(
            hdir.join("profiles/web/package.json"),
            r#"{"dsh":{"profile":{"bundles":["x"]}},"dependencies":{"x":"1"}}"#,
        )
        .unwrap();
        let cfg = crate::config::Config {
            hosts: vec![Host::local()],
            homes: vec![ts::home("hm", crate::config::LOCAL_HOST_ID, hdir)],
            ..Default::default()
        };
        let st = ts::state_with(d.0.clone(), cfg, crate::remote::testing::idle());
        let tr = Arc::new(NativeFake::new());
        let off = list_plugins_via(&st, tr.clone(), "hm", "web", None)
            .await
            .unwrap();
        assert_eq!(off["mode"], "not-running");
        assert_eq!(off["bundles"].as_array().unwrap().len(), 1);
        assert!(refusal_reason("not-removable", Some("core")).contains("只能停用"));
    }

    use std::io::{Read, Write};

    async fn chunked_body(
        chunks: &'static [&'static [u8]],
        limit: usize,
        end_before_result: bool,
    ) -> Result<Vec<u8>, String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (finished, result_seen) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            for chunk in chunks {
                write!(stream, "{:x}\r\n", chunk.len()).unwrap();
                stream.write_all(chunk).unwrap();
                stream.write_all(b"\r\n").unwrap();
            }
            if end_before_result {
                stream.write_all(b"0\r\n\r\n").unwrap();
            } else {
                result_seen
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client.get(url).send().await.unwrap();
        assert!(response.content_length().is_none());
        let result = read_body(response, limit, "too big").await;
        let _ = finished.send(());
        server.join().unwrap();
        result
    }

    #[tokio::test]
    async fn chunked_responses_obey_the_limit_without_content_length() {
        assert_eq!(
            chunked_body(&[b"abc", b"de"], 5, true).await.unwrap(),
            b"abcde"
        );
        assert_eq!(
            chunked_body(&[b"abc", b"def"], 5, false).await.unwrap_err(),
            "too big"
        );
    }
}
