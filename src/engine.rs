//! 背景引擎：管理與瀏覽器的 CDP 連線、分頁清單、影片來源偵測與下載排程。
use crate::cdp::{Cdp, Event};
use crate::download::{self, Cookie, JobCtx};
use crate::state::*;
use anyhow::{anyhow, bail, Result};
use base64::Engine as _;
use eframe::egui;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};

pub enum Cmd {
    Connect(Browser),
    RefreshTabs,
    Select(String),
    Rescan,
    Download(usize),
}

const SCAN_JS: &str = r#"(() => {
  const out = [];
  const add = (u, how) => { try { if (u) out.push({ url: String(u), how }); } catch (e) {} };
  const walk = (root, depth) => {
    try {
      root.querySelectorAll('video, audio').forEach(v => {
        add(v.currentSrc, 'video'); add(v.src, 'video');
        v.querySelectorAll('source').forEach(s => add(s.src, 'source'));
      });
      if (depth < 6) root.querySelectorAll('*').forEach(el => { if (el.shadowRoot) walk(el.shadowRoot, depth + 1); });
    } catch (e) {}
  };
  walk(document, 0);
  try {
    performance.getEntriesByType('resource').forEach(e => add(e.name, 'resource'));
    if (performance.setResourceTimingBufferSize) performance.setResourceTimingBufferSize(20000);
  } catch (e) {}
  return JSON.stringify({ page: location.href, items: out });
})()"#;

fn path_of(u: &str) -> String {
    let l = u.to_ascii_lowercase();
    l.split(['?', '#']).next().unwrap_or("").to_string()
}

fn is_segment(url: &str, mime: &str) -> bool {
    let p = path_of(url);
    mime == "video/mp2t"
        || mime.contains("iso.segment")
        || [".ts", ".m4s", ".m4f", ".cmfv", ".cmfa", ".aac", ".m4a", ".m4v.part"]
            .iter()
            .any(|e| p.ends_with(e))
}

pub fn classify(url: &str, mime: &str) -> Option<Kind> {
    let l = url.to_ascii_lowercase();
    if !(l.starts_with("http://") || l.starts_with("https://")) {
        return None;
    }
    let p = path_of(url);
    if mime.contains("mpegurl") || p.ends_with(".m3u8") || p.ends_with(".m3u") || l.contains(".m3u8") {
        return Some(Kind::Hls);
    }
    if mime.contains("dash+xml") || p.ends_with(".mpd") {
        return Some(Kind::Dash);
    }
    if is_segment(url, mime) {
        return None;
    }
    if mime.starts_with("video/") {
        return Some(Kind::Direct);
    }
    const EXTS: [&str; 8] = [".mp4", ".webm", ".m4v", ".mov", ".mkv", ".flv", ".ogv", ".avi"];
    if EXTS.iter().any(|e| p.ends_with(e)) {
        return Some(Kind::Direct);
    }
    None
}

struct MaybePlaylist {
    url: String,
    headers: Vec<(String, String)>,
}

struct Engine {
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
    cdp: Option<Arc<Cdp>>,
    events: Option<broadcast::Receiver<Event>>,
    page_session: Option<String>,
    sessions: HashSet<String>,
    req_headers: HashMap<String, Vec<(String, String)>>,
    maybe: HashMap<String, MaybePlaylist>,
    ua: String,
    next_job: u64,
    blob_warned: bool,
}

pub async fn run(shared: Arc<Mutex<Shared>>, mut rx: mpsc::UnboundedReceiver<Cmd>, ctx: egui::Context) {
    let mut e = Engine {
        shared,
        ctx,
        cdp: None,
        events: None,
        page_session: None,
        sessions: HashSet::new(),
        req_headers: HashMap::new(),
        maybe: HashMap::new(),
        ua: String::new(),
        next_job: 1,
        blob_warned: false,
    };
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            c = rx.recv() => match c {
                Some(c) => e.handle(c).await,
                None => break,
            },
            ev = next_event(&mut e.events) => e.on_event(ev).await,
            _ = tick.tick() => {
                if e.cdp.is_some() {
                    e.refresh_tabs().await;
                }
            }
        }
    }
}

