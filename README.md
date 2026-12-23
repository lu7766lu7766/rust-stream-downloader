# StreamGrabber（串流影片下載器）

用 Rust 開發的 Windows 桌面小工具，可透過瀏覽器官方的遠端偵錯介面（Chrome DevTools Protocol）列出目前開啟的所有分頁，偵測正在播放的串流影片並下載到指定資料夾。

- **下載執行檔**：請到 [Releases](https://github.com/lu7766lu7766/rust-stream-downloader/releases) 下載 `StreamGrabber.exe`（單一獨立執行檔，可單獨複製使用，只需相依 Windows 系統 DLL）。若尚未提供，請依「四、開發者自行編譯」自行編譯
- **使用說明**：[dist/使用說明.txt](dist/使用說明.txt)
- **支援瀏覽器**：Google Chrome（預設）、Microsoft Edge

---

## 一、使用前前置作業

### 1. 必要前置：開啟瀏覽器遠端偵錯
程式需要透過瀏覽器官方允許的遠端偵錯介面讀取分頁清單、網路請求與必要的 Cookie / 標頭：

1. 在瀏覽器網址列輸入並前往：
   - **Google Chrome**：`chrome://inspect/#remote-debugging`
   - **Microsoft Edge**：`edge://inspect/#remote-debugging`
2. 勾選 **「Allow remote debugging for this browser instance」**（允許此瀏覽器的遠端偵錯）。
   - **提醒**：瀏覽器**完全關閉並重新開啟**後，這個設定可能會重設，需再勾選一次。
3. 打開 `StreamGrabber.exe` 按「**連線**」時，瀏覽器會跳出「允許遠端偵錯？」確認視窗，請按「**允許**」。

### 2. 選用前置：`ffmpeg.exe`
- **不放 `ffmpeg.exe` 也能使用**：可直接下載一般影片檔（如 `.mp4`、`.webm`）以及 HLS（`.m3u8`）串流（會存成 `.ts` 檔，一般播放器如 VLC 皆可直接播放）。
- **放了 `ffmpeg.exe` 可解鎖進階功能**：將 Windows 版 `ffmpeg.exe` 放在與 `StreamGrabber.exe` **同一個資料夾**（或加入系統 `PATH`），程式啟動時會自動偵測並啟用：
  - HLS `.ts` 下載完畢後自動無損轉存成 `.mp4`
  - 自動合併分離的影片軌與音訊軌
  - 下載 DASH（`.mpd`）串流

---

## 二、操作步驟

1. 先在瀏覽器中**登入目標網站**，並打開想下載影片的分頁。
2. 開啟 `StreamGrabber.exe`，選擇瀏覽器（Chrome / Edge）並按「**連線**」，在瀏覽器跳出的提示視窗按「**允許**」。
3. 在左側分頁清單中點選該影片分頁。
4. 按上方「**選擇資料夾…**」指定下載位置（程式會自動記住上次選擇）。
5. 在右側偵測到的影片來源清單中按「**下載**」。
   - 若清單尚未出現項目，可按「**重新掃描**」，或維持選取該分頁並到瀏覽器**重新整理頁面並按播放**，程式會即時攔截新的串流請求。
   - 介面右上角也有「**使用說明 / 前置**」按鈕可隨時檢視上述說明。

---

## 三、疑難排解與限制說明

### 常見問題
- **為什麼單純複製網址沒辦法下載（例如 `videoStand2.php?idt=...&idn=1`）？**
  - 這類動態端點可能是內嵌播放器頁面（HTML / `<iframe>`），也可能會檢查登入 Cookie、`Referer` 或短時效權杖。請先在瀏覽器登入，在程式中**維持選取該分頁**，再回到瀏覽器**重新整理並按播放**，讓程式完整攔截請求與必要的標頭。
- **偵測到 `blob:` 影片但清單沒東西怎麼辦？**
  - 代表網站使用 MSE 播放串流，真正的來源是 `.m3u8` / `.mpd` 播放清單。請維持選取該分頁，回到瀏覽器重新整理並按播放，程式會自動捕捉網路請求。
- **下載失敗或回傳 HTML 網頁？**
  - 可能是網址已過期、需要重新登入，或伺服器回應異常。請勾選介面下方的「**顯示記錄**」查看詳細狀態與錯誤訊息。
- **瀏覽器能播放，下載卻顯示 HTTP 401 / 403 / 404？**
  - 程式已帶入該分頁的 Cookie、`Referer` 與 `User-Agent`。若仍被拒絕，網站可能限制只能在自家播放器內觀看（例如一次性或短效網址），重新整理或重新掃描通常也無法解決。本程式不支援下載這類影片，也不會繞過限制；如需離線觀看，請洽網站客服。
- **按「連線」失敗或找不到瀏覽器？**
  - 請確認已在 `chrome://inspect/#remote-debugging`（或 Edge 對應網址）勾選允許遠端偵錯，且瀏覽器重開後有重新勾選，並在彈窗按下「允許」。

### 不支援項目
- **受 DRM 數位版權保護的串流**（例如 Widevine、FairPlay、PlayReady，常見於 Netflix、Disney+ 等付費平台）**不支援下載**。
- **限制只能在網站播放器內觀看的影片**（例如使用一次性或短效網址）**不支援下載**。
- 本程式不會繞過網站存取控制或版權保護機制，請僅用於下載您有權保存的內容。

---

## 四、開發者自行編譯前置與指令（Windows）

若要從原始碼自行編譯，需準備以下工具（建議放在純英文 ASCII 路徑下，以避免 MinGW 工具在含中文使用者路徑中失敗）：

1. **Rust 工具鏈**：`x86_64-pc-windows-gnu`（例如安裝於 `C:\rust\rustup`、`C:\rust\cargo`）
2. **MinGW-w64（WinLibs POSIX + MSVCRT）**：補足 `rust-mingw` 內建 `dlltool.exe` 缺少 `as.exe` 的問題（例如解壓縮至 `C:\rust\winlibs\mingw64\bin`）
3. **ASCII 建置路徑**：本專案的 `.cargo/config.toml` 已設定 `target-dir = "C:\\rustbuild\\stream_grabber"`、靜態連結（`link-self-contained=yes`）並指定 `dlltool` 路徑。

在 PowerShell 中編譯 release 版本：

```powershell
$env:RUSTUP_HOME = "C:\rust\rustup"
$env:CARGO_HOME  = "C:\rust\cargo"
$env:PATH        = "C:\rust\cargo\bin;C:\rust\winlibs\mingw64\bin;$env:PATH"
cargo build --release
```

編譯產物位於 `C:\rustbuild\stream_grabber\release\stream_grabber.exe`。
