use serde::Serialize;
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
pub struct WindowActions(Mutex<VecDeque<QueuedWindowAction>>);

#[derive(Clone, Serialize)]
pub struct QueuedWindowAction {
    id: String,
    action: WindowAction,
}

impl WindowActions {
    pub fn push(&self, action: WindowAction) {
        self.0.lock().unwrap().push_back(QueuedWindowAction {
            id: uuid::Uuid::new_v4().to_string(),
            action,
        });
    }

    fn peek(&self) -> Option<QueuedWindowAction> {
        self.0.lock().unwrap().front().cloned()
    }

    fn acknowledge(&self, id: &str) {
        let mut queue = self.0.lock().unwrap();
        if queue.front().is_some_and(|queued| queued.id == id) {
            queue.pop_front();
        }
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
pub fn peek_window_action(win: tauri::WebviewWindow) -> Option<QueuedWindowAction> {
    (win.label() == "main")
        .then(|| win.state::<WindowActions>().peek())
        .flatten()
}

#[tauri::command]
pub fn acknowledge_window_action(win: tauri::WebviewWindow, id: String) {
    if win.label() == "main" {
        win.state::<WindowActions>().acknowledge(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unacknowledged_actions_remain_for_the_next_window_and_acknowledgements_are_ordered() {
        let queue = WindowActions::default();
        queue.push(WindowAction::Navigate("/settings".into()));
        queue.push(WindowAction::DeepLink(
            "dsh-launcher://launch?instance=demo".into(),
        ));
        let first = queue.peek().unwrap();
        assert!(matches!(first.action, WindowAction::Navigate(route) if route == "/settings"));
        queue.push(WindowAction::OpenHelp);
        assert_eq!(queue.peek().unwrap().id, first.id);
        queue.acknowledge(&first.id);
        let second = queue.peek().unwrap();
        assert!(matches!(second.action, WindowAction::DeepLink(_)));
        queue.acknowledge(&first.id);
        assert_eq!(queue.peek().unwrap().id, second.id);
        queue.acknowledge(&second.id);
        let last = queue.peek().unwrap();
        assert!(matches!(last.action, WindowAction::OpenHelp));
        queue.acknowledge(&last.id);
        assert!(queue.peek().is_none());
    }
}