async fn next_event(rx: &mut Option<broadcast::Receiver<Event>>) -> Event {
    match rx {
        Some(r) => loop {
            match r.recv().await {
                Ok(ev) => return ev,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => {
                    return Event { method: "__closed".into(), params: Value::Null, session_id: None }
                }
            }
        },
        None => std::future::pending().await,
    }
}

async fn find_ws_urls(b: Browser) -> Vec<String> {
    // 測試時可指定獨立的瀏覽器，避免連到使用者正在使用的瀏覽器
    #[cfg(test)]
    if let Ok(u) = std::env::var("SG_TEST_WS") {
        return vec![u];
    }
    let mut urls = Vec::new();
    if let Some(local) = dirs::data_local_dir() {
        let ud = match b {
            Browser::Chrome => local.join("Google").join("Chrome").join("User Data"),
            Browser::Edge => local.join("Microsoft").join("Edge").join("User Data"),
        };
        if let Ok(s) = std::fs::read_to_string(ud.join("DevToolsActivePort")) {
            let mut it = s.lines();
            if let (Some(port), Some(path)) = (it.next(), it.next()) {
                let port = port.trim();
                if !port.is_empty() {
                    urls.push(format!("ws://127.0.0.1:{}{}", port, path.trim()));
                }
            }
        }
    }
    // 備用：以 --remote-debugging-port=9222 啟動的瀏覽器
    if let Ok(resp) = reqwest::Client::new()
        .get("http://127.0.0.1:9222/json/version")
        .timeout(Duration::from_secs(2))
        .send()
        .await
    {
        if let Ok(v) = resp.json::<Value>().await {
            if let Some(u) = v["webSocketDebuggerUrl"].as_str() {
                if !urls.iter().any(|existing| existing == u) {
                    urls.push(u.to_string());
                }
            }
        }
    }
    urls
}

impl Engine {
    fn with<R>(&self, f: impl FnOnce(&mut Shared) -> R) -> R {
        let r = {
            let mut s = self.shared.lock().unwrap();
            f(&mut s)
        };
        self.ctx.request_repaint();
        r
    }

    fn status(&self, m: impl Into<String>) {
        let m = m.into();
        self.with(|s| {
            s.log(m.clone());
            s.status = m;
        });
    }

    fn log(&self, m: impl Into<String>) {
        let m = m.into();
        self.with(|s| s.log(m));
    }

    async fn handle(&mut self, c: Cmd) {
        match c {
            Cmd::Connect(b) => self.connect(b).await,
            Cmd::RefreshTabs => self.refresh_tabs().await,
            Cmd::Select(id) => self.select(id).await,
            Cmd::Rescan => self.rescan().await,
            Cmd::Download(i) => self.download(i).await,
        }
    }

    fn drop_connection(&mut self) {
        self.cdp = None;
        self.events = None;
        self.page_session = None;
        self.sessions.clear();
        self.req_headers.clear();
        self.maybe.clear();
        self.with(|s| {
            s.connected = false;
            s.scanning = false;
        });
    }

    async fn connect(&mut self, b: Browser) {
        self.drop_connection();
        self.with(|s| {
            s.connecting = true;
            s.status = format!(
                "正在連線 {} …如果瀏覽器跳出「允許遠端偵錯？」視窗，請按「允許」",
                b.label()
            );
        });
        match self.try_connect(b).await {
            Ok(product) => {
                self.with(|s| {
                    s.connecting = false;
                    s.connected = true;
                });
                self.status(format!("已連線：{product}。請從左邊選擇要下載影片的分頁"));
                self.refresh_tabs().await;
            }
            Err(e) => {
                self.drop_connection();
                self.with(|s| s.connecting = false);
                self.status(format!(
                    "連線失敗：{e:#}\n請確認：① 已在 {} 勾選允許遠端偵錯 ② 瀏覽器跳出的詢問視窗已按「允許」",
                    b.inspect_url()
                ));
            }
        }
    }

