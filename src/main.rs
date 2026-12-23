#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cdp;
mod download;
mod engine;
mod m3u8;
mod state;

use eframe::egui::{self, Color32, RichText};
use engine::Cmd;
use state::*;
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

enum Action {
    Connect,
    RefreshTabs,
    Select(String),
    Rescan,
    Download(usize),
    PickDir,
    OpenDir(PathBuf),
    Reveal(PathBuf),
    Cancel(u64),
    ClearDone,
}

struct App {
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::UnboundedSender<Cmd>,
    browser: Browser,
    show_log: bool,
    show_help: bool,
    _rt: tokio::runtime::Runtime,
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    for name in ["msjh.ttc", "msjh.ttf", "mingliu.ttc", "msyh.ttc", "simsun.ttc"] {
        let p = Path::new(&windir).join("Fonts").join(name);
        if let Ok(bytes) = std::fs::read(&p) {
            fonts
                .font_data
                .insert("cjk".into(), egui::FontData::from_owned(bytes));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".into());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".into());
            break;
        }
    }
    ctx.set_fonts(fonts);
    ctx.set_visuals(egui::Visuals::light());
    let mut style = (*ctx.style()).clone();
    for (_, f) in style.text_styles.iter_mut() {
        f.size *= 1.15;
    }
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    ctx.set_style(style);
}

fn fmt_bytes(b: u64) -> String {
    let f = b as f64;
    if f >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GB", f / 1024.0 / 1024.0 / 1024.0)
    } else if f >= 1024.0 * 1024.0 {
        format!("{:.1} MB", f / 1024.0 / 1024.0)
    } else if f >= 1024.0 {
        format!("{:.0} KB", f / 1024.0)
    } else {
        format!("{b} B")
    }
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() > n {
        format!("{}…", s.chars().take(n).collect::<String>())
    } else {
        s.to_string()
    }
}

fn kind_color(k: Kind) -> Color32 {
    match k {
        Kind::Hls => Color32::from_rgb(0, 110, 200),
        Kind::Dash => Color32::from_rgb(130, 60, 180),
        Kind::Direct => Color32::from_rgb(0, 140, 70),
        Kind::Unknown => Color32::from_rgb(190, 110, 0),
    }
}

fn open_dir(p: &Path) {
    let _ = std::process::Command::new("explorer").arg(p).spawn();
}

fn reveal(p: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", p.display()))
            .spawn();
    }
    #[cfg(not(windows))]
    {
        if let Some(d) = p.parent() {
            open_dir(d);
        }
    }
}

