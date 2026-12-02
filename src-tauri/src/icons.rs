use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config::Host;
use crate::AppState;
use tauri::State;
use tokio::io::AsyncReadExt;

const ICON_MAX_BYTES: usize = 16 * 1024 * 1024;
const ICON_TOO_LARGE: &str = "图标文件过大（超过 16 MiB）";
const ICON_SIZE: u32 = 256;

pub(crate) fn is_file_icon(icon: &str) -> bool {
    icon == "local"
        || icon
            .strip_prefix("local:")
            .is_some_and(|revision| uuid::Uuid::parse_str(revision).is_ok())
}

pub(crate) fn local_icon_path(home: &Path, instance_id: &str, icon: &str) -> Option<PathBuf> {
    let filename = if icon == "local" {
        format!("{instance_id}.png")
    } else {
        let revision = uuid::Uuid::parse_str(icon.strip_prefix("local:")?).ok()?;
        format!("{instance_id}-{}.png", revision.simple())
    };
    Some(home.join("icons").join(filename))
}

fn new_file_icon() -> String {
    format!("local:{}", uuid::Uuid::new_v4().simple())
}

pub(crate) async fn copy_icon_to_home(
    state: &AppState,
    host: &Host,
    source: &Path,
    new_home: &Path,
    instance_id: &str,
) -> Result<(String, PathBuf), String> {
    let marker = new_file_icon();
    let dest = local_icon_path(new_home, instance_id, &marker).expect("valid icon revision");
    if host.builtin {
        let bytes = read_local_icon(source).await?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建图标目录失败: {e}"))?;
        }
        let mut file =
            std::fs::File::create_new(&dest).map_err(|e| format!("创建图标副本失败: {e}"))?;
        if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&dest);
            return Err(format!("写入图标副本失败: {err}"));
        }
    } else {
        let remote = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
        crate::remote::copy_icon_file(
            &*state.host_transport,
            &remote,
            &source.to_string_lossy(),
            &dest.to_string_lossy(),
        )
        .await
        .map_err(|e| format!("在「{}」复制图标失败：{e}", host.display_name))?;
    }
    Ok((marker, dest))
}

pub(crate) fn crop_square_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("解析图像失败: {e}"))?;
    let (w, h) = (img.width(), img.height());
    let side = w.min(h);
    let cropped = img.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    let resized = if side > ICON_SIZE {
        cropped.resize_exact(ICON_SIZE, ICON_SIZE, image::imageops::FilterType::Lanczos3)
    } else {
        cropped
    };
    let mut out = std::io::Cursor::new(Vec::new());
    resized
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| format!("编码 PNG 失败: {e}"))?;
    Ok(out.into_inner())
}

async fn fetch_icon(url: &str) -> Result<Vec<u8>, String> {
    let client = crate::proxy::apply(reqwest::Client::builder())
        .timeout(std::time::Duration::from_secs(60))
        .user_agent("dsh-launcher")
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("下载图标失败 {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("下载图标失败 {url}: HTTP {}", resp.status()));
    }
    crate::bounded_http::read_body(resp, ICON_MAX_BYTES, ICON_TOO_LARGE).await
}

async fn read_local_icon(path: &Path) -> Result<Vec<u8>, String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("读取图标文件失败 {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(ICON_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("读取图标文件失败 {}: {e}", path.display()))?;
    if bytes.len() > ICON_MAX_BYTES {
        return Err(ICON_TOO_LARGE.into());
    }
    Ok(bytes)
}

fn ensure_decodable(bytes: &[u8]) -> Result<(), String> {
    image::load_from_memory(bytes)
        .map(|_| ())
        .map_err(|e| format!("不是有效的图像文件: {e}"))
}

