//! 下載器：直接影片檔（支援續傳）、HLS（含 AES-128）、DASH（透過 ffmpeg）。
use crate::m3u8::{self, ByteRange, MediaPlaylist, Playlist, Segment};
use crate::state::{Candidate, Job, JobState, Kind, Shared};
use anyhow::{anyhow, bail, Context as _, Result};
use bytes::Bytes;
use futures_util::stream::{self, BoxStream};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, COOKIE, RANGE, USER_AGENT};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};

#[derive(Clone, Debug)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
}

#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
    headers: HeaderMap,
    cookies: Arc<Vec<Cookie>>,
}

impl Http {
    pub fn new(headers: &[(String, String)], ua: &str, cookies: Vec<Cookie>) -> Result<Self> {
        const SKIP: [&str; 14] = [
            "range", "host", "connection", "content-length", "accept-encoding", "cookie",
            "if-range", "if-none-match", "if-modified-since", "te", "upgrade",
            "proxy-connection", "keep-alive", "transfer-encoding",
        ];
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            let kl = k.to_ascii_lowercase();
            if kl.starts_with(':') || SKIP.contains(&kl.as_str()) {
                continue;
            }
            if let (Ok(n), Ok(val)) = (HeaderName::from_bytes(kl.as_bytes()), HeaderValue::from_str(v)) {
                map.insert(n, val);
            }
        }
        if !map.contains_key(USER_AGENT) && !ua.is_empty() {
            if let Ok(v) = HeaderValue::from_str(ua) {
                map.insert(USER_AGENT, v);
            }
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Http { client, headers: map, cookies: Arc::new(cookies) })
    }

    fn cookie_header(&self, url: &str) -> Option<String> {
        let u = url::Url::parse(url).ok()?;
        let host = u.host_str()?.to_ascii_lowercase();
        let path = u.path();
        let https = u.scheme() == "https";
        let mut parts = vec![];
        for c in self.cookies.iter() {
            let d = c.domain.trim_start_matches('.').to_ascii_lowercase();
            let domain_ok = if c.domain.starts_with('.') {
                host == d || host.ends_with(&format!(".{d}"))
            } else {
                host == d
            };
            if !domain_ok || (c.secure && !https) {
                continue;
            }
            if !c.path.is_empty() && !path.starts_with(&c.path) {
                continue;
            }
            parts.push(format!("{}={}", c.name, c.value));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }

    pub fn get(&self, url: &str) -> reqwest::RequestBuilder {
        let mut rb = self.client.get(url).headers(self.headers.clone());
        if let Some(c) = self.cookie_header(url) {
            rb = rb.header(COOKIE, c);
        }
        rb
    }

    pub async fn text(&self, url: &str) -> Result<(String, String)> {
        let mut last = anyhow!("未知錯誤");
        for i in 0..4u64 {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(800 * i)).await;
            }
            match self.get(url).send().await {
                Ok(r) if r.status().is_success() => {
                    let fu = r.url().to_string();
                    match r.text().await {
                        Ok(t) => return Ok((fu, t)),
                        Err(e) => last = e.into(),
                    }
                }
                Ok(r) => {
                    let st = r.status();
                    last = HttpStatus { url: url.to_string(), status: st }.into();
                    if st.is_client_error() && st.as_u16() != 429 && st.as_u16() != 408 {
                        break;
                    }
                }
                Err(e) => last = e.into(),
            }
        }
        Err(last.context(format!("讀取失敗：{}", short(url))))
    }

    pub async fn bytes(&self, url: &str, range: Option<ByteRange>) -> Result<Vec<u8>> {
        let mut last = anyhow!("未知錯誤");
        for i in 0..5u64 {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(700 * i)).await;
            }
            let mut rb = self.get(url);
            if let Some(r) = range {
                if r.len > 0 {
                    rb = rb.header(RANGE, format!("bytes={}-{}", r.off, r.off + r.len - 1));
                }
            }
            match rb.send().await {
                Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                    Ok(b) => return Ok(b.to_vec()),
                    Err(e) => last = e.into(),
                },
                Ok(resp) => {
                    let st = resp.status();
                    last = anyhow!("伺服器回應 HTTP {}", st);
                    if st.is_client_error() && st.as_u16() != 429 && st.as_u16() != 408 {
                        break;
                    }
                }
                Err(e) => last = e.into(),
            }
        }
        Err(last.context(format!("下載失敗：{}", short(url))))
    }
}

