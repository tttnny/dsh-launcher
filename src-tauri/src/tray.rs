use crate::config::{Config, LOCAL_HOST_ID};
use crate::process::{self, RunningInstance};
use crate::window_actions::{show_and_enqueue, WindowAction};
use crate::AppState;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Runtime};
const MENU_OPEN_LAUNCHER: &str = "open-launcher";
const MENU_QUIT: &str = "quit";
const MENU_OPEN_PREFIX: &str = "open::";
const MENU_STOP_PREFIX: &str = "stop::";
const MENU_RESTART: &str = "restart";
static LAST_LEFT_UP_MS: AtomicU64 = AtomicU64::new(0);
static LAST_DOUBLE_CLICK_MS: AtomicU64 = AtomicU64::new(0);
type RunningItem = (String, String, String, String);
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
pub fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let menu = build_menu(app, &[])?;
    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().cloned().unwrap())
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            MENU_OPEN_LAUNCHER => crate::windows::show_or_create_main(app),
            "quick::home" => nav(app, "/"),
            "quick::install" => nav(app, "/install"),
            "quick::data" => nav(app, "/data"),
            "quick::machines" => nav(app, "/machines"),
            "open-settings" => nav(app, "/settings"),
            "start-all" => spawn_all(app, true),
            "stop-all" => spawn_all(app, false),
            "open-data-dir" | "open-log" => open_local_path(app, ev.id().as_ref() == "open-log"),
            "check-update" => crate::app_menu::request_update_check(app),
            MENU_RESTART => crate::finish_shutdown(app, 0, true),
            MENU_QUIT => app.exit(0),
            id => {
                if let Some(i) = id.strip_prefix(MENU_OPEN_PREFIX) {
                    spawn_inst(app, i, true);
                } else if let Some(i) = id.strip_prefix(MENU_STOP_PREFIX) {
                    spawn_inst(app, i, false);
                }
            }
        })
        .on_tray_icon_event(|tray, ev| match ev {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => {
                let ts = now_ms();
                LAST_LEFT_UP_MS.store(ts, Ordering::SeqCst);
                let h = tray.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    if LAST_LEFT_UP_MS.load(Ordering::SeqCst) == ts
                        && LAST_DOUBLE_CLICK_MS.load(Ordering::SeqCst) <= ts
                    {
                        crate::windows::show_or_create_main(&h);
                    }
                });
            }
            TrayIconEvent::DoubleClick { .. } => {
                LAST_DOUBLE_CLICK_MS.store(now_ms(), Ordering::SeqCst);
                let app = tray.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    if let [(id, ..)] = running_snapshot(&app).await.as_slice() {
                        if open_url_if_http(&app, id).await.is_ok() {
                            return;
                        }
                    }
                    crate::windows::show_or_create_main(&app);
                });
            }
            _ => {}
        })
        .build(app)?;
    Ok(())
}
fn nav(app: &AppHandle, path: &str) {
    show_and_enqueue(app, WindowAction::Navigate(path.into()));
}
fn open_local_path(app: &AppHandle, log: bool) {
    let base = app.try_state::<AppState>().map_or_else(
        || app.path().app_data_dir().unwrap_or_default(),
        |s| s.data_dir.clone(),
    );
    let d = if log { base.join("logs") } else { base };
    if d.as_os_str().is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(&d);
    if log {
        if let Err(e) = crate::commands::reveal_log(d.join("latest.log")) {
            crate::log_warn!("{e}");
        }
    } else {
        crate::log_info!("托盘：在文件管理器中打开数据目录 {}", d.display());
        crate::warn(open::that(&d), "打开数据目录失败");
    }
}
pub async fn rebuild_tray_menu<R: Runtime>(app: &AppHandle<R>) {
    if app.tray_by_id("main").is_none() {
        return;
    }
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        let snap = running_snapshot(&h).await;
        if let Some(tray) = h.tray_by_id("main") {
            match build_menu(&h, &snap) {
                Ok(m) => {
                    let _ = tray.set_menu(Some(m));
                }
                Err(e) => eprintln!("dsh-launcher: rebuild tray menu failed: {e}"),
            }
        }
    });
}
async fn running_snapshot<R: Runtime>(app: &AppHandle<R>) -> Vec<RunningItem> {
    let s = app.state::<AppState>();
    let (r, c) = (s.run().await, s.cfg());
    running_items(&c, &r)
}
fn host_label(c: &Config, hid: &str) -> String {
    c.host(Some(hid))
        .ok()
        .map(|h| h.display_name.trim())
        .filter(|n| !n.is_empty())
        .unwrap_or(hid)
        .into()
}
fn running_items(c: &Config, r: &HashMap<String, RunningInstance>) -> Vec<RunningItem> {
    let mut out: Vec<_> = r
        .iter()
        .filter_map(|(id, e)| {
            let inst = c.instances.iter().find(|i| i.id == *id);
            let hid = inst
                .map(|i| i.host_id.trim().to_string())
                .filter(|h| !h.is_empty())
                .or_else(|| e.remote.as_ref().map(|x| x.host_id.clone()))
                .unwrap_or_else(|| LOCAL_HOST_ID.into());
            (!c.paused_host_checks.contains(&hid)).then(|| {
                (
                    id.clone(),
                    inst.map_or_else(|| id.clone(), |i| i.name.clone()),
                    host_label(c, &hid),
                    e.profile.clone(),
                )
            })
        })
        .collect();
    out.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));
    out
}
fn failure_note(verb: &str, fails: &[(String, String)]) -> Option<String> {
    match fails {
        [] => None,
        [(l, r)] => Some(format!("{verb}实例「{l}」失败：{r}")),
        m => {
            let ls = m
                .iter()
                .map(|(l, r)| format!("· {l}：{r}"))
                .collect::<Vec<_>>()
                .join("\n");
            Some(format!("有 {} 个实例没能{verb}：\n{ls}", m.len()))
        }
    }
}
fn build_menu<R: Runtime>(app: &AppHandle<R>, running: &[RunningItem]) -> tauri::Result<Menu<R>> {
    let total = app
        .try_state::<AppState>()
        .map_or(0, |s| s.cfg().instances.len());
    let n = running.len();
    let st = if n > 0 {
        format!("运行中 {n} 个实例")
    } else if total == 0 {
        "暂无实例，可在主窗口新建".into()
    } else {
        "暂无运行中的实例".into()
    };
    let m = Menu::new(app)?;
    let add = |id: &str, t: &str, en, acc| m.append(&MenuItem::with_id(app, id, t, en, acc)?);
    let sep = || m.append(&PredefinedMenuItem::separator(app)?);
    add("status-header", &st, false, None)?;
    sep()?;
    add(MENU_OPEN_LAUNCHER, "显示主窗口", true, Some("CmdOrCtrl+O"))?;
    let quick = Submenu::with_id(app, "quick-entries", "快捷入口", true)?;
    for (id, t) in [
        ("quick::home", "实例"),
        ("quick::install", "安装"),
        ("quick::data", "数据"),
        ("quick::machines", "机器"),
    ] {
        quick.append(&MenuItem::with_id(app, id, t, true, None::<&str>)?)?;
    }
    m.append(&quick)?;
    sep()?;
    if n > 0 {
        let sub = Submenu::with_id(app, "running-profiles", format!("运行中的实例 ({n})"), true)?;
        for (id, nm, host, prof) in running {
            for (p, lb) in [(MENU_OPEN_PREFIX, "打开"), (MENU_STOP_PREFIX, "停止")] {
                let (k, t) = (format!("{p}{id}"), format!("{lb}：{nm}（{host} · {prof}）"));
                sub.append(&MenuItem::with_id(app, k, t, true, None::<&str>)?)?;
            }
        }
        m.append(&sub)?;
    } else {
        add("empty-hint", "在主窗口启动实例后可从这里直达", false, None)?;
    }
    add("start-all", "启动全部实例", total > n, None)?;
    add("stop-all", "停止全部实例", n > 0, None)?;
    sep()?;
    add("open-data-dir", "打开数据目录", true, None)?;
    add("open-log", "打开运行日志", true, None)?;
    sep()?;
    add("check-update", "检查更新…", true, Some("CmdOrCtrl+U"))?;
    add("open-settings", "打开设置…", true, None)?;
    m.append(&MenuItem::with_id(
        app,
        MENU_RESTART,
        "重启启动器",
        true,
        None::<&str>,
    )?)?;
    sep()?;
    add(MENU_QUIT, "退出启动器", true, Some("CmdOrCtrl+Q"))?;
    Ok(m)
}
fn spawn_all(app: &AppHandle, start: bool) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let note = if start {
            run_start_all(&app).await
        } else {
            let (s, mut fails) = (app.state::<AppState>(), vec![]);
            for (id, nm, host, _) in running_snapshot(&app).await {
                if let Err(e) = process::stop_instance_process(&app, &s, &id).await {
                    crate::log_warn!("托盘停止全部：实例 {id} 停止失败：{e}");
                    fails.push((format!("{nm}（{host}）"), e));
                }
            }
            failure_note("停止", &fails)
        };
        if let Some(n) = note {
            report(&app, &n);
        }
    });
}
async fn run_start_all<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    let s = app.state::<AppState>();
    let (mut tgts, mut sk) = (vec![], vec![]);
    {
        let (r, c) = (s.run().await, s.cfg());
        for i in c.instances.iter().filter(|i| !r.contains_key(&i.id)) {
            let h = i.host_id.trim();
            let hid = if h.is_empty() { LOCAL_HOST_ID } else { h };
            let lbl = format!("{}（{}）", i.name, host_label(&c, hid));
            if s.host_unreachable_reason(hid).is_some() {
                sk.push(lbl);
            } else {
                tgts.push((
                    i.id.clone(),
                    i.home_id.clone(),
                    i.default_profile.clone(),
                    i.last_profile.clone(),
                    lbl,
                ));
            }
        }
    }
    if tgts.is_empty() && sk.is_empty() {
        crate::log_info!("托盘：全部实例已在运行，无需启动");
        return None;
    }
    let (mut fails, mut pre) = (vec![], vec![]);
    for (id, hid, def, last, lbl) in tgts {
        let prof = match crate::commands::list_profiles_for(&s, &hid)
            .await
            .and_then(|ps| {
                preferred_profile(def.as_deref(), last.as_deref(), &ps)
                    .ok_or_else(|| "请先为实例设置可用的默认 Profile".into())
            }) {
            Ok(p) => p,
            Err(e) => {
                fails.push((lbl, e));
                continue;
            }
        };
        if let Some(rep) = crate::commands::startup_health_report(&s, &id, &prof) {
            let msgs = rep
                .findings
                .into_iter()
                .map(|f| {
                    let lv = match f.level {
                        crate::doctor::FindingLevel::Warn => "提示",
                        crate::doctor::FindingLevel::Error => "错误",
                    };
                    format!("{lv}：{}", f.message)
                })
                .collect::<Vec<_>>()
                .join("\n");
            pre.push(format!("{lbl}\n{msgs}"));
        }
        if let Err(e) = process::start_instance_process(app, &s, &id, &prof).await {
            crate::log_warn!("托盘启动全部：实例 {id} 启动失败: {e}");
            fails.push((lbl, e));
        }
    }
    let mut parts: Vec<String> = failure_note("启动", &fails).into_iter().collect();
    if !sk.is_empty() {
        let ls = sk
            .iter()
            .map(|l| format!("· {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!(
            "跳过 {} 个实例：它们所在的机器现在连不上，启动器不知道那边是不是已经在跑，所以没有动它们。\n{ls}",
            sk.len()
        ));
    }
    if !pre.is_empty() {
        parts.push(format!("本机实例启动预检：\n{}", pre.join("\n\n")));
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}
fn preferred_profile(def: Option<&str>, last: Option<&str>, profiles: &[String]) -> Option<String> {
    let has = |n| profiles.iter().find(|p| Some(p.as_str()) == n).cloned();
    include_str!("../../shared/profile-preference-order.txt")
        .lines()
        .find_map(|src| match src {
            "default_profile" => has(def),
            "last_profile" => has(last),
            "web" => has(Some("web")),
            "fallback" => match profiles {
                [] => Some("web".into()),
                [only] => Some(only.clone()),
                _ => None,
            },
            _ => unreachable!("unknown profile preference: {src}"),
        })
}
async fn open_url_if_http(app: &AppHandle, id: &str) -> Result<(), Option<String>> {
    match process::reachable_url_and_emit(app, &app.state::<AppState>(), id).await {
        Ok(u) if u.trim().starts_with("http://") || u.trim().starts_with("https://") => {
            crate::log_info!("托盘在系统浏览器打开实例 {id}");
            open::that(u.trim()).map_err(|e| {
                crate::log_warn!("托盘打开实例失败: {e}");
                Some(format!("打开浏览器失败：{e}"))
            })
        }
        Ok(_) => {
            crate::log_warn!("托盘打开实例拒绝非 http(s) 链接");
            Err(None)
        }
        Err(e) => {
            crate::log_warn!("托盘打开实例 {id} 失败：{e}");
            Err(Some(e))
        }
    }
}
fn spawn_inst(app: &AppHandle, iid: &str, open: bool) {
    let (app, id) = (app.clone(), iid.to_string());
    tauri::async_runtime::spawn(async move {
        if open {
            if let Err(Some(e)) = open_url_if_http(&app, &id).await {
                report(&app, &e);
            }
        } else {
            let lbl = running_snapshot(&app)
                .await
                .iter()
                .find(|x| x.0 == id)
                .map_or_else(|| id.clone(), |x| format!("{}（{}）", x.1, x.2));
            if let Err(e) =
                process::stop_instance_process(&app, &app.state::<AppState>(), &id).await
            {
                crate::log_warn!("托盘停止实例 {id} 失败：{e}");
                report(&app, &format!("停止实例「{lbl}」失败：{e}"));
            }
        }
    });
}
fn report(app: &AppHandle, msg: &str) {
    use tauri_plugin_dialog::DialogExt;
    app.dialog()
        .message(msg.to_string())
        .title("dsh-launcher")
        .show(|_| {});
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support as ts;

    #[test]
    fn tray_profile_and_failure_notes_work() {
        assert_eq!(
            preferred_profile(Some("a"), Some("b"), &["a".into(), "b".into()]).as_deref(),
            Some("a")
        );
        assert_eq!(
            preferred_profile(None, Some("b"), &["web".into(), "b".into()]).as_deref(),
            Some("b")
        );
        assert_eq!(
            preferred_profile(None, None, &["web".into(), "x".into()]).as_deref(),
            Some("web")
        );
        assert_eq!(
            preferred_profile(None, None, &["only".into()]).as_deref(),
            Some("only")
        );
        assert_eq!(preferred_profile(None, None, &[]).as_deref(), Some("web"));
        assert!(preferred_profile(None, None, &["a".into(), "b".into()]).is_none());
        assert!(failure_note("停止", &[("i1".into(), "boom".into())])
            .unwrap()
            .contains("停止实例「i1」失败：boom"));
        assert!(failure_note(
            "停止",
            &[("a".into(), "e1".into()), ("b".into(), "e2".into())]
        )
        .unwrap()
        .contains("有 2 个实例"));
        let mut cfg = Config {
            hosts: vec![crate::config::Host::local(), ts::host("h1", "lab", None)],
            instances: vec![ts::instance("i1", "h1", "v", "hm")],
            ..Default::default()
        };
        cfg.paused_host_checks.insert("h1".into());
        assert!(running_items(&cfg, &HashMap::new()).is_empty());
    }
}