fn instance_scope(
    state: &AppState,
    instance_id: &str,
) -> Result<(Host, PathBuf, Option<String>), String> {
    let cfg = state.config.lock().unwrap();
    let inst = cfg
        .instances
        .iter()
        .find(|i| i.id == instance_id)
        .ok_or_else(|| "实例不存在".to_string())?;
    let home = cfg
        .homes
        .iter()
        .find(|h| h.id == inst.home_id && h.host_id == inst.host_id)
        .ok_or_else(|| "DSH_HOME 不存在".to_string())?;
    let host = crate::config::resolve_host(&cfg, Some(&home.host_id))?.clone();
    Ok((host, home.path.clone(), inst.icon.clone()))
}

fn png_data_url(bytes: &[u8]) -> String {
    format!(
        "data:image/png;base64,{}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
    )
}

static REMOTE_ICON_CACHE: std::sync::Mutex<Vec<CachedIcon>> = std::sync::Mutex::new(Vec::new());

struct CachedIcon {
    instance_id: String,
    icon: String,
    data: Option<String>,
}

fn cached_icon(instance_id: &str, icon: &str) -> Option<Option<String>> {
    REMOTE_ICON_CACHE
        .lock()
        .unwrap()
        .iter()
        .find(|entry| entry.instance_id == instance_id && entry.icon == icon)
        .map(|entry| entry.data.clone())
}

fn remember_icon(instance_id: &str, icon: &str, data: Option<String>) {
    let mut cache = REMOTE_ICON_CACHE.lock().unwrap();
    cache.retain(|entry| entry.instance_id != instance_id);
    cache.push(CachedIcon {
        instance_id: instance_id.to_string(),
        icon: icon.to_string(),
        data,
    });
}

pub(crate) fn forget_icon(instance_id: &str) {
    REMOTE_ICON_CACHE
        .lock()
        .unwrap()
        .retain(|entry| entry.instance_id != instance_id);
}

#[tauri::command]
pub async fn set_instance_icon(
    state: State<'_, AppState>,
    instance_id: String,
    source: String,
) -> Result<(), String> {
    set_instance_icon_for(&state, &instance_id, &source).await
}

pub(crate) async fn set_instance_icon_for(
    state: &AppState,
    instance_id: &str,
    source: &str,
) -> Result<(), String> {
    let source = source.trim().to_string();
    if source.is_empty() {
        return Err("图标来源不能为空".to_string());
    }
    let _lifecycle = crate::process::lock_lifecycle(state).await?;
    let (host, home, previous) = instance_scope(state, instance_id)?;

    let icon = if source.starts_with("https://") || source.starts_with("http://") {
        ensure_decodable(&fetch_icon(&source).await?)?;
        source
    } else {
        let src = PathBuf::from(&source);
        let bytes = read_local_icon(&src).await?;
        let png = crop_square_png(&bytes)?;
        let icon = new_file_icon();
        let dest = local_icon_path(&home, instance_id, &icon).expect("valid icon revision");
        if let Err(err) = write_icon_file(state, &host, &dest, png).await {
            remove_icon_file(state, &host, &dest).await;
            return Err(err);
        }
        icon
    };

    if let Err(err) = save_icon(state, instance_id, Some(icon.clone())) {
        if let Some(path) = local_icon_path(&home, instance_id, &icon) {
            remove_icon_file(state, &host, &path).await;
        }
        return Err(err);
    }
    forget_icon(instance_id);
    if let Some(path) = previous
        .as_deref()
        .and_then(|icon| local_icon_path(&home, instance_id, icon))
    {
        remove_icon_file(state, &host, &path).await;
    }
    Ok(())
}

async fn write_icon_file(
    state: &AppState,
    host: &Host,
    dest: &Path,
    png: Vec<u8>,
) -> Result<(), String> {
    if host.builtin {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建图标目录失败: {e}"))?;
        }
        return std::fs::write(dest, png).map_err(|e| format!("写入图标失败: {e}"));
    }
    let remote = crate::ssh::RemoteHost::of(host, &state.data_dir).map_err(|e| e.message)?;
    state
        .host_transport
        .write_file(&remote, &dest.to_string_lossy(), png)
        .await
        .map_err(|e| format!("把图标上传到「{}」失败：{e}", host.display_name))
}

