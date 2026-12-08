use crate::{bail, ensure, err};
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

type Res<T> = Result<T, String>;
const GITHUB_CLIENT_ID: &str = "Ov23li6vtlVd83282YL6";
pub(crate) fn github_api_url(path: &str) -> String {
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("https://api.github.com{path}{sep}client_id={GITHUB_CLIENT_ID}")
}
static HTTP_CLIENTS: LazyLock<Mutex<HashMap<u64, (u64, reqwest::Client)>>> =
    LazyLock::new(Default::default);
static SHARED_NATIVE: LazyLock<Mutex<Option<Arc<ReqwestTransport>>>> =
    LazyLock::new(Default::default);
pub(crate) fn http_client(secs: u64) -> Res<reqwest::Client> {
    let gen = crate::proxy::generation();
    if let Some((g, cli)) = HTTP_CLIENTS.lock().unwrap().get(&secs) {
        if *g == gen {
            return Ok(cli.clone());
        }
    }
    let cli = crate::proxy::apply(reqwest::Client::builder())?
        .timeout(Duration::from_secs(secs))
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(4)
        .tcp_nodelay(true)
        .user_agent("dsh-launcher")
        .build()
        .map_err(err("创建 HTTP 客户端失败"))?;
    let mut cache = HTTP_CLIENTS.lock().unwrap();
    cache.retain(|_, (g, _)| *g == gen);
    cache.insert(secs, (gen, cli.clone()));
    Ok(cli)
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
pub type NativeFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
pub fn pick_text(v: &Value, loc: &str) -> Option<String> {
    let s = match v {
        Value::String(t) => Some(t.as_str()),
        Value::Object(m) => {
            let base = loc.split(['-', '_']).next().unwrap_or(loc);
            [loc, base, "en"]
                .into_iter()
                .find_map(|k| m.get(k).and_then(Value::as_str))
                .or_else(|| m.values().find_map(Value::as_str))
        }
        _ => None,
    }?;
    (!s.trim().is_empty()).then(|| s.into())
}
#[derive(Clone, Debug)]
pub struct NativeRequest {
    pub url: String,
    pub cookie: String,
    pub body: String,
}
#[derive(Clone, Debug)]
pub struct NativeResponse {
    pub status: u16,
    pub body: String,
}
pub trait NativeTransport: Send + Sync {
    fn mint<'a>(&'a self, url: &'a str) -> NativeFuture<'a, Res<String>>;
    fn send(&self, req: NativeRequest) -> NativeFuture<'_, Res<NativeResponse>>;
    fn forget_cookie(&self, _url: &str) {}
}
pub struct ReqwestTransport {
    client: reqwest::Client,
    cookies: Mutex<HashMap<String, String>>,
}
impl ReqwestTransport {
    pub fn shared() -> Res<Arc<Self>> {
        let mut slot = SHARED_NATIVE.lock().unwrap();
        if let Some(tr) = slot.as_ref() {
            return Ok(tr.clone());
        }
        let tr = Arc::new(Self::new()?);
        *slot = Some(tr.clone());
        Ok(tr)
    }
    pub fn new() -> Res<Self> {
        Self::from_builder(Self::builder())
    }
    fn builder() -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(2)
            .tcp_nodelay(true)
            .user_agent("dsh-launcher")
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
    }
    fn from_builder(b: reqwest::ClientBuilder) -> Res<Self> {
        Ok(Self {
            client: b.build().map_err(err("创建 HTTP 客户端失败"))?,
            cookies: Mutex::new(HashMap::new()),
        })
    }
}
impl NativeTransport for ReqwestTransport {
    fn forget_cookie(&self, url: &str) {
        self.cookies.lock().unwrap().remove(url.trim());
    }
    fn mint<'a>(&'a self, url: &'a str) -> NativeFuture<'a, Res<String>> {
        Box::pin(async move {
            let trimmed = url.trim();
            if let Some(cached) = self.cookies.lock().unwrap().get(trimmed).cloned() {
                return Ok(cached);
            }
            let parsed = reqwest::Url::parse(trimmed).map_err(err("实例 URL 无效"))?;
            let exp = cookie_name(&authority_of(&parsed)?);
            let r = self
                .client
                .get(trimmed)
                .send()
                .await
                .map_err(|e| format!("连接实例失败: {}", e.without_url()))?;
            let st = r.status();
            ensure!(
                !matches!(
                    st,
                    reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
                ),
                "实例启动 token 无效或已过期，请重启实例"
            );
            let raw = r
                .headers()
                .get(reqwest::header::SET_COOKIE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("实例未返回会话 Cookie（HTTP {st}）"))?;
            let pair = raw.split(';').next().unwrap_or("").trim().to_string();
            ensure!(
                pair.starts_with(&format!("{exp}=")),
                "实例返回的会话 Cookie 与实例端口不匹配"
            );
            let mut m = self.cookies.lock().unwrap();
            if m.len() >= 64 {
                m.clear();
            }
            m.insert(trimmed.to_string(), pair.clone());
            Ok(pair)
        })
    }
    fn send(&self, req: NativeRequest) -> NativeFuture<'_, Res<NativeResponse>> {
        Box::pin(async move {
            let r = self
                .client
                .post(&req.url)
                .headers(rpc_headers(&req.cookie))
                .body(req.body)
                .send()
                .await
                .map_err(err("连接实例失败"))?;
            Ok(NativeResponse {
                status: r.status().as_u16(),
                body: r.text().await.map_err(err("读取实例响应失败"))?,
            })
        })
    }
}
pub(crate) fn rpc_headers(cookie: &str) -> reqwest::header::HeaderMap {
    let mut h = reqwest::header::HeaderMap::new();
    h.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    if let Ok(v) = reqwest::header::HeaderValue::from_str(cookie) {
        h.insert(reqwest::header::COOKIE, v);
    }
    h
}
pub struct NativeClient {
    source_url: String,
    base_url: String,
    cookie: String,
    transport: Arc<dyn NativeTransport>,
}
impl NativeClient {
    #[cfg(test)]
    pub async fn connect(url: &str) -> Res<Self> {
        Self::connect_with(Arc::new(ReqwestTransport::new()?), url).await
    }
    pub(crate) async fn verify_local_token(
        url: &reqwest::Url,
        addrs: &[std::net::SocketAddr],
    ) -> Res<()> {
        let mut b = ReqwestTransport::builder().no_proxy();
        if let Some(d) = url.domain() {
            b = b.resolve_to_addrs(d, addrs);
        }
        Self::connect_with(Arc::new(ReqwestTransport::from_builder(b)?), url.as_str())
            .await
            .map(drop)
    }
    pub async fn connect_with(tr: Arc<dyn NativeTransport>, url: &str) -> Res<Self> {
        let p = reqwest::Url::parse(url.trim()).map_err(err("实例 URL 无效"))?;
        ensure!(
            matches!(p.scheme(), "http" | "https"),
            "实例 URL 协议不支持：{}",
            p.scheme()
        );
        let base_url = format!("{}://{}", p.scheme(), authority_of(&p)?);
        ensure!(
            p.query_pairs().any(|(k, v)| k == "token" && !v.is_empty()),
            "实例 URL 缺少启动 token"
        );
        Ok(Self {
            source_url: url.trim().to_string(),
            base_url,
            cookie: tr.mint(url).await?,
            transport: tr,
        })
    }
    pub async fn call(&self, m: &str, args: Value) -> Res<Value> {
        let body = json!({"type": "client-request", "rpcId": uuid::Uuid::new_v4().to_string(), "method": format!("pluginManager/{m}"), "payload": {"args": args}}).to_string();
        let req = NativeRequest {
            url: format!("{}/api/pluginManager/{m}", self.base_url),
            cookie: self.cookie.clone(),
            body: body.clone(),
        };
        let resp = self.transport.send(req).await?;
        if resp.status == 401 {
            self.transport.forget_cookie(&self.source_url);
            if let Ok(fresh) = self.transport.mint(&self.source_url).await {
                if fresh != self.cookie {
                    let retry = NativeRequest {
                        url: format!("{}/api/pluginManager/{m}", self.base_url),
                        cookie: fresh,
                        body,
                    };
                    return parse_value(self.transport.send(retry).await?);
                }
            }
        }
        parse_value(resp)
    }
    pub async fn list_bundles(&self) -> Res<Vec<Value>> {
        self.call("listBundles", json!({}))
            .await?
            .as_array()
            .cloned()
            .ok_or_else(|| "解析 Bundle 列表失败".into())
    }
}
fn parse_value(r: NativeResponse) -> Res<Value> {
    match r.status {
        404 => bail!("实例不支持该操作（HTTP 404：{}）", r.body.trim()),
        401 => bail!("实例会话已失效（HTTP 401），请重启实例"),
        403 => bail!("实例拒绝了请求（HTTP 403）"),
        s if !(200..300).contains(&s) => bail!("实例返回 HTTP {s}"),
        _ => {}
    }
    let doc: Value = serde_json::from_str(&r.body).map_err(err("实例响应不是 JSON"))?;
    let res = doc.get("result").ok_or("实例响应缺少 result")?;
    match res.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(res.get("value").cloned().unwrap_or(Value::Null)),
        Some(false) => {
            let code = res
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg = res
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("实例拒绝了请求");
            Err(if code.is_empty() {
                format!("实例拒绝了请求：{msg}")
            } else {
                format!("实例拒绝了请求（{code}）：{msg}")
            })
        }
        None => bail!("实例响应缺少 result.ok"),
    }
}
fn authority_of(u: &reqwest::Url) -> Res<String> {
    Ok(format!(
        "{}:{}",
        u.host_str().ok_or("实例 URL 缺少主机")?,
        u.port_or_known_default().ok_or("实例 URL 缺少端口")?
    ))
}
pub(crate) fn cookie_pair_matches(url: &str, pair: &str) -> bool {
    reqwest::Url::parse(url.trim())
        .ok()
        .and_then(|p| authority_of(&p).ok())
        .is_some_and(|a| {
            pair.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .starts_with(&format!("{}=", cookie_name(&a)))
        })
}
fn cookie_name(auth: &str) -> String {
    format!(
        "dsh-auth-{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(auth.as_bytes()))
    )
}
pub fn bundle_from_native(b: &Value, loc: &str) -> Value {
    let s = |k: &str| b.get(k).and_then(Value::as_str);
    let fl = |k: &str| b.get(k).and_then(Value::as_bool).unwrap_or(false);
    let title = b.pointer("/meta/title").and_then(|t| pick_text(t, loc));
    let desc = b
        .pointer("/meta/description")
        .or_else(|| b.get("description"))
        .and_then(|d| pick_text(d, loc));
    json!({
        "name": s("name").unwrap_or(""),
        "rowCount": b.get("rows").and_then(Value::as_array).map_or(0, Vec::len),
        "title": title, "description": desc, "version": s("version"),
        "enabled": fl("enabled"), "installed": fl("installed"),
        "removable": fl("removable"), "optional": fl("optional"),
        "availability": s("availability"), "readOnlyReason": s("readOnlyReason"),
        "errorCode": b.pointer("/error/code").and_then(Value::as_str),
    })
}
pub fn bundle_offline(
    name: &str,
    enabled: bool,
    installed: bool,
    version: Option<String>,
) -> Value {
    json!({
        "name": name, "rowCount": 0, "title": null, "description": null, "version": version,
        "enabled": enabled, "installed": installed, "removable": false, "optional": false,
        "availability": null, "readOnlyReason": null, "errorCode": null,
    })
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    pub(crate) struct FakeTransport {
        mint: Mutex<Res<String>>,
        replies: Mutex<VecDeque<Res<NativeResponse>>>,
    }
    impl FakeTransport {
        pub(crate) fn new() -> Self {
            Self {
                mint: Mutex::new(Ok("dsh-auth-x=1".into())),
                replies: Default::default(),
            }
        }
        pub(crate) fn reply(&self, status: u16, body: &str) -> &Self {
            self.replies.lock().unwrap().push_back(Ok(NativeResponse {
                status,
                body: body.into(),
            }));
            self
        }
    }
    impl NativeTransport for FakeTransport {
        fn mint<'a>(&'a self, _: &'a str) -> NativeFuture<'a, Res<String>> {
            let r = self.mint.lock().unwrap().clone();
            Box::pin(async move { r })
        }
        fn send(&self, _: NativeRequest) -> NativeFuture<'_, Res<NativeResponse>> {
            let r = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("no reply".into()));
            Box::pin(async move { r })
        }
    }

    #[tokio::test]
    async fn client_cookie_and_text_localization_work() {
        let m = json!({"zh": "中文", "en": "EN"});
        assert_eq!(pick_text(&m, "zh-CN").as_deref(), Some("中文"));
        let name = cookie_name("127.0.0.1:3000");
        assert!(cookie_pair_matches(
            "http://127.0.0.1:3000/?token=a",
            &format!("{name}=tok; HttpOnly")
        ));
        assert!(!cookie_pair_matches(
            "http://127.0.0.1:3001/?token=a",
            &format!("{name}=tok")
        ));

        let tr = Arc::new(FakeTransport::new());
        tr.reply(200, r#"{"result":{"ok":true,"value":[{"name":"b1","enabled":true,"installed":true,"rows":[1]}]}}"#)
            .reply(200, r#"{"result":{"ok":false,"error":{"code":"bad","message":"nope"}}}"#);
        let cli = NativeClient::connect_with(tr, "http://127.0.0.1:3000/?token=abc")
            .await
            .unwrap();
        let bs = cli.list_bundles().await.unwrap();
        assert_eq!(bs.len(), 1);
        assert!(cli
            .call("removeBundle", json!({"name": "b1"}))
            .await
            .unwrap_err()
            .contains("bad"));
    }

    async fn chunked_body(
        chunks: &'static [&'static [u8]],
        limit: usize,
        end_before_result: bool,
    ) -> Result<Vec<u8>, String> {
        use std::io::{Read, Write};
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
