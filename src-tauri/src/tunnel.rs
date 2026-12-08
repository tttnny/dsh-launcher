use crate::ssh::{ForwardError, PortForward, RemoteHost, FORWARD_BIND_HOST};
use crate::AppState;
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;
use tokio::sync::Mutex;

const LOWEST_BORROWABLE_PORT: u16 = 1024;
const MAX_FORWARD_ATTEMPTS: usize = 3;
type FwdKey = (String, String, u16);
type OpenFwd = (RemoteHost, PortForward, bool);
#[derive(Default)]
pub struct Forwards {
    open: Mutex<HashMap<FwdKey, OpenFwd>>,
    #[cfg(test)]
    bind_probe: Option<fn(u16) -> io::Result<()>>,
}
impl Forwards {
    fn probe_bind(&self, port: u16) -> io::Result<()> {
        #[cfg(test)]
        if let Some(probe) = self.bind_probe {
            return probe(port);
        }
        TcpListener::bind((FORWARD_BIND_HOST, port)).map(drop)
    }
}
pub(crate) async fn reachable_url(
    s: &AppState,
    h: &RemoteHost,
    rurl: &str,
) -> Result<String, String> {
    let (rh, rp) = target_of(rurl)?;
    let key = (h.id.clone(), rh.clone(), rp);
    let mut open = s.forwards.open.lock().await;
    if let Some((_, f, _)) = open.get(&key) {
        if port_answers(f.local_port) {
            return local_url(rurl, f.local_port);
        }
        open.remove(&key);
    }
    let fail = |d: &str| tunnel_failure(&h.target, rurl, d);
    let lp = match rp {
        p if p < LOWEST_BORROWABLE_PORT => free_port(&[]),
        p => match s.forwards.probe_bind(p) {
            Ok(()) => Ok(p),
            Err(e) if e.kind() == ErrorKind::AddrInUse => free_port(&[]),
            Err(e) => Err(format!(
                "无法确认本机端口 {FORWARD_BIND_HOST}:{p} 的状态：{e}"
            )),
        },
    }
    .map_err(|d| fail(&d))?;
    let mut fwd = PortForward {
        local_port: lp,
        remote_host: rh,
        remote_port: rp,
    };
    let mut tried = Vec::with_capacity(MAX_FORWARD_ATTEMPTS);
    loop {
        let port = fwd.local_port;
        let url = local_url(rurl, port)?;
        tried.push(port);
        let n = tried.len();
        let detail = match s.tr().open_forward(h, fwd.clone()).await {
            Ok(sock) => {
                let owns = sock == h.socket;
                open.insert(key, (RemoteHost { socket: sock, ..h.clone() }, fwd, owns));
                return Ok(url);
            }
            Err(ForwardError::Connect(e)) => format!("建立 SSH 连接失败：{e}。可以先在本机终端执行 ssh {} 确认能登录，再重试", h.target),
            Err(ForwardError::Unconfirmed(e)) => format!("SSH 转发结果不明（第 {n} 次，本机 {FORWARD_BIND_HOST}:{port}）：{e}"),
            Err(ForwardError::Rejected(e)) => match s.forwards.probe_bind(port) {
                Err(err) if err.kind() == ErrorKind::AddrInUse && n < MAX_FORWARD_ATTEMPTS => {
                    fwd.local_port = free_port(&tried).map_err(|d| fail(&format!("第 {n} 次 SSH 转发被拒，复查时 {FORWARD_BIND_HOST}:{port} 已被占用：{e}。{d}")))?;
                    continue;
                }
                Err(err) if err.kind() == ErrorKind::AddrInUse => format!("本机端口冲突，已尝试 {n} 次。SSH 拒绝转发后复查时，{FORWARD_BIND_HOST}:{port} 已被占用：{e}"),
                Ok(()) => format!("SSH 拒绝转发，拒绝原因不明。复查时本机 {FORWARD_BIND_HOST}:{port} 可绑定：{e}"),
                Err(err) => format!("SSH 拒绝转发，无法确认本机 {FORWARD_BIND_HOST}:{port} 的状态。复查失败：{err}。SSH 返回：{e}"),
            },
        };
        return Err(fail(&detail));
    }
}
async fn close_entries(s: &AppState, open: Vec<OpenFwd>) -> Vec<RemoteHost> {
    let mut hosts: Vec<RemoteHost> = vec![];
    for (h, f, owns) in open {
        if let Err(e) = s.tr().close_forward(&h, f).await {
            crate::log_warn!("撤销到 {} 的端口转发失败：{e}", h.target);
        }
        if owns && !hosts.iter().any(|x| x.socket == h.socket) {
            hosts.push(h);
        }
    }
    hosts
}
pub(crate) async fn withdraw(s: &AppState, hid: &str, rurl: &str) {
    let Ok((rh, rp)) = target_of(rurl) else {
        return;
    };
    if let Some(e) = s.forwards.open.lock().await.remove(&(hid.into(), rh, rp)) {
        let _ = close_entries(s, vec![e]).await;
    }
}
pub(crate) async fn withdraw_host(s: &AppState, hid: &str) {
    let open: Vec<_> = {
        let mut m = s.forwards.open.lock().await;
        let ks: Vec<_> = m.keys().filter(|k| k.0 == hid).cloned().collect();
        ks.into_iter().filter_map(|k| m.remove(&k)).collect()
    };
    for h in close_entries(s, open).await {
        let shared = s
            .cfg()
            .hosts
            .iter()
            .any(|o| !o.builtin && o.id != hid && o.ssh_target.trim() == h.target);
        if shared
            || s.forwards
                .open
                .lock()
                .await
                .values()
                .any(|e| e.0.socket == h.socket)
        {
            continue;
        }
        if let Err(e) = s.tr().close_connection(&h).await {
            crate::log_warn!("关闭到 {} 的连接失败：{e}", h.target);
        }
    }
}
pub(crate) async fn close_all(s: &AppState) {
    let open: Vec<_> = s
        .forwards
        .open
        .lock()
        .await
        .drain()
        .map(|(_, e)| e)
        .collect();
    for h in close_entries(s, open).await {
        if let Err(e) = s.tr().close_connection(&h).await {
            crate::log_warn!("关闭到 {} 的连接失败：{e}", h.target);
        }
    }
}
pub(crate) fn close_all_blocking(s: &AppState) {
    std::thread::scope(|sc| {
        sc.spawn(|| {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                let _ = rt.block_on(async {
                    tokio::time::timeout(Duration::from_secs(3), close_all(s)).await
                });
            }
        });
    });
}
fn target_of(rurl: &str) -> Result<(String, u16), String> {
    let u = reqwest::Url::parse(rurl.trim()).map_err(|e| format!("远端实例的地址无法解析：{e}"))?;
    let h = u
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or("远端实例的地址里没有主机名")?;
    let p = u
        .port_or_known_default()
        .ok_or("远端实例的地址里没有端口")?;
    Ok((h.into(), p))
}
fn local_url(rurl: &str, lp: u16) -> Result<String, String> {
    let mut u =
        reqwest::Url::parse(rurl.trim()).map_err(|e| format!("远端实例的地址无法解析：{e}"))?;
    u.set_host(Some(FORWARD_BIND_HOST))
        .map_err(|e| format!("无法把远端实例的地址改到本机：{e}"))?;
    u.set_port(Some(lp))
        .map_err(|_| format!("无法把远端实例的地址改到本机端口 {lp}"))?;
    Ok(u.to_string())
}
fn port_answers(port: u16) -> bool {
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(300),
    )
    .is_ok()
}
fn free_port(tried: &[u16]) -> Result<u16, String> {
    let mut skip = vec![];
    loop {
        let l = TcpListener::bind((FORWARD_BIND_HOST, 0))
            .map_err(|e| format!("找不到可用的本机端口：{e}"))?;
        let p = l
            .local_addr()
            .map_err(|e| format!("找不到可用的本机端口：{e}"))?
            .port();
        if !tried.contains(&p) {
            return Ok(p);
        }
        skip.push(l);
    }
}
fn tunnel_failure(tgt: &str, rurl: &str, detail: &str) -> String {
    let mut safe = reqwest::Url::parse(rurl.trim()).unwrap();
    safe.set_query(None);
    safe.set_fragment(None);
    let _ = (safe.set_username(""), safe.set_password(None));
    format!(
        "隧道没通。{}。实例在「{tgt}」上的远端位置为 {safe}。",
        crate::applog::redact_urls(detail)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::testing::{FakeAnswer, FakeCall, FakeTransport};
    use crate::ssh::{HostErrorKind, HostTransport};
    use crate::test_support::{host as mk_host, state_with};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Notify;

    const TOKEN: &str = "JRFSsyvQL-n4ZNCC0i1GHUcAuQrlIntDazoDHwMhKsQ";
    const TARGET: &str = "zjq_aliyun";
    const MUX_REJ: &str =
        "mux_client_forward: forwarding request failed: Port forwarding failed\nmuxclient: master forward request failed";

    fn st(t: Arc<dyn HostTransport>) -> AppState {
        state_with(PathBuf::new(), Default::default(), t)
    }

    fn rh(id: &str, target: &str) -> RemoteHost {
        RemoteHost::of(
            &mk_host(id, target, Some("/home/u/.local/share/dsh-launcher")),
            Path::new("/launcher"),
        )
        .unwrap()
    }

    fn url(port: u16) -> String {
        format!("http://127.0.0.1:{port}/?token={TOKEN}")
    }

    fn asked(fake: &FakeTransport) -> Vec<(RemoteHost, PortForward)> {
        fake.calls()
            .into_iter()
            .filter_map(|c| match c {
                FakeCall::OpenForward { host, forward } => Some((host, forward)),
                _ => None,
            })
            .collect()
    }

    fn withdrawn(fake: &FakeTransport) -> (Vec<PortForward>, Vec<RemoteHost>) {
        let (mut f, mut c) = (Vec::new(), Vec::new());
        for call in fake.calls() {
            match call {
                FakeCall::CloseForward { forward, .. } => f.push(forward),
                FakeCall::CloseConnection(host) => c.push(host),
                _ => {}
            }
        }
        (f, c)
    }

    fn free() -> u16 {
        static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(39100);
        loop {
            let p = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if TcpListener::bind((FORWARD_BIND_HOST, p)).is_ok() {
                return p;
            }
        }
    }

    fn pause(fake: &Arc<FakeTransport>, stderr: &str) -> (Arc<Notify>, Arc<Notify>) {
        let (e, r) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        fake.answering(FakeAnswer::Paused {
            entered: e.clone(),
            release: r.clone(),
            answer: Box::new(FakeAnswer::failed(255, stderr)),
        });
        (e, r)
    }

    #[tokio::test]
    async fn forward_binding_port_fallback_reuse_and_sharing() {
        let port = free();
        let fake = FakeTransport::new().answering(FakeAnswer::Done);
        let state = st(fake.clone());
        let h1 = rh("host-a", TARGET);
        let local = reachable_url(&state, &h1, &url(port)).await.unwrap();
        assert_eq!(local, url(port));
        assert_eq!(asked(&fake)[0].1.local_port, port);

        let alive = TcpListener::bind(("127.0.0.1", port)).unwrap();
        assert_eq!(reachable_url(&state, &h1, &url(port)).await.unwrap(), local);
        assert_eq!(asked(&fake).len(), 1);
        drop(alive);
        fake.answering(FakeAnswer::Done);
        assert_eq!(reachable_url(&state, &h1, &url(port)).await.unwrap(), local);
        assert_eq!(asked(&fake).len(), 2);

        let p2 = free();
        let _taken = TcpListener::bind(("127.0.0.1", p2)).unwrap();
        fake.answering(FakeAnswer::Done).answering(FakeAnswer::Done);
        let moved = reachable_url(&state, &h1, &url(p2)).await.unwrap();
        assert_ne!(asked(&fake).last().unwrap().1.local_port, p2);
        assert!(moved.starts_with("http://127.0.0.1:"));

        let _ = reachable_url(&state, &h1, "http://127.0.0.1:80/?token=x")
            .await
            .unwrap();
        assert!(asked(&fake).last().unwrap().1.local_port >= LOWEST_BORROWABLE_PORT);

        let h2 = rh("host-b", "other");
        fake.answering(FakeAnswer::Done);
        reachable_url(&state, &h2, &url(free())).await.unwrap();
        let opens = asked(&fake);
        assert_eq!(opens[0].0.socket, opens[2].0.socket);
        assert_ne!(opens[0].0.socket, opens.last().unwrap().0.socket);
    }

    #[tokio::test]
    async fn forward_retries_conflicts_and_stops_on_non_conflict_or_auth_errors() {
        let port = free();
        let fake = FakeTransport::new();
        let (e, r) = pause(&fake, MUX_REJ);
        fake.answering(FakeAnswer::Done);
        let state = st(fake.clone());
        let h = rh("host-a", TARGET);
        let u1 = url(port);
        let (res, _taken) = tokio::join!(reachable_url(&state, &h, &u1), async {
            e.notified().await;
            let t = TcpListener::bind((FORWARD_BIND_HOST, port)).unwrap();
            r.notify_one();
            t
        });
        assert!(res.is_ok() && asked(&fake).len() == 2);

        let fake3 = FakeTransport::new();
        let pauses: Vec<_> = (0..3).map(|_| pause(&fake3, MUX_REJ)).collect();
        let s3 = st(fake3.clone());
        let u3 = url(free());
        let (res3, _t3) = tokio::join!(reachable_url(&s3, &h, &u3), async {
            let mut held = Vec::new();
            for (i, (en, rel)) in pauses.into_iter().enumerate() {
                en.notified().await;
                held.push(
                    TcpListener::bind((FORWARD_BIND_HOST, asked(&fake3)[i].1.local_port)).unwrap(),
                );
                rel.notify_one();
            }
            held
        });
        let err3 = res3.unwrap_err();
        assert!(
            asked(&fake3).len() == 3
                && err3.contains("本机端口冲突")
                && err3.contains("已尝试 3 次")
        );

        let fake_ok = FakeTransport::new()
            .answering(FakeAnswer::failed(255, MUX_REJ))
            .answering(FakeAnswer::Done);
        let err_ok = reachable_url(&st(fake_ok.clone()), &h, &url(free()))
            .await
            .unwrap_err();
        assert!(
            asked(&fake_ok).len() == 1
                && err_ok.contains("拒绝原因不明")
                && err_ok.contains("可绑定")
        );

        let fake_bp = FakeTransport::new().answering(FakeAnswer::failed(255, MUX_REJ));
        let mut s_bp = st(fake_bp.clone());
        s_bp.forwards.bind_probe =
            Some(|_| Err(io::Error::new(ErrorKind::PermissionDenied, "denied")));
        let err_bp = reachable_url(&s_bp, &h, &url(80)).await.unwrap_err();
        assert!(
            asked(&fake_bp).len() == 1
                && err_bp.contains("无法确认本机")
                && err_bp.contains("denied")
        );

        for stderr in [
            "Operation timed out",
            "muxclient: master forward request failed",
        ] {
            let f = FakeTransport::new();
            let (en, rel) = pause(&f, stderr);
            let sf = st(f.clone());
            let uf = url(free());
            let (res, _t) = tokio::join!(reachable_url(&sf, &h, &uf), async {
                en.notified().await;
                let t = TcpListener::bind((FORWARD_BIND_HOST, asked(&f)[0].1.local_port)).unwrap();
                rel.notify_one();
                t
            });
            assert!(asked(&f).len() == 1 && res.unwrap_err().contains("SSH 转发结果不明"));
        }

        let fake_auth = FakeTransport::new()
            .answering(FakeAnswer::fail(HostErrorKind::Auth, "Permission denied"));
        let secret_url = format!("http://u:pw@192.0.2.1:{}/web?token={TOKEN}#frag", free());
        let auth_err = reachable_url(&st(fake_auth), &h, &secret_url)
            .await
            .unwrap_err();
        assert!(
            auth_err.contains("认证失败")
                && auth_err.contains("ssh zjq_aliyun")
                && !auth_err.contains(TOKEN)
                && !auth_err.contains("pw")
        );
    }

    #[tokio::test]
    async fn withdraw_close_all_and_user_socket_ownership() {
        let fake = FakeTransport::new();
        for _ in 0..8 {
            fake.answering(FakeAnswer::Done);
        }
        let state = st(fake.clone());
        reachable_url(&state, &rh("a", TARGET), &url(free()))
            .await
            .unwrap();
        reachable_url(&state, &rh("a", TARGET), &url(free()))
            .await
            .unwrap();
        reachable_url(&state, &rh("b", "other"), &url(free()))
            .await
            .unwrap();
        close_all(&state).await;
        let (fwds, conns) = withdrawn(&fake);
        assert_eq!((fwds.len(), conns.len()), (3, 2));

        let sock = PathBuf::from("/launcher/user.sock");
        let fu = FakeTransport::new()
            .answering(FakeAnswer::ForwardOpenedOn(sock.clone()))
            .answering(FakeAnswer::ForwardOpenedOn(sock.clone()))
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::Done);
        let su = st(fu.clone());
        reachable_url(&su, &rh("a", "la"), &url(80)).await.unwrap();
        reachable_url(&su, &rh("b", "lb"), &url(81)).await.unwrap();
        withdraw_host(&su, "a").await;
        withdraw(&su, "b", &url(81)).await;
        let (uf, uc) = withdrawn(&fu);
        assert_eq!((uf.len(), uc.len()), (2, 0));

        let fb = FakeTransport::new()
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::Done)
            .answering(FakeAnswer::Done);
        let sb = st(fb.clone());
        reachable_url(&sb, &rh("a", TARGET), &url(free()))
            .await
            .unwrap();
        close_all_blocking(&sb);
        assert_eq!(withdrawn(&fb).0.len(), 1);
        assert!(sb.forwards.open.lock().await.is_empty());
    }

    #[tokio::test]
    async fn dsh_refusal_differs_from_broken_tunnel() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await;
        });
        let refused = crate::native::NativeClient::connect(&url(port))
            .await
            .err()
            .unwrap();
        srv.await.unwrap();
        assert!(refused.contains("token") && !refused.contains("隧道"));
    }
}
