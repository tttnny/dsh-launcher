use crate::window_actions::{show_and_enqueue, WindowAction};
use tauri::menu::{
    AboutMetadataBuilder, Menu, MenuItem, PredefinedMenuItem as Pre, Submenu, HELP_SUBMENU_ID,
    WINDOW_SUBMENU_ID,
};
use tauri::AppHandle;

pub fn build_app_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let mi = |id, t, a| MenuItem::with_id(app, id, t, true, a);
    let sep = || Pre::separator(app);
    let meta = AboutMetadataBuilder::new()
        .name(Some("DSH Launcher"))
        .version(Some(env!("CARGO_PKG_VERSION")))
        .copyright(Some("DSH Launcher"))
        .build();
    let app_sub = Submenu::with_items(
        app,
        "DSH Launcher",
        true,
        &[
            &Pre::about(app, Some("关于 DSH Launcher"), Some(meta))?,
            &sep()?,
            &mi("appmenu-preferences", "偏好设置…", Some("CmdOrCtrl+,"))?,
            &sep()?,
            &Pre::services(app, Some("服务"))?,
            &sep()?,
            &Pre::hide(app, Some("隐藏 DSH Launcher"))?,
            &Pre::hide_others(app, Some("隐藏其他"))?,
            &Pre::show_all(app, Some("显示全部"))?,
            &sep()?,
            &mi("appmenu-quit", "退出 DSH Launcher", Some("CmdOrCtrl+Q"))?,
        ],
    )?;
    let edit_sub = Submenu::with_items(
        app,
        "编辑",
        true,
        &[
            &Pre::undo(app, Some("撤销"))?,
            &Pre::redo(app, Some("重做"))?,
            &sep()?,
            &Pre::cut(app, Some("剪切"))?,
            &Pre::copy(app, Some("复制"))?,
            &Pre::paste(app, Some("粘贴"))?,
            &Pre::select_all(app, Some("全选"))?,
        ],
    )?;
    let view_sub = Submenu::with_items(
        app,
        "显示",
        true,
        &[
            &mi("appmenu-view-home", "实例", Some("CmdOrCtrl+1"))?,
            &mi("appmenu-view-install", "安装", Some("CmdOrCtrl+2"))?,
            &mi("appmenu-view-data", "数据", Some("CmdOrCtrl+3"))?,
            &mi("appmenu-view-machines", "机器", Some("CmdOrCtrl+4"))?,
            &sep()?,
            &mi("appmenu-view-settings", "设置", None)?,
        ],
    )?;
    let win_sub = Submenu::with_id_and_items(
        app,
        WINDOW_SUBMENU_ID,
        "窗口",
        true,
        &[
            &mi("appmenu-show-main", "显示主窗口", Some("CmdOrCtrl+0"))?,
            &sep()?,
            &Pre::minimize(app, Some("最小化"))?,
            &Pre::maximize(app, Some("缩放"))?,
            &Pre::fullscreen(app, Some("进入全屏幕"))?,
            &sep()?,
            &Pre::bring_all_to_front(app, Some("前置全部窗口"))?,
            &sep()?,
            &Pre::close_window(app, Some("关闭窗口"))?,
        ],
    )?;
    let help_sub = Submenu::with_id_and_items(
        app,
        HELP_SUBMENU_ID,
        "帮助",
        true,
        &[
            &mi("appmenu-check-update", "检查更新", None)?,
            &mi("appmenu-open-help", "使用文档", None)?,
        ],
    )?;
    Menu::with_items(app, &[&app_sub, &edit_sub, &view_sub, &win_sub, &help_sub])
}
pub(crate) fn request_update_check(app: &AppHandle) {
    show_and_enqueue(app, WindowAction::CheckUpdate);
}
pub fn handle_menu_event(app: &AppHandle, ev: tauri::menu::MenuEvent) {
    let nav = |r: &str| show_and_enqueue(app, WindowAction::Navigate(r.into()));
    match ev.id().as_ref() {
        "appmenu-show-main" => crate::windows::show_or_create_main(app),
        "appmenu-view-home" => nav("/"),
        "appmenu-view-install" => nav("/install"),
        "appmenu-view-data" => nav("/data"),
        "appmenu-view-machines" => nav("/machines"),
        "appmenu-view-settings" | "appmenu-preferences" => nav("/settings"),
        "appmenu-check-update" => request_update_check(app),
        "appmenu-open-help" => show_and_enqueue(app, WindowAction::OpenHelp),
        "appmenu-quit" => app.exit(0),
        _ => {}
    }
}
