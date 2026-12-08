use crate::pstr;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

type Res<T> = Result<T, String>;
fn app_bundle_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .ancestors()
        .find(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        })
        .map(Path::to_path_buf)
}
#[cfg(target_os = "macos")]
fn probe_fda() -> (bool, Option<String>) {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return (false, Some("找不到当前用户的主目录".into()));
    };
    let (mut denied, mut missing, mut unexp) = (false, 0usize, None);
    for rel in [
        "Library/Application Support/com.apple.TCC/TCC.db",
        "Library/Safari/History.db",
        "Library/Messages/chat.db",
    ] {
        match std::fs::File::open(home.join(rel)) {
            Ok(_) => return (true, None),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(libc::EPERM) =>
            {
                denied = true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing += 1,
            Err(e) => unexp = Some(format!("检测完全磁盘访问失败：{e}")),
        }
    }
    match (denied, missing) {
        (true, _) => (false, None),
        (_, 3) => (false, Some("找不到可以用来判断权限的受保护文件".into())),
        _ => (false, unexp),
    }
}
#[cfg(not(target_os = "macos"))]
fn probe_fda() -> (bool, Option<String>) {
    (false, Some("仅 macOS 需要完全磁盘访问权限".into()))
}
#[tauri::command]
pub fn full_disk_access_status() -> Value {
    let (granted, error) = probe_fda();
    json!({
        "supported": cfg!(target_os = "macos"), "granted": granted,
        "app_path": app_bundle_path().map(|p| pstr(&p)), "error": error,
    })
}
static MACOS_MAJOR: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
fn macos_major_version() -> Option<u32> {
    *MACOS_MAJOR.get_or_init(|| {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|v| v.trim().split('.').next()?.parse::<u32>().ok())
    })
}
#[tauri::command]
pub fn open_full_disk_access_settings() -> Res<()> {
    let panes = [
        "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_AllFiles",
        "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles",
    ];
    let urls = if matches!(macos_major_version(), Some(m) if m < 13) {
        [panes[1], panes[0]]
    } else {
        panes
    };
    for u in urls {
        if open::that(u).is_ok() {
            crate::log_info!("打开系统设置的完全磁盘访问页面");
            return Ok(());
        }
    }
    Err("打开系统设置失败，请从「系统设置 › 隐私与安全性 › 完全磁盘访问」进入".into())
}
fn bundle_for_action() -> Res<PathBuf> {
    app_bundle_path().ok_or_else(|| {
        "当前不是从安装后的 .app 运行，没有可以拖动的应用包；请使用安装后的启动器操作".into()
    })
}
#[cfg(target_os = "macos")]
async fn on_main(
    app: tauri::AppHandle,
    se: &str,
    re: &str,
    f: impl FnOnce() -> Res<()> + Send + 'static,
) -> Res<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .map_err(|e| format!("{se}：{e}"))?;
    rx.await.map_err(|_| re.to_string())?
}
#[tauri::command]
pub async fn show_full_disk_access_drag_panel(app: tauri::AppHandle) -> Res<()> {
    let b = bundle_for_action()?;
    #[cfg(target_os = "macos")]
    {
        on_main(
            app,
            "无法打开拖动面板",
            "拖动面板没有回应",
            move || macos::show_drag_panel(&b),
        )
        .await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, b);
        Err("仅 macOS 支持完全磁盘访问权限".into())
    }
}
#[tauri::command]
pub async fn close_full_disk_access_drag_panel(app: tauri::AppHandle) -> Res<()> {
    #[cfg(target_os = "macos")]
    {
        on_main(
            app,
            "无法关闭拖动面板",
            "拖动面板没有回应",
            macos::close_drag_panel,
        )
        .await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Ok(())
    }
}
#[tauri::command]
pub async fn reveal_app_bundle(app: tauri::AppHandle) -> Res<()> {
    let b = bundle_for_action()?;
    #[cfg(target_os = "macos")]
    {
        on_main(
            app,
            "无法在访达中显示",
            "访达没有回应",
            move || macos::reveal(&b),
        )
        .await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, b);
        Err("仅 macOS 支持完全磁盘访问权限".into())
    }
}
#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSBackingStoreType, NSColor, NSDragOperation, NSDraggingContext,
        NSDraggingItem, NSDraggingSession, NSDraggingSource, NSFloatingWindowLevel, NSFont,
        NSImage, NSImageScaling, NSImageView, NSPasteboardWriting, NSScreen, NSTextField, NSView,
        NSWindow, NSWindowStyleMask, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSURL};
    use std::cell::RefCell;
    thread_local! {
        static PANEL: RefCell<Option<Retained<NSWindow>>> = const { RefCell::new(None) };
        static DRAG_URL: RefCell<Option<Retained<NSURL>>> = const { RefCell::new(None) };
    }
    define_class!(
        #[unsafe(super(NSImageView))]
        #[thread_kind = MainThreadOnly]
        #[name = "DSHFullDiskAccessDragIcon"]
        struct DragIcon;
        unsafe impl NSObjectProtocol for DragIcon {}
        impl DragIcon {
            #[unsafe(method(acceptsFirstMouse:))]
            fn accepts_first_mouse(&self, _e: Option<&objc2_app_kit::NSEvent>) -> bool { true }
            #[unsafe(method(mouseDown:))]
            fn mouse_down(&self, _e: &objc2_app_kit::NSEvent) {}
            #[unsafe(method(mouseDragged:))]
            fn mouse_dragged(&self, event: &objc2_app_kit::NSEvent) {
                let (Some(url), Some(img)) = (DRAG_URL.with(|s| s.borrow().clone()), self.image()) else { return };
                let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), ProtocolObject::<dyn NSPasteboardWriting>::from_ref(&*url));
                let contents = unsafe { &*(&*img as *const NSImage as *const AnyObject) };
                unsafe { item.setDraggingFrame_contents(self.bounds(), Some(contents)); }
                let items = NSArray::from_retained_slice(&[item]);
                self.beginDraggingSessionWithItems_event_source(&items, event, ProtocolObject::<dyn NSDraggingSource>::from_ref(self));
            }
        }
        unsafe impl NSDraggingSource for DragIcon {
            #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
            fn operation_mask(&self, _s: &NSDraggingSession, _c: NSDraggingContext) -> NSDragOperation { NSDragOperation::Copy }
        }
    );
    fn mk_rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }
    #[allow(deprecated)]
    pub fn show_drag_panel(bundle: &Path) -> Res<()> {
        let m = MainThreadMarker::new().ok_or("拖动面板只能在主线程打开")?;
        NSApplication::sharedApplication(m).activateIgnoringOtherApps(true);
        if PANEL.with(|s| {
            s.borrow().as_ref().is_some_and(|w| {
                w.makeKeyAndOrderFront(None);
                true
            })
        }) {
            return Ok(());
        }
        let nsp = NSString::from_str(&pstr(bundle));
        DRAG_URL.with(|s| *s.borrow_mut() = Some(NSURL::fileURLWithPath(&nsp)));
        let r = mk_rect(0.0, 0.0, 360.0, 118.0);
        let mask = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
        let win = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                m.alloc::<NSWindow>(),
                r,
                mask,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        win.setTitle(&NSString::from_str("完全磁盘访问权限"));
        unsafe {
            win.setReleasedWhenClosed(false);
        }
        win.setLevel(NSFloatingWindowLevel);
        let bv = NSView::initWithFrame(m.alloc::<NSView>(), r);
        let iv: Retained<DragIcon> = unsafe {
            msg_send![m.alloc::<DragIcon>(), initWithFrame: mk_rect(18.0, 27.0, 64.0, 64.0)]
        };
        iv.setImage(Some(&NSWorkspace::sharedWorkspace().iconForFile(&nsp)));
        iv.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        bv.addSubview(&iv);
        for (t, f, c, r) in [
            (
                "把图标拖到列表里",
                NSFont::boldSystemFontOfSize(13.0),
                NSColor::labelColor(),
                mk_rect(98.0, 66.0, 240.0, 20.0),
            ),
            (
                "系统设置 › 隐私与安全性 › 完全磁盘访问",
                NSFont::systemFontOfSize(12.0),
                NSColor::secondaryLabelColor(),
                mk_rect(98.0, 23.0, 240.0, 38.0),
            ),
        ] {
            let l = NSTextField::wrappingLabelWithString(&NSString::from_str(t), m);
            l.setFrame(r);
            l.setFont(Some(&f));
            l.setTextColor(Some(&c));
            bv.addSubview(&l);
        }
        win.setContentView(Some(&bv));
        if let Some(scr) = NSScreen::mainScreen(m) {
            let (v, f) = (scr.visibleFrame(), win.frame());
            win.setFrameOrigin(NSPoint::new(
                v.origin.x + v.size.width - f.size.width - 24.0,
                v.origin.y + v.size.height - f.size.height - 24.0,
            ));
        }
        win.makeKeyAndOrderFront(None);
        PANEL.with(|s| *s.borrow_mut() = Some(win));
        crate::log_info!("已打开完全磁盘访问拖动面板");
        Ok(())
    }
    pub fn close_drag_panel() -> Res<()> {
        MainThreadMarker::new().ok_or("拖动面板只能在主线程关闭")?;
        DRAG_URL.with(|s| *s.borrow_mut() = None);
        if let Some(w) = PANEL.with(|s| s.borrow_mut().take()) {
            w.close();
            crate::log_info!("已关闭完全磁盘访问拖动面板");
        }
        Ok(())
    }
    pub fn reveal(bundle: &Path) -> Res<()> {
        MainThreadMarker::new().ok_or("访达只能在主线程打开")?;
        let urls = NSArray::from_retained_slice(&[NSURL::fileURLWithPath(&NSString::from_str(
            &pstr(bundle),
        ))]);
        NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&urls);
        Ok(())
    }
}