/// 伺服器以 HTTP 錯誤狀態拒絕了某個網址。
#[derive(Debug)]
struct HttpStatus {
    url: String,
    status: reqwest::StatusCode,
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "伺服器回應 HTTP {}", self.status)
    }
}

impl std::error::Error for HttpStatus {}

/// 來源網址本身被拒絕（401/403/404/410）時，換成使用者看得懂的說明。
fn explain_refusal(e: anyhow::Error, cand: &Candidate) -> anyhow::Error {
    let status = match e.chain().find_map(|c| c.downcast_ref::<HttpStatus>()) {
        Some(h) if h.url == cand.url && matches!(h.status.as_u16(), 401 | 403 | 404 | 410) => h.status,
        _ => return e,
    };
    if cand.browser_ok {
        anyhow!(
            "伺服器回應 HTTP {status}。瀏覽器能取得這個影片，但伺服器拒絕了本程式的請求：此網站可能限制只能在播放器內觀看（例如一次性或短效網址），本程式不支援下載這類影片，也不會繞過限制。如需離線觀看，請洽網站客服"
        )
    } else {
        anyhow!(
            "伺服器回應 HTTP {status}。網址可能已過期或需要登入，請維持選取該分頁，到瀏覽器重新整理頁面並播放後再試一次"
        )
    }
}

fn short(u: &str) -> String {
    let s: String = u.chars().take(120).collect();
    if s.len() < u.len() {
        format!("{s}…")
    } else {
        s
    }
}

#[derive(Clone)]
pub struct JobCtx {
    pub id: u64,
    pub shared: Arc<Mutex<Shared>>,
    pub ctx: eframe::egui::Context,
    pub cancel: Arc<AtomicBool>,
}

impl JobCtx {
    pub fn update(&self, f: impl FnOnce(&mut Job)) {
        if let Ok(mut s) = self.shared.lock() {
            if let Some(j) = s.jobs.iter_mut().find(|j| j.id == self.id) {
                f(j);
            }
        }
        self.ctx.request_repaint();
    }
    fn msg(&self, m: impl Into<String>) {
        let m = m.into();
        self.update(|j| j.msg = m);
    }
    fn log(&self, m: impl Into<String>) {
        if let Ok(mut s) = self.shared.lock() {
            s.log(m);
        }
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            let p = d.join("ffmpeg.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("ffmpeg.exe"))
            .find(|p| p.is_file())
    })
}

pub fn sanitize(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    let out: String = out.trim().chars().take(80).collect();
    let out = out.trim().trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() {
        "video".into()
    } else {
        out
    }
}

pub fn unique_path(dir: &Path, base: &str, ext: &str) -> PathBuf {
    let p = dir.join(format!("{base}.{ext}"));
    if !p.exists() {
        return p;
    }
    let mut i = 1;
    loop {
        let p = dir.join(format!("{base} ({i}).{ext}"));
        if !p.exists() {
            return p;
        }
        i += 1;
    }
}

pub async fn run(
    job: JobCtx,
    cand: Candidate,
    cookies: Vec<Cookie>,
    ua: String,
    title: String,
    dir: PathBuf,
    ff: Option<PathBuf>,
) {
    let res = run_inner(&job, &cand, cookies, &ua, &title, &dir, ff.as_deref())
        .await
        .map_err(|e| explain_refusal(e, &cand));
    let cancelled = job.cancelled();
    match &res {
        Ok(p) => job.log(format!("下載完成：{}", p.display())),
        Err(e) if !cancelled => job.log(format!("下載失敗：{e:#}")),
        _ => job.log("下載已取消"),
    }
    job.update(|j| match res {
        Ok(p) => {
            j.state = JobState::Done;
            j.msg = if j.live { "已停止錄製並儲存".into() } else { "完成".into() };
            if let Ok(m) = std::fs::metadata(&p) {
                j.done_bytes = m.len();
            }
            j.path = Some(p);
        }
        Err(e) => {
            if cancelled {
                j.state = JobState::Cancelled;
                j.msg = "已取消".into();
            } else {
                j.state = JobState::Failed;
                j.msg = format!("{e:#}");
            }
        }
    });
}

