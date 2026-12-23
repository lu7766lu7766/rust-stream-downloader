use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Browser {
    Chrome,
    Edge,
}

impl Browser {
    pub fn label(&self) -> &'static str {
        match self {
            Browser::Chrome => "Google Chrome",
            Browser::Edge => "Microsoft Edge",
        }
    }
    pub fn inspect_url(&self) -> &'static str {
        match self {
            Browser::Chrome => "chrome://inspect/#remote-debugging",
            Browser::Edge => "edge://inspect/#remote-debugging",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Hls,
    Dash,
    Direct,
    Unknown,
}

impl Kind {
    pub fn label(&self) -> &'static str {
        match self {
            Kind::Hls => "HLS 串流 (m3u8)",
            Kind::Dash => "DASH 串流 (mpd)",
            Kind::Direct => "影片檔",
            Kind::Unknown => "影片來源（下載時自動判斷）",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub url: String,
    pub kind: Kind,
    pub source: String,
    pub mime: String,
    pub headers: Vec<(String, String)>,
    /// 瀏覽器本身請求這個網址時，伺服器曾成功回應。
    pub browser_ok: bool,
}

#[derive(Clone, Debug)]
pub struct TabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobState {
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub path: Option<PathBuf>,
    pub state: JobState,
    pub msg: String,
    pub done_bytes: u64,
    pub total_bytes: Option<u64>,
    pub done_segs: usize,
    pub total_segs: usize,
    pub live: bool,
    pub cancel: Arc<AtomicBool>,
    pub started: Instant,
}

#[derive(Clone)]
pub struct Shared {
    pub connected: bool,
    pub connecting: bool,
    pub status: String,
    pub tabs: Vec<TabInfo>,
    pub selected: Option<String>,
    pub scanning: bool,
    pub candidates: Vec<Candidate>,
    pub jobs: Vec<Job>,
    pub download_dir: PathBuf,
    pub log: Vec<String>,
    pub ffmpeg: Option<PathBuf>,
}

impl Shared {
    pub fn new() -> Self {
        Shared {
            connected: false,
            connecting: false,
            status: "尚未連線到瀏覽器".into(),
            tabs: vec![],
            selected: None,
            scanning: false,
            candidates: vec![],
            jobs: vec![],
            download_dir: load_dir(),
            log: vec![],
            ffmpeg: None,
        }
    }

    pub fn log(&mut self, s: impl Into<String>) {
        self.log.push(s.into());
        if self.log.len() > 500 {
            self.log.drain(0..100);
        }
    }
}

fn config_file() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("StreamGrabber").join("download_dir.txt"))
}

pub fn load_dir() -> PathBuf {
    config_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.is_dir())
        .or_else(dirs::download_dir)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn save_dir(p: &Path) {
    if let Some(f) = config_file() {
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(f, p.to_string_lossy().as_bytes());
    }
}
