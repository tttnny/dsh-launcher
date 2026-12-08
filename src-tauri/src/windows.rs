use crate::{ser, AppState};
use tauri::{AppHandle, Manager, WebviewUrl, WindowEvent};

pub fn attach_close_behavior(app: &AppHandle, win: &tauri::WebviewWindow) {
    let (h, w) = (app.clone(), win.clone());
    win.on_window_event(move |ev| {
        if let WindowEvent::CloseRequested { api, .. } = ev {
            if h.state::<AppState>().cfg().settings.minimize_to_tray {
                api.prevent_close();
                let _ = w.hide();
            }
        }
    });
}
fn create_main(app: &AppHandle, vis: bool) -> Result<(), String> {
    let w = tauri::WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("DSH Launcher")
        .inner_size(1080.0, 760.0)
        .min_inner_size(900.0, 620.0)
        .center()
        .visible(vis)
        .decorations(true)
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .traffic_light_position(tauri::LogicalPosition::new(20.0, 28.0))
        .build()
        .map_err(ser)?;
    attach_close_behavior(app, &w);
    Ok(())
}
pub fn show_or_create_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = (w.show(), w.unminimize(), w.set_focus());
    } else if let Err(e) = create_main(app, true) {
        crate::log_warn!("重建主窗口失败: {e}");
    }
}
pub fn ensure_main_hidden_if_created(app: &AppHandle) {
    if app.get_webview_window("main").is_none() {
        if let Err(e) = create_main(app, false) {
            crate::log_warn!("为深链接重建主窗口失败: {e}");
        }
    }
}