async fn run_inner(
    job: &JobCtx,
    cand: &Candidate,
    cookies: Vec<Cookie>,
    ua: &str,
    title: &str,
    dir: &Path,
    ff: Option<&Path>,
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(dir)
        .await
        .context("無法建立下載資料夾")?;
    let http = Http::new(&cand.headers, ua, cookies)?;
    let base = sanitize(title);
    match cand.kind {
        Kind::Hls => hls(job, &http, &cand.url, None, dir, &base, ff).await,
        Kind::Dash => dash(job, &http, &cand.url, dir, &base, ff).await,
        Kind::Direct | Kind::Unknown => direct(job, &http, &cand.url, dir, &base, ff).await,
    }
}

fn guess_ext(ct: &str, url: &str) -> String {
    let map = [
        ("mp4", "mp4"), ("webm", "webm"), ("flv", "flv"), ("quicktime", "mov"),
        ("matroska", "mkv"), ("mp2t", "ts"), ("ogg", "ogv"), ("audio/mpeg", "mp3"),
        ("audio/aac", "aac"),
    ];
    for (k, e) in map {
        if ct.contains(k) {
            if k == "mp4" && ct.starts_with("audio/") {
                return "m4a".into();
            }
            return e.into();
        }
    }
    let p = url.to_ascii_lowercase();
    let p = p.split(['?', '#']).next().unwrap_or("");
    for e in ["mp4", "webm", "m4v", "mov", "mkv", "flv", "ogv", "avi", "ts", "mp3", "m4a"] {
        if p.ends_with(&format!(".{e}")) {
            return e.into();
        }
    }
    "mp4".into()
}

type ByteStream = BoxStream<'static, reqwest::Result<Bytes>>;

async fn pump(
    s: &mut ByteStream,
    file: &mut BufWriter<tokio::fs::File>,
    written: &mut u64,
    job: &JobCtx,
) -> Result<()> {
    let mut last = Instant::now();
    while let Some(c) = s.next().await {
        let c = c?;
        file.write_all(&c).await?;
        *written += c.len() as u64;
        if job.cancelled() {
            bail!("已取消");
        }
        if last.elapsed() >= Duration::from_millis(250) {
            last = Instant::now();
            let w = *written;
            job.update(|j| j.done_bytes = w);
        }
    }
    Ok(())
}