    async fn try_connect(&mut self, b: Browser) -> Result<String> {
        let urls = find_ws_urls(b).await;
        if urls.is_empty() {
            bail!(
                "找不到 {} 的遠端偵錯連線。請先在瀏覽器網址列開啟 {} 並勾選允許遠端偵錯",
                b.label(),
                b.inspect_url()
            );
        }
        let mut last_err = None;
        let mut cdp_opt = None;
        for url in &urls {
            match tokio::time::timeout(Duration::from_secs(120), Cdp::connect(url)).await {
                Ok(Ok(cdp)) => {
                    cdp_opt = Some(cdp);
                    break;
                }
                Ok(Err(e)) => {
                    self.log(format!("嘗試連線 {} 失敗：{e:#}", url));
                    last_err = Some(e.into());
                }
                Err(_) => {
                    last_err = Some(anyhow!("等待逾時（是否沒有在瀏覽器按「允許」？）"));
                }
            }
        }
        let cdp = match cdp_opt {
            Some(c) => c,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    anyhow!(
                        "無法連線到 {}。請先在瀏覽器網址列開啟 {} 並勾選允許遠端偵錯",
                        b.label(),
                        b.inspect_url()
                    )
                }));
            }
        };
        self.events = Some(cdp.subscribe());
        let v = cdp
            .call_timeout("Browser.getVersion", json!({}), None, Duration::from_secs(120))
            .await?;
        self.ua = v["userAgent"].as_str().unwrap_or("").to_string();
        self.cdp = Some(cdp);
        Ok(v["product"].as_str().unwrap_or("瀏覽器").to_string())
    }

    fn on_closed(&mut self) {
        let was = self.cdp.is_some();
        self.drop_connection();
        if was {
            self.status("與瀏覽器的連線已中斷，請按「連線」重新連線");
        }
    }

    async fn refresh_tabs(&mut self) {
        let Some(cdp) = self.cdp.clone() else { return };
        match cdp.call("Target.getTargets", json!({}), None).await {
            Ok(v) => {
                let tabs: Vec<TabInfo> = v["targetInfos"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter(|t| t["type"] == "page")
                            .filter_map(|t| {
                                let url = t["url"].as_str()?.to_string();
                                if url.starts_with("devtools://") {
                                    return None;
                                }
                                Some(TabInfo {
                                    id: t["targetId"].as_str()?.to_string(),
                                    title: t["title"].as_str().unwrap_or("").to_string(),
                                    url,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.with(|s| s.tabs = tabs);
            }
            Err(e) => {
                if cdp.is_closed() {
                    self.on_closed();
                } else {
                    self.log(format!("讀取分頁失敗：{e:#}"));
                }
            }
        }
    }

    async fn detach(&mut self) {
        if let (Some(cdp), Some(sid)) = (self.cdp.clone(), self.page_session.take()) {
            let _ = cdp
                .call("Target.detachFromTarget", json!({ "sessionId": sid }), None)
                .await;
        }
        self.sessions.clear();
        self.req_headers.clear();
        self.maybe.clear();
    }

    async fn select(&mut self, id: String) {
        let Some(cdp) = self.cdp.clone() else {
            self.status("尚未連線到瀏覽器");
            return;
        };
        self.detach().await;
        self.blob_warned = false;
        self.with(|s| {
            s.selected = Some(id.clone());
            s.candidates.clear();
            s.scanning = true;
            s.status = "正在分析分頁…".into();
        });
        let sid = match cdp
            .call("Target.attachToTarget", json!({ "targetId": id, "flatten": true }), None)
            .await
        {
            Ok(v) => v["sessionId"].as_str().unwrap_or("").to_string(),
            Err(e) => {
                self.with(|s| s.scanning = false);
                self.status(format!("無法連接到這個分頁：{e:#}"));
                return;
            }
        };
        self.page_session = Some(sid.clone());
        self.sessions.insert(sid.clone());
        self.setup_session(&sid).await;
        self.scan_session(&sid).await;
        self.finish_scan();
    }

    fn finish_scan(&self) {
        let n = self.with(|s| {
            s.scanning = false;
            s.candidates.len()
        });
        if n > 0 {
            self.status(format!("找到 {n} 個影片來源，選一個按「下載」。（程式仍會持續偵測新的串流）"));
        } else {
            self.status("目前還沒找到影片。請在該分頁按播放，或重新整理該頁面，程式會自動偵測。");
        }
    }

    async fn rescan(&mut self) {
        let Some(page) = self.page_session.clone() else {
            let sel = self.with(|s| s.selected.clone());
            if let Some(id) = sel {
                self.select(id).await;
            }
            return;
        };
        self.with(|s| s.scanning = true);
        let mut all: Vec<String> = self.sessions.iter().cloned().collect();
        all.retain(|s| s != &page);
        all.insert(0, page);
        for sid in all {
            self.scan_session(&sid).await;
        }
        self.finish_scan();
    }

    async fn setup_session(&self, sid: &str) {
        let Some(cdp) = self.cdp.clone() else { return };
        let _ = cdp.call("Network.enable", json!({}), Some(sid)).await;
        let _ = cdp
            .call(
                "Target.setAutoAttach",
                json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
                Some(sid),
            )
            .await;
    }

    async fn scan_session(&mut self, sid: &str) {
        let Some(cdp) = self.cdp.clone() else { return };
        let mut results: Vec<Value> = vec![];
        if let Ok(v) = cdp
            .call("Runtime.evaluate", json!({ "expression": SCAN_JS, "returnByValue": true }), Some(sid))
            .await
        {
            results.push(v);
        }
        if let Ok(tree) = cdp.call("Page.getFrameTree", json!({}), Some(sid)).await {
            let mut frames = vec![];
            collect_frames(&tree["frameTree"], &mut frames);
            for fid in frames {
                let Ok(w) = cdp
                    .call(
                        "Page.createIsolatedWorld",
                        json!({ "frameId": fid, "worldName": "stream_grabber" }),
                        Some(sid),
                    )
                    .await
                else {
                    continue;
                };
                let Some(ctx_id) = w["executionContextId"].as_i64() else { continue };
                if let Ok(v) = cdp
                    .call(
                        "Runtime.evaluate",
                        json!({ "expression": SCAN_JS, "contextId": ctx_id, "returnByValue": true }),
                        Some(sid),
                    )
                    .await
                {
                    results.push(v);
                }
            }
        }
        for v in results {
            let Some(s) = v["result"]["value"].as_str() else { continue };
            let Ok(data) = serde_json::from_str::<Value>(s) else { continue };
            let page = data["page"].as_str().unwrap_or("").to_string();
            let Some(items) = data["items"].as_array() else { continue };
            for it in items {
                let url = it["url"].as_str().unwrap_or("");
                let how = it["how"].as_str().unwrap_or("");
                if url.starts_with("blob:") {
                    if !self.blob_warned {
                        self.blob_warned = true;
                        self.log("頁面的影片是 MSE (blob:) 串流，真正來源是 m3u8 / mpd 播放清單。若清單沒有出現在列表，請重新整理該頁面並播放，讓程式偵測網路請求。");
                    }
                    continue;
                }
                let l = url.to_ascii_lowercase();
                if !(l.starts_with("http://") || l.starts_with("https://")) {
                    continue;
                }
                let kind = match how {
                    "video" | "source" => Some(classify(url, "").unwrap_or(Kind::Unknown)),
                    "resource" => classify(url, ""),
                    _ => None,
                };
                if let Some(k) = kind {
                    let src = if how == "resource" { "頁面已載入的資源" } else { "頁面 <video> 元素" };
                    let headers = if page.is_empty() { vec![] } else { vec![("Referer".to_string(), page.clone())] };
                    self.add_candidate(url, k, src, "", headers);
                }
            }
        }
    }

    fn add_candidate(&self, url: &str, kind: Kind, source: &str, mime: &str, headers: Vec<(String, String)>) {
        let url = url.split('#').next().unwrap_or(url).to_string();
        self.with(|s| {
            if let Some(c) = s.candidates.iter_mut().find(|c| c.url == url) {
                if c.kind == Kind::Unknown && kind != Kind::Unknown {
                    c.kind = kind;
                }
                if c.mime.is_empty() && !mime.is_empty() {
                    c.mime = mime.to_string();
                }
                if headers.len() > c.headers.len() {
                    c.headers = headers;
                }
                return;
            }
            s.log(format!("發現 {}：{}", kind.label(), url));
            s.candidates.push(Candidate {
                url,
                kind,
                source: source.to_string(),
                mime: mime.to_string(),
                headers,
                browser_ok: false,
            });
        });
    }

    /// 記下瀏覽器曾成功取得此網址，下載被拒時才能分辨是網站限制還是網址失效。
    fn mark_browser_ok(&self, url: &str) {
        let url = url.split('#').next().unwrap_or(url);
        self.with(|s| {
            if let Some(c) = s.candidates.iter_mut().find(|c| c.url == url) {
                c.browser_ok = true;
            }
        });
    }

    async fn on_event(&mut self, ev: Event) {
        if ev.method == "__closed" {
            self.on_closed();
            return;
        }
        let Some(sid) = ev.session_id.clone() else { return };
        if !self.sessions.contains(&sid) {
            return;
        }
        let p = &ev.params;
        match ev.method.as_str() {
            "Target.attachedToTarget" => {
                let child = p["sessionId"].as_str().unwrap_or("").to_string();
                let ty = p["targetInfo"]["type"].as_str().unwrap_or("").to_string();
                if child.is_empty() {
                    return;
                }
                self.sessions.insert(child.clone());
                match ty.as_str() {
                    "iframe" => {
                        self.setup_session(&child).await;
                        self.scan_session(&child).await;
                    }
                    "worker" | "shared_worker" | "service_worker" => {
                        if let Some(c) = &self.cdp {
                            let _ = c.call("Network.enable", json!({}), Some(&child)).await;
                        }
                    }
                    _ => {}
                }
                if let Some(c) = &self.cdp {
                    let _ = c.call("Runtime.runIfWaitingForDebugger", json!({}), Some(&child)).await;
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(c) = p["sessionId"].as_str() {
                    self.sessions.remove(c);
                    if self.page_session.as_deref() == Some(c) {
                        self.page_session = None;
                        self.status("這個分頁已關閉或已中斷偵測，請重新選擇分頁");
                    }
                }
            }
            "Network.requestWillBeSent" => {
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                let url = p["request"]["url"].as_str().unwrap_or("").to_string();
                let mut headers: Vec<(String, String)> = p["request"]["headers"]
                    .as_object()
                    .map(|o| {
                        o.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("referer")) {
                    if let Some(d) = p["documentURL"].as_str() {
                        if d.starts_with("http") {
                            headers.push(("Referer".into(), d.to_string()));
                        }
                    }
                }
                if self.req_headers.len() > 5000 {
                    self.req_headers.clear();
                }
                self.req_headers.insert(rid, headers.clone());
                if let Some(k) = classify(&url, "") {
                    if matches!(k, Kind::Hls | Kind::Dash) {
                        self.add_candidate(&url, k, "網路請求", "", headers);
                    }
                }
            }
            "Network.responseReceived" => {
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                let url = p["response"]["url"].as_str().unwrap_or("").to_string();
                let mime = p["response"]["mimeType"].as_str().unwrap_or("").to_ascii_lowercase();
                let ty = p["type"].as_str().unwrap_or("");
                let status = p["response"]["status"].as_i64().unwrap_or(0);
                if status >= 400 {
                    return;
                }
                let is_http = url.starts_with("http://") || url.starts_with("https://");
                let kind = classify(&url, &mime).or_else(|| {
                    if ty == "Media" && is_http && !is_segment(&url, &mime) {
                        Some(Kind::Unknown)
                    } else {
                        None
                    }
                });
                let headers = self.req_headers.get(&rid).cloned().unwrap_or_default();
                if let Some(k) = kind {
                    let src = if ty == "Media" { "網路請求（媒體）" } else { "網路請求" };
                    self.add_candidate(&url, k, src, &mime, headers);
                    if (200..300).contains(&status) {
                        self.mark_browser_ok(&url);
                    }
                } else if is_http
                    && (ty == "XHR" || ty == "Fetch")
                    && !is_segment(&url, &mime)
                    && (mime.starts_with("text/plain")
                        || mime.contains("octet-stream")
                        || mime.is_empty())
                {
                    // 可能是偽裝副檔名的 m3u8，等載入完成後檢查內容
                    if self.maybe.len() > 500 {
                        self.maybe.clear();
                    }
                    self.maybe.insert(rid, MaybePlaylist { url, headers });
                }
            }
            "Network.loadingFinished" => {
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                let Some(mp) = self.maybe.remove(&rid) else { return };
                let len = p["encodedDataLength"].as_f64().unwrap_or(0.0);
                if len > 3_000_000.0 {
                    return;
                }
                let Some(cdp) = self.cdp.clone() else { return };
                if let Ok(b) = cdp
                    .call("Network.getResponseBody", json!({ "requestId": rid }), Some(&sid))
                    .await
                {
                    let body = b["body"].as_str().unwrap_or("");
                    let text = if b["base64Encoded"].as_bool().unwrap_or(false) {
                        base64::engine::general_purpose::STANDARD
                            .decode(body)
                            .ok()
                            .map(|v| String::from_utf8_lossy(&v[..v.len().min(64)]).to_string())
                            .unwrap_or_default()
                    } else {
                        body.chars().take(64).collect()
                    };
                    let t = text.trim_start_matches('\u{feff}').trim_start();
                    if t.starts_with("#EXTM3U") {
                        self.add_candidate(&mp.url, Kind::Hls, "網路請求（內容偵測）", "", mp.headers);
                        self.mark_browser_ok(&mp.url);
                    } else if t.starts_with("<?xml") && body.contains("<MPD") {
                        self.add_candidate(&mp.url, Kind::Dash, "網路請求（內容偵測）", "", mp.headers);
                        self.mark_browser_ok(&mp.url);
                    }
                }
            }
            _ => {}
        }
    }

    async fn cookies(&self, target_url: &str) -> Vec<Cookie> {
        let Some(cdp) = self.cdp.clone() else { return vec![] };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut push_from = |v: &Value| {
            if let Some(a) = v["cookies"].as_array() {
                for c in a {
                    let Some(name) = c["name"].as_str() else { continue };
                    let Some(value) = c["value"].as_str() else { continue };
                    let domain = c["domain"].as_str().unwrap_or("");
                    let path = c["path"].as_str().unwrap_or("/");
                    let key = (name.to_string(), domain.to_string(), path.to_string());
                    if seen.insert(key) {
                        out.push(Cookie {
                            name: name.to_string(),
                            value: value.to_string(),
                            domain: domain.to_string(),
                            path: path.to_string(),
                            secure: c["secure"].as_bool().unwrap_or(false),
                        });
                    }
                }
            }
        };

        let storage_res = match self.page_session.as_deref() {
            Some(sid) => match cdp.call("Storage.getCookies", json!({}), Some(sid)).await {
                Ok(v) => Ok(v),
                Err(_) => cdp.call("Storage.getCookies", json!({}), None).await,
            },
            None => cdp.call("Storage.getCookies", json!({}), None).await,
        };
        if let Ok(v) = storage_res {
            push_from(&v);
        }

        if let Some(sid) = self.page_session.as_deref() {
            if let Ok(v) = cdp
                .call("Network.getCookies", json!({ "urls": [target_url] }), Some(sid))
                .await
            {
                push_from(&v);
            }
        }
        out
    }

    async fn download(&mut self, idx: usize) {
        let (cand, title, dir, ff) = self.with(|s| {
            let title = s
                .selected
                .as_ref()
                .and_then(|id| s.tabs.iter().find(|t| &t.id == id))
                .map(|t| t.title.clone())
                .unwrap_or_default();
            (s.candidates.get(idx).cloned(), title, s.download_dir.clone(), s.ffmpeg.clone())
        });
        let Some(cand) = cand else { return };
        let cookies = self.cookies(&cand.url).await;
        let id = self.next_job;
        self.next_job += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let name = if title.trim().is_empty() { "video".to_string() } else { title.clone() };
        self.with(|s| {
            s.log(format!(
                "開始下載：{}（類型：{}，Cookie 數量：{}，帶入標頭：{}）",
                cand.url,
                cand.kind.label(),
                cookies.len(),
                cand.headers.len()
            ));
            s.jobs.insert(
                0,
                Job {
                    id,
                    name,
                    path: None,
                    state: JobState::Running,
                    msg: "準備中…".into(),
                    done_bytes: 0,
                    total_bytes: None,
                    done_segs: 0,
                    total_segs: 0,
                    live: false,
                    cancel: cancel.clone(),
                    started: Instant::now(),
                },
            )
        });
        let jc = JobCtx { id, shared: self.shared.clone(), ctx: self.ctx.clone(), cancel };
        tokio::spawn(download::run(jc, cand, cookies, self.ua.clone(), title, dir, ff));
    }
}

fn collect_frames(node: &Value, out: &mut Vec<String>) {
    if let Some(id) = node["frame"]["id"].as_str() {
        out.push(id.to_string());
    }
    if let Some(children) = node["childFrames"].as_array() {
        for c in children {
            collect_frames(c, out);
        }
    }
}