fn job_row(ui: &mut egui::Ui, j: &Job, actions: &mut Vec<Action>) {
    ui.horizontal(|ui| {
        let (txt, col) = match j.state {
            JobState::Running => (if j.live { "錄製中" } else { "下載中" }, Color32::from_rgb(0, 110, 200)),
            JobState::Done => ("完成", Color32::from_rgb(0, 140, 70)),
            JobState::Failed => ("失敗", Color32::from_rgb(200, 30, 30)),
            JobState::Cancelled => ("已取消", Color32::GRAY),
        };
        ui.label(RichText::new(txt).color(col).strong());
        ui.label(trunc(&j.name, 60));
        if j.state == JobState::Running {
            let b = if j.live { "停止錄製" } else { "取消" };
            if ui.small_button(b).clicked() {
                actions.push(Action::Cancel(j.id));
            }
        }
        if j.state == JobState::Done {
            if let Some(p) = &j.path {
                if ui.small_button("在資料夾中顯示").clicked() {
                    actions.push(Action::Reveal(p.clone()));
                }
            }
        }
    });
    match j.state {
        JobState::Running => {
            let secs = j.started.elapsed().as_secs_f64().max(0.5);
            let speed = fmt_bytes((j.done_bytes as f64 / secs) as u64);
            let detail = if j.total_segs > 0 {
                format!(
                    "{} / {} 片段 · {} · {}/s",
                    j.done_segs,
                    j.total_segs,
                    fmt_bytes(j.done_bytes),
                    speed
                )
            } else {
                format!(
                    "{} / {} · {}/s",
                    fmt_bytes(j.done_bytes),
                    j.total_bytes.map(fmt_bytes).unwrap_or_else(|| "?".into()),
                    speed
                )
            };
            let frac = if j.total_segs > 0 {
                Some(j.done_segs as f32 / j.total_segs as f32)
            } else {
                j.total_bytes
                    .filter(|t| *t > 0)
                    .map(|t| j.done_bytes as f32 / t as f32)
            };
            match frac {
                Some(f) if !j.live => {
                    ui.add(egui::ProgressBar::new(f.clamp(0.0, 1.0)).text(detail));
                }
                _ => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(detail);
                    });
                }
            }
            if !j.msg.is_empty() {
                ui.label(RichText::new(&j.msg).small().weak());
            }
        }
        JobState::Done => {
            if let Some(p) = &j.path {
                ui.label(
                    RichText::new(format!("{} · 已儲存：{}", fmt_bytes(j.done_bytes), p.display()))
                        .small(),
                );
            }
        }
        JobState::Failed => {
            ui.label(RichText::new(&j.msg).small().color(Color32::from_rgb(200, 30, 30)));
        }
        JobState::Cancelled => {}
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let snap = self.shared.lock().unwrap().clone();
        let mut actions: Vec<Action> = vec![];

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new("串流影片下載器").strong());
                ui.separator();
                ui.label("瀏覽器：");
                egui::ComboBox::from_id_salt("browser")
                    .selected_text(self.browser.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.browser, Browser::Chrome, Browser::Chrome.label());
                        ui.selectable_value(&mut self.browser, Browser::Edge, Browser::Edge.label());
                    });
                let label = if snap.connected { "重新連線" } else { "連線" };
                if ui
                    .add_enabled(!snap.connecting, egui::Button::new(RichText::new(label).strong()))
                    .clicked()
                {
                    actions.push(Action::Connect);
                }
                if snap.connecting {
                    ui.spinner();
                }
                ui.separator();
                if ui.button("使用說明 / 前置").clicked() {
                    self.show_help = !self.show_help;
                }
            });
            let col = if snap.connected {
                Color32::from_rgb(0, 130, 60)
            } else {
                Color32::from_rgb(170, 90, 0)
            };
            ui.label(RichText::new(&snap.status).color(col));

            if !snap.connected {
                ui.group(|ui| {
                    ui.label(RichText::new("第一次使用請先完成設定：").strong());
                    ui.horizontal(|ui| {
                        ui.label(format!("1. 在 {} 的網址列輸入", self.browser.label()));
                        ui.code(self.browser.inspect_url());
                        if ui.small_button("複製網址").clicked() {
                            ctx.copy_text(self.browser.inspect_url().to_string());
                        }
                    });
                    ui.label("2. 勾選「Allow remote debugging for this browser instance」（允許此瀏覽器的遠端偵錯；瀏覽器完全關閉重開後需重新勾選）");
                    ui.label("3. 回到本程式按「連線」，瀏覽器跳出「允許遠端偵錯？」視窗時按「允許」");
                    ui.label(
                        RichText::new("4. 若目標影片是動態串流 / MSE (blob:)，請先在左側選取該分頁，再回到瀏覽器重新整理頁面並按播放，讓程式攔截請求")
                            .small()
                            .weak(),
                    );
                });
            }

            ui.horizontal(|ui| {
                ui.label("下載資料夾：");
                ui.monospace(snap.download_dir.display().to_string());
                if ui.button("選擇資料夾…").clicked() {
                    actions.push(Action::PickDir);
                }
                if ui.button("開啟").clicked() {
                    actions.push(Action::OpenDir(snap.download_dir.clone()));
                }
            });
            match &snap.ffmpeg {
                Some(p) => {
                    ui.label(
                        RichText::new(format!("已找到 ffmpeg（{}）：下載完會自動轉成 MP4，並支援 DASH 串流", p.display()))
                            .small()
                            .color(Color32::from_rgb(0, 130, 60)),
                    );
                }
                None => {
                    ui.label(
                        RichText::new("未找到 ffmpeg.exe（選用）：HLS 影片會存成 .ts 檔（一般播放器都能播）。把 ffmpeg.exe 放在本程式旁邊即可自動轉成 MP4、合併音訊並支援 DASH。")
                            .small()
                            .weak(),
                    );
                }
            }
            ui.add_space(4.0);
        });

        egui::TopBottomPanel::bottom("jobs")
            .resizable(true)
            .default_height(210.0)
            .min_height(120.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.strong("下載清單");
                    if ui.small_button("清除已結束的項目").clicked() {
                        actions.push(Action::ClearDone);
                    }
                    ui.checkbox(&mut self.show_log, "顯示記錄");
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("jobs")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if snap.jobs.is_empty() {
                            ui.weak("尚無下載");
                        }
                        for j in &snap.jobs {
                            job_row(ui, j, &mut actions);
                            ui.separator();
                        }
                    });
            });

        egui::SidePanel::left("tabs")
            .resizable(true)
            .default_width(380.0)
            .min_width(250.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.strong(format!("瀏覽器分頁（{}）", snap.tabs.len()));
                    if ui.add_enabled(snap.connected, egui::Button::new("重新整理")).clicked() {
                        actions.push(Action::RefreshTabs);
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("tabs")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if !snap.connected {
                            ui.weak("尚未連線");
                        }
                        for t in &snap.tabs {
                            let sel = snap.selected.as_deref() == Some(t.id.as_str());
                            let title = if t.title.is_empty() { &t.url } else { &t.title };
                            let r = ui
                                .add(egui::SelectableLabel::new(sel, RichText::new(trunc(title, 50)).strong()))
                                .on_hover_text(format!("{}\n{}", t.title, t.url));
                            if r.clicked() {
                                actions.push(Action::Select(t.id.clone()));
                            }
                            ui.add(egui::Label::new(RichText::new(trunc(&t.url, 80)).small().weak()).truncate());
                            ui.add_space(2.0);
                        }
                    });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            let sel_tab = snap
                .selected
                .as_ref()
                .and_then(|id| snap.tabs.iter().find(|t| &t.id == id));
            match sel_tab {
                None => {
                    ui.add_space(30.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("← 從左邊選擇一個正在播放影片的分頁").size(18.0).weak());
                    });
                }
                Some(t) => {
                    ui.label(RichText::new(trunc(&t.title, 90)).size(18.0).strong());
                    ui.add(egui::Label::new(RichText::new(&t.url).small().weak()).truncate());
                    ui.horizontal(|ui| {
                        if ui.button("重新掃描").clicked() {
                            actions.push(Action::Rescan);
                        }
                        if snap.scanning {
                            ui.spinner();
                            ui.label("分析中…");
                        }
                    });
                    ui.label(
                        RichText::new("提示：若沒有找到影片，請在該分頁按播放或重新整理頁面，程式會自動偵測新的串流。清單中通常第一個 HLS (m3u8) 就是主要影片。")
                            .small()
                            .weak(),
                    );
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("cands")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if snap.candidates.is_empty() {
                                ui.weak("尚未找到影片來源");
                            }
                            for (i, c) in snap.candidates.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    if ui.button(RichText::new("下載").strong()).clicked() {
                                        actions.push(Action::Download(i));
                                    }
                                    ui.label(RichText::new(c.kind.label()).strong().color(kind_color(c.kind)));
                                    ui.label(RichText::new(&c.source).small().weak());
                                    if !c.mime.is_empty() {
                                        ui.label(RichText::new(&c.mime).small().weak());
                                    }
                                    if ui.small_button("複製網址").clicked() {
                                        ctx.copy_text(c.url.clone());
                                    }
                                });
                                ui.add(egui::Label::new(RichText::new(&c.url).small().monospace()).truncate())
                                    .on_hover_text(&c.url);
                                ui.separator();
                            }
                        });
                }
            }
        });

        if self.show_help {
            let mut open = true;
            egui::Window::new("使用說明與前置作業")
                .open(&mut open)
                .default_size([620.0, 480.0])
                .resizable(true)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("help")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.label(RichText::new("一、前置準備（必要）").strong());
                            ui.label("本程式透過瀏覽器官方的遠端偵錯介面讀取分頁清單、網路請求與必要的 Cookie / 標頭。");
                            ui.horizontal(|ui| {
                                ui.label("• Chrome 網址列開啟：");
                                ui.code("chrome://inspect/#remote-debugging");
                                if ui.small_button("複製網址").clicked() {
                                    ctx.copy_text("chrome://inspect/#remote-debugging".to_string());
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("• Edge 網址列開啟：");
                                ui.code("edge://inspect/#remote-debugging");
                                if ui.small_button("複製網址").clicked() {
                                    ctx.copy_text("edge://inspect/#remote-debugging".to_string());
                                }
                            });
                            ui.label("• 勾選「Allow remote debugging for this browser instance」（允許此瀏覽器的遠端偵錯）。");
                            ui.label("• 注意：瀏覽器完全關閉後重新開啟，這個勾選可能會重設，需再勾選一次。");
                            ui.label("• 在本程式按「連線」時，瀏覽器會跳出「允許遠端偵錯？」詢問視窗，請按「允許」。");

                            ui.add_space(10.0);
                            ui.separator();
                            ui.label(RichText::new("二、下載步驟與動態串流提示").strong());
                            ui.label("1. 先在瀏覽器中登入目標網站，並開啟要下載的影片分頁。");
                            ui.label("2. 回到本程式按「連線」，接著在左側分頁清單選取該分頁。");
                            ui.label("3. 按「選擇資料夾…」指定存檔位置（程式會自動記住上次選擇）。");
                            ui.label("4. 若右側還沒出現影片來源，或網址是動態 PHP / MSE (blob:) 串流，請維持選取該分頁的狀態，回到瀏覽器重新整理該頁面並按播放，讓程式完整攔截載入時的網路請求。");
                            ui.label("5. 在右側清單點選偵測到的來源並按「下載」（通常 HLS / m3u8 或影片檔即為主要影片）。");
                            ui.label(
                                RichText::new("提示：若下載失敗，可勾選下方「顯示記錄」查看實際偵測到的網址與錯誤訊息。")
                                    .small()
                                    .weak(),
                            );

                            ui.add_space(10.0);
                            ui.separator();
                            ui.label(RichText::new("三、選用前置：ffmpeg.exe").strong());
                            ui.label("• 不安裝 ffmpeg.exe 也能直接下載一般 MP4 / 影片檔與 HLS 串流（HLS 會存成 .ts 檔，VLC 等播放器皆可直接播放）。");
                            ui.label("• 若希望 HLS 自動無損轉存為 .mp4、自動合併分離的影音軌，或下載 DASH（.mpd）串流，請取得 Windows 版 ffmpeg.exe，並放在與 StreamGrabber.exe 同一個資料夾（或加入系統 PATH）。");

                            ui.add_space(10.0);
                            ui.separator();
                            ui.label(RichText::new("四、不支援項目").strong());
                            ui.label("• 受 DRM 數位版權保護（如 Widevine、FairPlay、PlayReady）的串流內容不支援下載。");
                            ui.label("• 限制只能在網站播放器內觀看的影片（例如一次性或短效網址）不支援下載。常見情況是瀏覽器能播放，但下載時顯示 HTTP 401 / 403 / 404；重新掃描通常也無法解決，如需離線觀看請洽網站客服。");
                            ui.label("• 本程式僅供下載你有權保存的影音內容，不會繞過權限或版權保護機制。");
                        });
                });
            if !open {
                self.show_help = false;
            }
        }

        if self.show_log {
            let mut open = true;
            egui::Window::new("記錄")
                .open(&mut open)
                .default_size([700.0, 350.0])
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("log")
                        .stick_to_bottom(true)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for l in &snap.log {
                                ui.add(egui::Label::new(RichText::new(l).small().monospace()).wrap());
                            }
                        });
                });
            if !open {
                self.show_log = false;
            }
        }

        for a in actions {
            match a {
                Action::Connect => {
                    let _ = self.tx.send(Cmd::Connect(self.browser));
                }
                Action::RefreshTabs => {
                    let _ = self.tx.send(Cmd::RefreshTabs);
                }
                Action::Select(id) => {
                    let _ = self.tx.send(Cmd::Select(id));
                }
                Action::Rescan => {
                    let _ = self.tx.send(Cmd::Rescan);
                }
                Action::Download(i) => {
                    let _ = self.tx.send(Cmd::Download(i));
                }
                Action::PickDir => {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title("選擇下載資料夾")
                        .set_directory(&snap.download_dir)
                        .pick_folder()
                    {
                        save_dir(&p);
                        self.shared.lock().unwrap().download_dir = p;
                    }
                }
                Action::OpenDir(p) => {
                    let _ = std::fs::create_dir_all(&p);
                    open_dir(&p);
                }
                Action::Reveal(p) => reveal(&p),
                Action::Cancel(id) => {
                    if let Some(j) = snap.jobs.iter().find(|j| j.id == id) {
                        j.cancel.store(true, Ordering::Relaxed);
                    }
                }
                Action::ClearDone => {
                    self.shared
                        .lock()
                        .unwrap()
                        .jobs
                        .retain(|j| j.state == JobState::Running);
                }
            }
        }

        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    async fn wait_for<T>(shared: &Arc<Mutex<Shared>>, secs: u64, what: &str, f: impl Fn(&Shared) -> Option<T>) -> T {
        let t0 = Instant::now();
        loop {
            if let Some(v) = f(&shared.lock().unwrap()) {
                return v;
            }
            if t0.elapsed().as_secs() > secs {
                let s = shared.lock().unwrap();
                panic!("timeout waiting for {what}; status={} log={:#?}", s.status, s.log);
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// 端對端測試：真實 Chrome（獨立設定檔）能取得影片，但伺服器對播放器以外的請求回 404。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn e2e_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    let (st, ct, body) = if req.starts_with("get /page") {
                        let js = "setInterval(()=>{v.src='/video.php?idt=x';v.load()},500)";
                        ("200 OK", "text/html", format!("<title>REFUSED</title><video id=v></video><script>{js}</script>"))
                    } else if req.starts_with("get /video.php") && req.contains("sec-fetch-dest: video") {
                        ("200 OK", "video/mp4", "x".repeat(4096))
                    } else {
                        ("404 Not Found", "text/plain", String::new())
                    };
                    let head = format!(
                        "HTTP/1.1 {st}\r\nContent-Type: {ct}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(format!("{head}{body}").as_bytes()).await;
                });
            }
        });

        let profile = std::env::temp_dir().join(format!("sg_e2e_{}", std::process::id()));
        std::fs::create_dir_all(&profile).unwrap();
        let chrome = std::env::var("SG_CHROME")
            .unwrap_or_else(|_| "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe".into());
        let _child = tokio::process::Command::new(chrome)
            .args(["--headless=new", "--no-first-run", "--remote-debugging-port=0"])
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg(format!("{base}/page"))
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let t0 = Instant::now();
        let ws = loop {
            let s = std::fs::read_to_string(profile.join("DevToolsActivePort")).unwrap_or_default();
            if let Some((port, path)) = s.split_once('\n') {
                break format!("ws://127.0.0.1:{}{}", port.trim(), path.trim());
            }
            assert!(t0.elapsed().as_secs() < 20, "Chrome 沒有啟動");
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        std::env::set_var("SG_TEST_WS", ws);

        let shared = Arc::new(Mutex::new(Shared::new()));
        shared.lock().unwrap().download_dir = profile.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(engine::run(shared.clone(), rx, egui::Context::default()));
        tx.send(Cmd::Connect(Browser::Chrome)).unwrap();
        let id = wait_for(&shared, 20, "tab", |s| {
            s.tabs.iter().find(|t| t.title == "REFUSED").map(|t| t.id.clone())
        })
        .await;
        tx.send(Cmd::Select(id)).unwrap();
        let idx = wait_for(&shared, 20, "browser_ok", |s| {
            s.candidates.iter().position(|c| c.url.contains("video.php") && c.browser_ok)
        })
        .await;
        tx.send(Cmd::Download(idx)).unwrap();
        let job = wait_for(&shared, 20, "job", |s| {
            s.jobs.first().filter(|j| j.state != JobState::Running).cloned()
        })
        .await;
        println!("{}", job.msg);
        assert_eq!(job.state, JobState::Failed);
        assert!(job.msg.contains("404") && job.msg.contains("只能在播放器內觀看"), "{}", job.msg);
    }

    /// 端對端測試：需要測試伺服器 (port 8765) 與以 --remote-debugging-port=9222 啟動的 Chrome。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn e2e() {
        let dir = PathBuf::from(std::env::var("SG_TEST_DIR").expect("SG_TEST_DIR"));
        let shared = Arc::new(Mutex::new(Shared::new()));
        shared.lock().unwrap().download_dir = dir.join("out");
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(engine::run(shared.clone(), rx, egui::Context::default()));
        tx.send(Cmd::Connect(Browser::Chrome)).unwrap();
        wait_for(&shared, 30, "connect", |s| s.connected.then_some(())).await;

        for (title_part, url_part, expected) in [
            ("PHP", "videoStand2.php", "expected_mp4.bin"),
            ("HLS", "master.m3u8", "expected_hls.bin"),
        ] {
            let id = wait_for(&shared, 30, "tab", |s| {
                s.tabs.iter().find(|t| t.title.contains(title_part)).map(|t| t.id.clone())
            })
            .await;
            tx.send(Cmd::Select(id)).unwrap();
            let idx = wait_for(&shared, 30, url_part, |s| {
                s.candidates.iter().position(|c| c.url.contains(url_part))
            })
            .await;
            let before = shared.lock().unwrap().jobs.len();
            tx.send(Cmd::Download(idx)).unwrap();
            let job = wait_for(&shared, 60, "job", |s| {
                (s.jobs.len() > before && s.jobs[0].state != JobState::Running).then(|| s.jobs[0].clone())
            })
            .await;
            assert_eq!(job.state, JobState::Done, "job failed: {}", job.msg);
            let got = std::fs::read(job.path.as_ref().unwrap()).unwrap();
            let want = std::fs::read(dir.join(expected)).unwrap();
            assert!(got == want, "{title_part}: content mismatch ({} vs {} bytes)", got.len(), want.len());
            println!("OK {title_part}: {} -> {}", url_part, job.path.unwrap().display());
        }
    }
}

fn main() -> eframe::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("無法建立 tokio runtime");
    let shared = Arc::new(Mutex::new(Shared::new()));
    shared.lock().unwrap().ffmpeg = download::find_ffmpeg();
    let (tx, rx) = mpsc::unbounded_channel();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("串流影片下載器")
            .with_inner_size([1150.0, 780.0])
            .with_min_inner_size([820.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "StreamGrabber",
        options,
        Box::new(move |cc| {
            setup_fonts(&cc.egui_ctx);
            rt.spawn(engine::run(shared.clone(), rx, cc.egui_ctx.clone()));
            Ok(Box::new(App {
                shared,
                tx,
                browser: Browser::Chrome,
                show_log: false,
                show_help: false,
                _rt: rt,
            }))
        }),
    )
}