async fn direct(
    job: &JobCtx,
    http: &Http,
    url: &str,
    dir: &Path,
    base: &str,
    ff: Option<&Path>,
) -> Result<PathBuf> {
    job.msg("連線中…");
    let mut resp = http
        .get(url)
        .header(RANGE, "bytes=0-")
        .send()
        .await
        .context("連線失敗")?;
    if matches!(resp.status().as_u16(), 416 | 400 | 501) {
        resp = http.get(url).send().await.context("連線失敗")?;
    }
    let status = resp.status();
    if !status.is_success() {
        job.log(format!(
            "HTTP {} | 最終網址：{} | 帶入 Cookie：{} | Referer：{}",
            status,
            resp.url(),
            http.cookie_header(url).is_some(),
            http.headers.contains_key("referer")
        ));
        return Err(HttpStatus { url: url.to_string(), status }.into());
    }
    let ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let accept_ranges = resp
        .headers()
        .get("accept-ranges")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("bytes"))
        .unwrap_or(false);
    let resumable = status.as_u16() == 206 || accept_ranges;
    let total = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit('/').next())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .or_else(|| if status.as_u16() == 200 { resp.content_length() } else { None });
    let final_url = resp.url().to_string();
    let mut stream: ByteStream = resp.bytes_stream().boxed();

    // 先讀取開頭，判斷實際格式
    let mut head: Vec<u8> = vec![];
    let mut ended = false;
    while head.len() < 1024 {
        match stream.next().await {
            Some(Ok(b)) => head.extend_from_slice(&b),
            Some(Err(e)) => return Err(anyhow::Error::from(e).context("讀取資料失敗")),
            None => {
                ended = true;
                break;
            }
        }
    }
    let sniff = String::from_utf8_lossy(&head[..head.len().min(1024)]).to_string();
    let st = sniff.trim_start_matches('\u{feff}').trim_start();
    let stl = st.to_ascii_lowercase();

    if st.starts_with("#EXTM3U") || ct.contains("mpegurl") {
        let mut body = head;
        if !ended {
            while let Some(b) = stream.next().await {
                body.extend_from_slice(&b?);
            }
        }
        let text = String::from_utf8_lossy(&body).to_string();
        job.log("此網址實際上是 HLS 播放清單，改用 HLS 下載");
        return hls(job, http, &final_url, Some((final_url.clone(), text)), dir, base, ff).await;
    }
    if st.contains("<MPD") || ct.contains("dash+xml") {
        drop(stream);
        return dash(job, http, &final_url, dir, base, ff).await;
    }
    if ct.contains("text/html") || stl.starts_with("<!doctype") || stl.starts_with("<html") {
        bail!("這個網址回傳的是網頁 (HTML) 而不是影片。可能是網址已過期或需要登入，請在瀏覽器重新整理該頁面並播放後再試一次");
    }
    if ct.contains("json") {
        bail!("這個網址回傳的是 JSON 資料而不是影片");
    }

    let ext = guess_ext(&ct, &final_url);
    let path = unique_path(dir, base, &ext);
    let mut file = BufWriter::with_capacity(
        1 << 20,
        tokio::fs::File::create(&path)
            .await
            .with_context(|| format!("無法建立檔案 {}", path.display()))?,
    );
    file.write_all(&head).await?;
    let mut written = head.len() as u64;
    {
        let p = path.clone();
        job.update(|j| {
            j.path = Some(p);
            j.total_bytes = total;
            j.done_bytes = written;
            j.msg = "下載中".into();
        });
    }

    let mut stream_opt: Option<ByteStream> = if ended { None } else { Some(stream) };
    let mut attempts = 0u32;
    let mut last_err: Option<anyhow::Error> = None;
    loop {
        if let Some(mut s) = stream_opt.take() {
            if let Err(e) = pump(&mut s, &mut file, &mut written, job).await {
                if job.cancelled() {
                    drop(file);
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(e);
                }
                last_err = Some(e);
            }
        }
        let complete = match total {
            Some(t) => written >= t,
            None => last_err.is_none(),
        };
        if complete {
            break;
        }
        if !resumable || attempts >= 10 {
            let e = last_err.unwrap_or_else(|| anyhow!("連線提前結束"));
            return Err(e.context("下載中斷（伺服器不支援續傳或重試次數過多）"));
        }
        attempts += 1;
        job.msg(format!("連線中斷，重新連線中（第 {attempts} 次）…"));
        tokio::time::sleep(Duration::from_secs(2)).await;
        if job.cancelled() {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            bail!("已取消");
        }
        match http
            .get(&final_url)
            .header(RANGE, format!("bytes={written}-"))
            .send()
            .await
        {
            Ok(r) if r.status().as_u16() == 206 => {
                last_err = None;
                stream_opt = Some(r.bytes_stream().boxed());
                job.msg("下載中");
            }
            Ok(r) => last_err = Some(anyhow!("續傳失敗：HTTP {}", r.status())),
            Err(e) => last_err = Some(e.into()),
        }
    }
    file.flush().await?;
    Ok(path)
}

fn check_drm(pl: &MediaPlaylist) -> Result<()> {
    for s in &pl.segments {
        if let Some(k) = &s.key {
            let kf = k.keyformat.as_deref().unwrap_or("identity");
            if k.method != "AES-128" || !kf.eq_ignore_ascii_case("identity") {
                bail!(
                    "此串流使用 DRM 數位版權保護（{}），本程式不支援下載受保護的內容",
                    k.method
                );
            }
        }
    }
    Ok(())
}