fn save_icon(state: &AppState, instance_id: &str, icon: Option<String>) -> Result<(), String> {
    crate::commands::commit_config(state, |cfg| {
        let inst = cfg
            .instances
            .iter_mut()
            .find(|i| i.id == instance_id)
            .ok_or_else(|| "实例不存在".to_string())?;
        inst.icon = icon;
        Ok(())
    })
}

#[tauri::command]
pub async fn clear_instance_icon(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<(), String> {
    clear_instance_icon_for(&state, &instance_id).await
}

pub(crate) async fn clear_instance_icon_for(
    state: &AppState,
    instance_id: &str,
) -> Result<(), String> {
    let _lifecycle = crate::process::lock_lifecycle(state).await?;
    let (host, home, previous) = instance_scope(state, instance_id)?;
    save_icon(state, instance_id, None)?;
    forget_icon(instance_id);
    if let Some(path) = previous
        .as_deref()
        .and_then(|icon| local_icon_path(&home, instance_id, icon))
    {
        remove_icon_file(state, &host, &path).await;
    }
    Ok(())
}

pub(crate) async fn remove_icon_file(state: &AppState, host: &Host, dest: &Path) {
    if host.builtin {
        let _ = std::fs::remove_file(dest);
    } else if let Ok(remote) = crate::ssh::RemoteHost::of(host, &state.data_dir) {
        let _ =
            crate::remote::remove_file(&*state.host_transport, &remote, &dest.to_string_lossy())
                .await;
    }
}

#[tauri::command]
pub async fn read_instance_icon(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<Option<String>, String> {
    read_instance_icon_for(&state, &instance_id).await
}

pub(crate) async fn read_instance_icon_for(
    state: &AppState,
    instance_id: &str,
) -> Result<Option<String>, String> {
    let (host, home, icon) = instance_scope(state, instance_id)?;
    let Some(icon) = icon else {
        return Ok(None);
    };
    let Some(dest) = local_icon_path(&home, instance_id, &icon) else {
        return Ok(Some(icon));
    };
    if host.builtin {
        let bytes = read_local_icon(&dest).await?;
        return Ok(Some(png_data_url(&bytes)));
    }
    if let Some(cached) = cached_icon(instance_id, &icon) {
        return Ok(cached);
    }
    let remote = crate::ssh::RemoteHost::of(&host, &state.data_dir).map_err(|e| e.message)?;
    let bytes = state
        .host_transport
        .read_file(&remote, &dest.to_string_lossy())
        .await
        .map_err(|e| format!("读取「{}」上的图标失败：{e}", host.display_name))?;
    let data = Some(png_data_url(&bytes));
    remember_icon(instance_id, &icon, data.clone());
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect_png() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(4, 2, image::Rgb([255, 0, 0]));
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn crop_square_centers_wide_images() {
        let png = crop_square_png(&rect_png()).unwrap();
        let img = image::load_from_memory(&png).unwrap();
        assert_eq!(img.width(), img.height());
        assert_eq!(img.width(), 2);
    }

    struct ScratchDir(std::path::PathBuf);
    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let dir = crate::test_scratch_path(tag);
            std::fs::create_dir_all(&dir).unwrap();
            ScratchDir(dir)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn remote_host() -> Host {
        Host {
            id: "host-lab".into(),
            display_name: "服务器".into(),
            ssh_target: "zjq_aliyun".into(),
            registry: None,
            extra_env: Default::default(),
            data_dir: Some(std::path::PathBuf::from(
                "/home/demo/.local/share/dsh-launcher",
            )),
            builtin: false,
            toolchain: Default::default(),
            toolchain_overrides: Default::default(),
        }
    }

    fn state_with(
        data: &ScratchDir,
        transport: std::sync::Arc<dyn crate::ssh::HostTransport>,
        host: Host,
        home_path: std::path::PathBuf,
        instance_id: &str,
    ) -> AppState {
        AppState {
            config_path: data.path().join("config.json"),
            data_dir: data.path().to_path_buf(),
            config: std::sync::Mutex::new(crate::config::Config {
                hosts: vec![Host::local(), host.clone()],
                homes: vec![crate::config::DshHome {
                    id: "h1".into(),
                    name: "默认".into(),
                    path: home_path,
                    host_id: host.id.clone(),
                }],
                instances: vec![crate::config::DshInstance {
                    id: instance_id.into(),
                    name: "实例".into(),
                    version_id: "v1".into(),
                    home_id: "h1".into(),
                    host_id: host.id.clone(),
                    env_overrides: Default::default(),
                    default_profile: None,
                    last_profile: None,
                    icon: None,
                    port: None,
                }],
                ..Default::default()
            }),
            running: tokio::sync::Mutex::new(Default::default()),
            lifecycle: Default::default(),
            tasks: tokio::sync::Mutex::new(Default::default()),
            host_transport: transport,
            host_statuses: std::sync::Mutex::new(Default::default()),
            remote_scan: std::sync::Mutex::new(Default::default()),
            forwards: Default::default(),
        }
    }

    #[test]
    fn a_remote_instances_icon_is_uploaded_to_that_machine() {
        use crate::remote::testing::{FakeAnswer, FakeCall, FakeTransport};

        let data = ScratchDir::new("icon-remote-upload");
        let fake = FakeTransport::new().answering(FakeAnswer::Done);
        let state = state_with(
            &data,
            fake.clone(),
            remote_host(),
            std::path::PathBuf::from("/home/demo/.dsh"),
            "i-icon-upload",
        );
        let src = data.path().join("picked.png");
        std::fs::write(&src, rect_png()).unwrap();

        block_on(set_instance_icon_for(
            &state,
            "i-icon-upload",
            &src.to_string_lossy(),
        ))
        .unwrap();

        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        let icon = state.config.lock().unwrap().instances[0]
            .icon
            .clone()
            .unwrap();
        let path = local_icon_path(Path::new("/home/demo/.dsh"), "i-icon-upload", &icon).unwrap();
        match &calls[0] {
            FakeCall::WriteFile(written_path, bytes) => {
                assert_eq!(Path::new(written_path), path);
                let written = image::load_from_memory(bytes).unwrap();
                assert_eq!(written.width(), written.height(), "上传的是裁成方形的 PNG");
            }
            other => panic!("图标要走写文件那次调用：{other:?}"),
        }
    }

    #[test]
    fn a_remote_icons_bytes_are_read_once_and_then_cached() {
        use crate::remote::testing::{FakeAnswer, FakeCall, FakeTransport};

        let data = ScratchDir::new("icon-remote-cache");
        let png = crop_square_png(&rect_png()).unwrap();
        let fake = FakeTransport::new()
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::Bytes(png.clone()))
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::stdout(crate::remote::testing::marked(
                r#"{"ok":true}"#,
            )))
            .answering(FakeAnswer::Bytes(png));
        let state = state_with(
            &data,
            fake.clone(),
            remote_host(),
            std::path::PathBuf::from("/home/demo/.dsh"),
            "i-icon-cache",
        );
        let src = data.path().join("picked.png");
        std::fs::write(&src, rect_png()).unwrap();
        block_on(set_instance_icon_for(
            &state,
            "i-icon-cache",
            &src.to_string_lossy(),
        ))
        .unwrap();

        let first = block_on(read_instance_icon_for(&state, "i-icon-cache")).unwrap();
        let second = block_on(read_instance_icon_for(&state, "i-icon-cache")).unwrap();

        assert_eq!(first, second, "同一个图标两次渲染是同一个答案");
        assert!(
            first
                .as_deref()
                .unwrap_or("")
                .starts_with("data:image/png;base64,"),
            "页面拿到的是图本身：{first:?}"
        );
        let reads = |fake: &FakeTransport| {
            fake.calls()
                .iter()
                .filter(|call| matches!(call, FakeCall::ReadFile(_)))
                .count()
        };
        assert_eq!(reads(&fake), 1, "两次渲染只问那台机器一次");

        block_on(set_instance_icon_for(
            &state,
            "i-icon-cache",
            &src.to_string_lossy(),
        ))
        .unwrap();
        block_on(read_instance_icon_for(&state, "i-icon-cache")).unwrap();
        assert_eq!(reads(&fake), 2, "换了图标就要重新读");
    }

    #[test]
    fn a_local_instances_icon_is_still_the_file_in_its_own_home() {
        use crate::remote::testing::FakeTransport;

        let data = ScratchDir::new("icon-local");
        let fake = FakeTransport::new();
        let home = data.path().join("home");
        let state = state_with(
            &data,
            fake.clone(),
            Host::local(),
            home.clone(),
            "i-icon-local",
        );
        let src = data.path().join("picked.png");
        std::fs::write(&src, rect_png()).unwrap();

        block_on(set_instance_icon_for(
            &state,
            "i-icon-local",
            &src.to_string_lossy(),
        ))
        .unwrap();

        let icon = state.config.lock().unwrap().instances[0]
            .icon
            .clone()
            .unwrap();
        assert!(local_icon_path(&home, "i-icon-local", &icon)
            .unwrap()
            .is_file());
        let read = block_on(read_instance_icon_for(&state, "i-icon-local"))
            .unwrap()
            .unwrap();
        assert!(read.starts_with("data:image/png;base64,"));
        assert!(
            fake.calls().is_empty(),
            "本机的图标不过 ssh：{:?}",
            fake.calls()
        );
    }

    #[test]
    fn an_oversized_selection_is_rejected_without_changing_the_icon() {
        use crate::remote::testing::FakeTransport;

        let data = ScratchDir::new("oversized-icon");
        let home = data.path().join("home");
        let state = state_with(
            &data,
            FakeTransport::new(),
            Host::local(),
            home.clone(),
            "demo",
        );
        let source = data.path().join("picked.png");
        std::fs::File::create(&source)
            .unwrap()
            .set_len(ICON_MAX_BYTES as u64 + 1)
            .unwrap();

        let result = block_on(set_instance_icon_for(
            &state,
            "demo",
            source.to_str().unwrap(),
        ));
        assert_eq!(result.unwrap_err(), ICON_TOO_LARGE);
        assert!(state.config.lock().unwrap().instances[0].icon.is_none());
        assert!(!home.join("icons").exists());
    }

    #[test]
    fn a_failed_icon_save_keeps_the_previous_image_and_discards_the_new_file() {
        let data = ScratchDir::new("icon-rollback");
        let home = data.path().join("home");
        let state = state_with(
            &data,
            crate::remote::testing::idle(),
            Host::local(),
            home.clone(),
            "demo",
        );
        let old = local_icon_path(&home, "demo", "local").unwrap();
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, rect_png()).unwrap();
        save_icon(&state, "demo", Some("local".into())).unwrap();
        let before = block_on(read_instance_icon_for(&state, "demo")).unwrap();
        let source = data.path().join("picked.png");
        std::fs::write(&source, rect_png()).unwrap();
        std::fs::create_dir(state.config_path.with_extension("json.tmp")).unwrap();

        assert!(block_on(set_instance_icon_for(
            &state,
            "demo",
            source.to_str().unwrap()
        ))
        .is_err());
        assert_eq!(
            state.config.lock().unwrap().instances[0].icon.as_deref(),
            Some("local")
        );
        assert_eq!(
            block_on(read_instance_icon_for(&state, "demo")).unwrap(),
            before
        );
        assert_eq!(std::fs::read_dir(old.parent().unwrap()).unwrap().count(), 1);
    }
}
