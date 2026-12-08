use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::VecDeque, sync::Mutex};
use tauri::{AppHandle, Emitter, Manager};

#[derive(Clone, Serialize)]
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
pub struct WindowActions(Mutex<VecDeque<(String, WindowAction)>>);
impl WindowActions {
    pub fn push(&self, action: WindowAction) {
        self.0
            .lock()
            .unwrap()
            .push_back((uuid::Uuid::new_v4().to_string(), action));
    }
}
pub fn notify<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.emit_to("main", "window-actions-ready", ());
    }
}
pub fn enqueue<R: tauri::Runtime>(app: &AppHandle<R>, a: WindowAction) {
    app.state::<WindowActions>().push(a);
    notify(app);
}
pub fn show_and_enqueue(app: &AppHandle, a: WindowAction) {
    app.state::<WindowActions>().push(a);
    crate::windows::show_or_create_main(app);
    notify(app);
}
#[tauri::command]
pub fn peek_window_action(win: tauri::WebviewWindow) -> Option<Value> {
    (win.label() == "main")
        .then(|| {
            win.state::<WindowActions>()
                .0
                .lock()
                .unwrap()
                .front()
                .map(|(id, action)| json!({"id": id, "action": action}))
        })
        .flatten()
}
#[tauri::command]
pub fn acknowledge_window_action(win: tauri::WebviewWindow, id: String) {
    if win.label() == "main" {
        let s = win.state::<WindowActions>();
        let mut q = s.0.lock().unwrap();
        if q.front().is_some_and(|x| x.0 == id) {
            q.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered_queue_acknowledgements_work() {
        let q = WindowActions::default();
        q.push(WindowAction::Navigate("/settings".into()));
        q.push(WindowAction::OpenHelp);
        let first = q.0.lock().unwrap().front().cloned().unwrap();
        assert!(matches!(first.1, WindowAction::Navigate(r) if r == "/settings"));
        let mut g = q.0.lock().unwrap();
        if g.front().is_some_and(|x| x.0 == first.0) {
            g.pop_front();
        }
        assert!(matches!(g.front().unwrap().1, WindowAction::OpenHelp));
    }
}