fn decrypt(data: &[u8], key: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>> {
    use cbc::cipher::{block_padding::NoPadding, block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    type Dec = cbc::Decryptor<aes::Aes128>;
    let d = Dec::new_from_slices(key, iv).map_err(|_| anyhow!("解密金鑰格式錯誤"))?;
    match d.decrypt_padded_vec_mut::<Pkcs7>(data) {
        Ok(v) => Ok(v),
        Err(_) if data.len() % 16 == 0 => {
            let d = Dec::new_from_slices(key, iv).map_err(|_| anyhow!("解密金鑰格式錯誤"))?;
            d.decrypt_padded_vec_mut::<NoPadding>(data)
                .map_err(|_| anyhow!("片段解密失敗"))
        }
        Err(_) => bail!("片段解密失敗"),
    }
}

async fn fetch_segment(http: &Http, s: &Segment, keys: &HashMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    let data = http.bytes(&s.uri, s.range).await?;
    if let Some(k) = &s.key {
        if k.method == "AES-128" {
            let key = k
                .uri
                .as_ref()
                .and_then(|u| keys.get(u))
                .ok_or_else(|| anyhow!("缺少解密金鑰"))?;
            let iv = k.iv.unwrap_or_else(|| (s.seq as u128).to_be_bytes());
            return decrypt(&data, key, &iv);
        }
    }
    Ok(data)
}

async fn hls(
    job: &JobCtx,
    http: &Http,
    url: &str,
    pre: Option<(String, String)>,
    dir: &Path,
    base: &str,
    ff: Option<&Path>,
) -> Result<PathBuf> {
    job.msg("讀取播放清單…");
    let (furl, text) = match pre {
        Some(p) => p,
        None => http.text(url).await?,
    };
    let (vurl, aurl, vtext) = match m3u8::parse(&text, &furl)? {
        Playlist::Master { variants, renditions } => {
            let best = variants
                .iter()
                .max_by_key(|v| (v.pixels, v.bandwidth))
                .expect("variants not empty");
            let audio = best.audio.as_ref().and_then(|g| {
                let c: Vec<_> = renditions
                    .iter()
                    .filter(|r| r.kind.eq_ignore_ascii_case("AUDIO") && &r.group == g && r.uri.is_some())
                    .collect();
                c.iter().find(|r| r.default).or(c.first()).and_then(|r| r.uri.clone())
            });
            job.log(format!(
                "選擇最高畫質：{} ({} kbps){}",
                if best.resolution.is_empty() { "未知解析度" } else { &best.resolution },
                best.bandwidth / 1000,
                if audio.is_some() { "，音訊為獨立串流" } else { "" }
            ));
            (best.uri.clone(), audio, None)
        }
        Playlist::Media(_) => (furl.clone(), None, Some(text)),
    };

    if let Some(a) = aurl {
        let vname = format!("{base}.video");
        let aname = format!("{base}.audio");
        let (v, au) = tokio::join!(
            media(job, http, &vurl, vtext, dir, &vname, false),
            media(job, http, &a, None, dir, &aname, true)
        );
        let vpath = v?;
        let apath = match au {
            Ok(p) => p,
            Err(e) => {
                job.log(format!("音訊下載失敗（只保留影片）：{e:#}"));
                return Ok(vpath);
            }
        };
        if let Some(ff) = ff {
            job.msg("使用 ffmpeg 合併影片與音訊…");
            let out = unique_path(dir, base, "mp4");
            let args: Vec<OsString> = vec![
                "-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
                "-i".into(), vpath.clone().into(), "-i".into(), apath.clone().into(),
                "-map".into(), "0:v:0?".into(), "-map".into(), "1:a:0".into(),
                "-c".into(), "copy".into(), out.clone().into(),
            ];
            match run_ffmpeg(ff, args, job).await {
                Ok(()) => {
                    let _ = tokio::fs::remove_file(&vpath).await;
                    let _ = tokio::fs::remove_file(&apath).await;
                    return Ok(out);
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&out).await;
                    job.log(format!("合併失敗，保留分開的影片/音訊檔：{e:#}"));
                }
            }
        } else {
            job.log("影片與音訊為分開的檔案（找不到 ffmpeg.exe 無法自動合併）");
        }
        return Ok(vpath);
    }

    let path = media(job, http, &vurl, vtext, dir, base, false).await?;
    if path.extension().map(|e| e == "ts").unwrap_or(false) {
        if let Some(ff) = ff {
            job.msg("使用 ffmpeg 轉成 MP4…");
            let out = unique_path(dir, base, "mp4");
            let args: Vec<OsString> = vec![
                "-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
                "-i".into(), path.clone().into(), "-c".into(), "copy".into(), out.clone().into(),
            ];
            match run_ffmpeg(ff, args, job).await {
                Ok(()) => {
                    let _ = tokio::fs::remove_file(&path).await;
                    return Ok(out);
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&out).await;
                    job.log(format!("轉檔失敗，保留 .ts 檔：{e:#}"));
                }
            }
        }
    }
    Ok(path)
}

