use serde::Serialize;
use std::{collections::VecDeque, sync::Mutex};
use tauri::{AppHandle, Emitter, Manager};

#[derive(Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum WindowAction {
    Navigate(String),
    OpenHelp,
    CheckUpdate,
    DeepLink(String),
    Health(crate::doctor::DoctorReport),
    LocalInstancePort {
        instance_id: String,
        message: String,
    },
}

#[derive(Default)]
pub struct WindowActions(Mutex<VecDeque<WindowAction>>);

impl WindowActions {
    pub fn push(&self, action: WindowAction) {
        self.0.lock().unwrap().push_back(action);
    }

    fn take(&self) -> Option<WindowAction> {
        self.0.lock().unwrap().pop_front()
    }
}

pub fn notify<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.emit_to("main", "window-actions-ready", ());
    }
}

pub fn enqueue<R: tauri::Runtime>(app: &AppHandle<R>, action: WindowAction) {
    app.state::<WindowActions>().push(action);
    notify(app);
}

pub fn show_and_enqueue(app: &AppHandle, action: WindowAction) {
    app.state::<WindowActions>().push(action);
    crate::windows::show_or_create_main(app);
    notify(app);
}

#[tauri::command]
pub fn take_window_action(win: tauri::WebviewWindow) -> Option<WindowAction> {
    (win.label() == "main")
        .then(|| win.state::<WindowActions>().take())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_queued_before_listening_are_consumed_in_order_and_only_once() {
        let queue = WindowActions::default();
        queue.push(WindowAction::Navigate("/settings".into()));
        queue.push(WindowAction::DeepLink(
            "dsh-launcher://launch?instance=demo".into(),
        ));
        assert!(
            matches!(queue.take(), Some(WindowAction::Navigate(route)) if route == "/settings")
        );
        queue.push(WindowAction::OpenHelp);
        assert!(matches!(queue.take(), Some(WindowAction::DeepLink(_))));
        assert!(matches!(queue.take(), Some(WindowAction::OpenHelp)));
        assert!(queue.take().is_none());
    }
}