async fn media(
    job: &JobCtx,
    http: &Http,
    url: &str,
    pre_text: Option<String>,
    dir: &Path,
    name: &str,
    is_audio: bool,
) -> Result<PathBuf> {
    let (base_url, text) = match pre_text {
        Some(t) => (url.to_string(), t),
        None => http.text(url).await?,
    };
    let mut pl = match m3u8::parse(&text, &base_url)? {
        Playlist::Media(m) => m,
        Playlist::Master { .. } => bail!("不支援的巢狀播放清單"),
    };
    check_drm(&pl)?;
    if pl.segments.is_empty() {
        bail!("播放清單中沒有任何影片片段");
    }
    let live = !pl.endlist;
    if live {
        job.update(|j| {
            j.live = true;
        });
        job.log("偵測到直播串流：會持續錄製，按「停止錄製」結束");
    }
    let first = pl.segments[0].uri.to_ascii_lowercase();
    let fpath = first.split(['?', '#']).next().unwrap_or("").to_string();
    let ext = if pl.map.is_some() || fpath.ends_with(".m4s") || fpath.ends_with(".mp4") {
        if is_audio { "m4a" } else { "mp4" }
    } else if fpath.ends_with(".aac") {
        "aac"
    } else if fpath.ends_with(".mp3") {
        "mp3"
    } else {
        "ts"
    };
    let path = unique_path(dir, name, ext);
    let mut file = BufWriter::with_capacity(
        1 << 20,
        tokio::fs::File::create(&path)
            .await
            .with_context(|| format!("無法建立檔案 {}", path.display()))?,
    );
    if !is_audio {
        let p = path.clone();
        job.update(|j| j.path = Some(p));
    }
    if let Some((mu, mr)) = pl.map.clone() {
        let b = http.bytes(&mu, mr).await.context("下載初始化片段失敗")?;
        file.write_all(&b).await?;
    }

    let mut seen: HashSet<(String, u64)> = HashSet::new();
    let mut keys: HashMap<String, Vec<u8>> = HashMap::new();
    let mut idle_rounds = 0u32;
    let refresh_url = url.to_string();
    loop {
        let new: Vec<Segment> = pl
            .segments
            .iter()
            .filter(|s| !seen.contains(&(s.uri.clone(), s.range.map(|r| r.off).unwrap_or(0))))
            .cloned()
            .collect();
        for s in &new {
            seen.insert((s.uri.clone(), s.range.map(|r| r.off).unwrap_or(0)));
        }
        if !new.is_empty() {
            idle_rounds = 0;
            for s in &new {
                if let Some(ku) = s.key.as_ref().and_then(|k| k.uri.clone()) {
                    if !keys.contains_key(&ku) {
                        let kb = http.bytes(&ku, None).await.context("下載解密金鑰失敗")?;
                        if kb.len() != 16 {
                            bail!("解密金鑰長度不正確（{} bytes）", kb.len());
                        }
                        keys.insert(ku, kb);
                    }
                }
            }
            let n = new.len();
            job.update(|j| {
                j.total_segs += n;
                if !live {
                    j.msg = if is_audio { "下載音訊片段中".into() } else { "下載影片片段中".into() };
                }
            });
            let keys_arc = Arc::new(keys.clone());
            let mut st = stream::iter(new.into_iter())
                .map(|s| {
                    let http = http.clone();
                    let keys = keys_arc.clone();
                    async move { fetch_segment(&http, &s, &keys).await }
                })
                .buffered(8);
            while let Some(r) = st.next().await {
                let data = r?;
                file.write_all(&data).await?;
                let len = data.len() as u64;
                job.update(|j| {
                    j.done_segs += 1;
                    j.done_bytes += len;
                });
                if job.cancelled() {
                    break;
                }
            }
        } else {
            idle_rounds += 1;
        }

        if job.cancelled() {
            if live {
                break;
            }
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            bail!("已取消");
        }
        if !live || pl.endlist || idle_rounds > 6 {
            break;
        }
        // 直播：等待後重新讀取播放清單
        job.msg("直播錄製中…（按「停止錄製」結束）");
        let wait = Duration::from_secs_f64((pl.target.max(1.0) / 2.0).min(10.0));
        let t0 = Instant::now();
        while t0.elapsed() < wait && !job.cancelled() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if job.cancelled() {
            break;
        }
        match http.text(&refresh_url).await {
            Ok((u, t)) => {
                if let Ok(Playlist::Media(m)) = m3u8::parse(&t, &u) {
                    pl = m;
                }
            }
            Err(_) => idle_rounds += 1,
        }
    }
    file.flush().await?;
    Ok(path)
}

async fn dash(
    job: &JobCtx,
    http: &Http,
    url: &str,
    dir: &Path,
    base: &str,
    ff: Option<&Path>,
) -> Result<PathBuf> {
    if let Ok((_, t)) = http.text(url).await {
        if t.contains("<ContentProtection") {
            bail!("此 DASH 串流使用 DRM 數位版權保護，本程式不支援下載受保護的內容");
        }
    }
    let ff = ff.ok_or_else(|| {
        anyhow!("DASH (.mpd) 串流需要 ffmpeg：請把 ffmpeg.exe 放在本程式同一個資料夾後再試")
    })?;
    let out = unique_path(dir, base, "mp4");
    let mut hdr = String::new();
    for (k, v) in http.headers.iter() {
        if let Ok(vs) = v.to_str() {
            hdr += &format!("{}: {}\r\n", k.as_str(), vs);
        }
    }
    if let Some(c) = http.cookie_header(url) {
        hdr += &format!("Cookie: {c}\r\n");
    }
    {
        let o = out.clone();
        job.update(|j| {
            j.msg = "ffmpeg 下載中（無法顯示進度，請稍候）…".into();
            j.path = Some(o);
        });
    }
    let mut args: Vec<OsString> = vec!["-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into()];
    if !hdr.is_empty() {
        args.push("-headers".into());
        args.push(hdr.into());
    }
    args.extend([
        "-i".into(), url.into(), "-c".into(), "copy".into(), out.clone().into(),
    ]);
    if let Err(e) = run_ffmpeg(ff, args, job).await {
        let _ = tokio::fs::remove_file(&out).await;
        return Err(e);
    }
    Ok(out)
}

async fn run_ffmpeg(ff: &Path, args: Vec<OsString>, job: &JobCtx) -> Result<()> {
    let mut cmd = tokio::process::Command::new(ff);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().context("無法啟動 ffmpeg")?;
    let stderr = child.stderr.take();
    let err_task = tokio::spawn(async move {
        let mut s = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut s).await;
        }
        s
    });
    loop {
        tokio::select! {
            st = child.wait() => {
                let st = st?;
                let err = err_task.await.unwrap_or_default();
                if st.success() {
                    return Ok(());
                }
                bail!("ffmpeg 執行失敗：{}", err.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("未知錯誤"));
            }
            _ = tokio::time::sleep(Duration::from_millis(300)) => {
                if job.cancelled() {
                    let _ = child.kill().await;
                    bail!("已取消");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 啟動一律回應指定狀態的本機伺服器，執行下載並傳回工作的最終狀態。
    async fn refused(status: &'static str, kind: Kind, browser_ok: bool) -> Job {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/video.php?idt=x", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let r = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(r.as_bytes()).await;
            }
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let mut sh = Shared::new();
        sh.jobs.push(Job {
            id: 1,
            name: "t".into(),
            path: None,
            state: JobState::Running,
            msg: String::new(),
            done_bytes: 0,
            total_bytes: None,
            done_segs: 0,
            total_segs: 0,
            live: false,
            cancel: cancel.clone(),
            started: Instant::now(),
        });
        let shared = Arc::new(Mutex::new(sh));
        let job = JobCtx { id: 1, shared: shared.clone(), ctx: Default::default(), cancel };
        let cand = Candidate {
            url,
            kind,
            source: String::new(),
            mime: String::new(),
            headers: vec![],
            browser_ok,
        };
        run(job, cand, vec![], String::new(), "t".into(), std::env::temp_dir(), None).await;
        let j = shared.lock().unwrap().jobs[0].clone();
        j
    }

    #[tokio::test]
    async fn refusal_messages() {
        for kind in [Kind::Direct, Kind::Hls] {
            for st in ["401 Unauthorized", "403 Forbidden", "404 Not Found"] {
                let j = refused(st, kind, true).await;
                assert_eq!(j.state, JobState::Failed);
                assert!(j.msg.contains(st) && j.msg.contains("只能在播放器內觀看"), "{}", j.msg);

                let j = refused(st, kind, false).await;
                assert_eq!(j.state, JobState::Failed);
                assert!(j.msg.contains(st) && j.msg.contains("可能已過期"), "{}", j.msg);
            }
        }
        // 其他錯誤不應被說成網站限制
        let j = refused("500 Internal Server Error", Kind::Direct, true).await;
        assert!(j.msg.contains("500") && !j.msg.contains("播放器"), "{}", j.msg);
    }
}
