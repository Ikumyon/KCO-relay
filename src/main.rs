#![cfg_attr(windows, windows_subsystem = "windows")]

mod platform;

use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    http::StatusCode,
    response::sse::{Event, KeepAlive, Sse},
    routing::{get, post},
    Json, Router,
};
use chrono::{Local, Utc};
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tower_http::cors::CorsLayer;

slint::include_modules!();

const SETTINGS_FILE: &str = "settings.json";
const MAX_UI_LOG_BYTES: usize = 12_000;
const TRIMMED_UI_LOG_BYTES: usize = 9_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn setting_value(self) -> i32 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    pub fn from_setting_value(value: i32) -> Self {
        match value {
            1 => Self::Light,
            2 => Self::Dark,
            _ => Self::System,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    #[default]
    Chrome,
    MediaPlayer,
}

impl InputSource {
    pub fn setting_value(self) -> i32 {
        match self {
            Self::Chrome => 0,
            Self::MediaPlayer => 1,
        }
    }

    pub fn from_setting_value(value: i32) -> Self {
        match value {
            1 => Self::MediaPlayer,
            _ => Self::Chrome,
        }
    }

    pub fn label(self, input_port: u16) -> String {
        match self {
            Self::Chrome => format!("Chrome ({})", input_port),
            Self::MediaPlayer => "メディアプレイヤー".to_string(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppSettings {
    pub theme_mode: ThemeMode,
    pub input_port: u16,
    pub output_port: u16,
    pub start_minimized_to_tray: bool,
    pub input_source: InputSource,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::System,
            input_port: 5000,
            output_port: 5001,
            start_minimized_to_tray: false,
            input_source: InputSource::Chrome,
        }
    }
}

impl AppSettings {
    pub fn load() -> Self {
        let settings = fs::read_to_string(SETTINGS_FILE)
            .ok()
            .and_then(|content| serde_json::from_str::<Self>(&content).ok())
            .unwrap_or_default();

        #[cfg(not(windows))]
        let settings = Self {
            input_source: InputSource::Chrome,
            ..settings
        };

        settings
    }

    pub fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        let json_str = serde_json::to_string_pretty(self)?;
        fs::write(SETTINGS_FILE, json_str)?;
        Ok(())
    }
}

pub fn validate_ports(input_str: &str, output_str: &str) -> Result<(u16, u16), String> {
    let input_port: u16 = input_str
        .trim()
        .parse()
        .map_err(|_| "Input ポートは 1〜65535 の数値で指定してください。".to_string())?;
    let output_port: u16 = output_str
        .trim()
        .parse()
        .map_err(|_| "Output ポートは 1〜65535 の数値で指定してください。".to_string())?;

    if input_port == 0 || output_port == 0 {
        return Err("ポート番号は 1 以上を指定してください。".to_string());
    }
    if input_port == output_port {
        return Err("Input ポートと Output ポートは異なる番号を指定してください。".to_string());
    }
    Ok((input_port, output_port))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowPlayingData {
    #[serde(default = "default_schema")]
    pub schema: String,
    #[serde(default = "default_ts")]
    pub ts: i64,
    pub title: String,
}

fn default_schema() -> String {
    "nowplaying.v1".to_string()
}

fn default_ts() -> i64 {
    Utc::now().timestamp_millis()
}

#[derive(Default)]
struct PlaybackState {
    source: InputSource,
    current: Option<NowPlayingData>,
    last_chrome: Option<NowPlayingData>,
    last_player: Option<NowPlayingData>,
    last_player_raw: Option<String>,
}

impl PlaybackState {
    fn with_source(source: InputSource) -> Self {
        Self {
            source,
            ..Self::default()
        }
    }

    fn accept_post(&mut self, payload: NowPlayingData) -> Option<NowPlayingData> {
        self.last_chrome = Some(payload.clone());
        if self.source == InputSource::Chrome {
            self.current = Some(payload.clone());
            Some(payload)
        } else {
            None
        }
    }

    #[allow(dead_code)]
    fn update_player_title(&mut self, title: Option<String>) -> Option<Option<NowPlayingData>> {
        if self.last_player_raw == title {
            return None;
        }
        self.last_player_raw = title.clone();
        let next = title.map(|t| NowPlayingData {
            schema: default_schema(),
            ts: default_ts(),
            title: t,
        });
        self.last_player = next.clone();

        if self.source == InputSource::MediaPlayer {
            self.current = next.clone();
            Some(next)
        } else {
            None
        }
    }

    fn set_source(&mut self, source: InputSource) -> Option<Option<NowPlayingData>> {
        if self.source == source {
            return None;
        }
        self.source = source;
        let next = match source {
            InputSource::Chrome => self.last_chrome.clone(),
            InputSource::MediaPlayer => self.last_player.clone(),
        };
        self.current = next.clone();
        Some(next)
    }
}

#[derive(Clone)]
pub struct AppState {
    playback: Arc<Mutex<PlaybackState>>,
    tx: broadcast::Sender<NowPlayingData>,
    latest_tx: watch::Sender<Option<NowPlayingData>>,
    ui_handle: slint::Weak<AppWindow>,
    input_port: Arc<AtomicU16>,
}

impl AppState {
    fn accept_post(&self, payload: NowPlayingData) {
        let mut playback = self.playback.lock().unwrap();
        if let Some(active) = playback.accept_post(payload) {
            self.publish_update(InputSource::Chrome, Some(active));
        }
    }

    #[cfg(windows)]
    fn update_player_title(&self, title: Option<String>) {
        let mut playback = self.playback.lock().unwrap();
        if let Some(active) = playback.update_player_title(title) {
            self.publish_update(InputSource::MediaPlayer, active);
        }
    }

    fn switch_source(&self, source: InputSource) {
        let mut playback = self.playback.lock().unwrap();
        if let Some(active) = playback.set_source(source) {
            self.publish_update(source, active);
        }
    }

    fn publish_update(&self, source: InputSource, payload: Option<NowPlayingData>) {
        let port = self.input_port.load(Ordering::Relaxed);
        let source_label = source.label(port);
        let handle = self.ui_handle.clone();
        let _ = self.latest_tx.send(payload.clone());

        match payload {
            Some(data) => {
                let _ = self.tx.send(data.clone());
                let now = Local::now();
                let updated_text = now.format("%Y/%m/%d %H:%M:%S").to_string();
                let ts_text = data.ts.to_string();
                let log_line = format!(
                    "[{}] タイトル更新 ({}): {}\n",
                    now.format("%H:%M:%S"),
                    match source {
                        InputSource::Chrome => "Chrome",
                        InputSource::MediaPlayer => "Player",
                    },
                    data.title,
                );
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = handle.upgrade() {
                        ui.set_current_source_label(source_label.into());
                        ui.set_schema_text(data.schema.into());
                        ui.set_updated_text(updated_text.into());
                        ui.set_ts_text(ts_text.into());
                        append_ui_log(&ui, &log_line);
                        ui.set_current_title(data.title.into());
                    }
                });
            }
            None => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = handle.upgrade() {
                        ui.set_current_source_label(source_label.into());
                        ui.set_schema_text("-".into());
                        ui.set_updated_text("-".into());
                        ui.set_ts_text("-".into());
                        ui.set_current_title("待機中...".into());
                    }
                });
            }
        }
    }
}

struct ServerHandles {
    input_task: Option<JoinHandle<()>>,
    output_task: Option<JoinHandle<()>>,
    input_port: u16,
    output_port: u16,
}

impl ServerHandles {
    fn new() -> Self {
        Self {
            input_task: None,
            output_task: None,
            input_port: 0,
            output_port: 0,
        }
    }

    fn restart<FLog>(
        &mut self,
        rt_handle: &Handle,
        input_port: u16,
        output_port: u16,
        state: &AppState,
        ui_handle: &slint::Weak<AppWindow>,
        append_log: &FLog,
    ) where
        FLog: Fn(&str) + Clone + Send + Sync + 'static,
    {
        if let Some(handle) = self.input_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.output_task.take() {
            handle.abort();
        }

        self.input_port = input_port;
        self.output_port = output_port;
        state.input_port.store(input_port, Ordering::Relaxed);

        // Input サーバー
        let state_in = state.clone();
        let log_in = append_log.clone();
        let ui_in = ui_handle.clone();
        let _ = slint::invoke_from_event_loop({
            let ui_in = ui_in.clone();
            move || {
                if let Some(ui) = ui_in.upgrade() {
                    ui.set_active_input_port(input_port as i32);
                    ui.set_status_in(format!("{}: Input (起動中)", input_port).into());
                    ui.set_status_in_color(slint::Color::from_rgb_u8(234, 179, 8));
                }
            }
        });

        self.input_task = Some(rt_handle.spawn(async move {
            let app = Router::new()
                .route("/update", post(handle_update))
                .layer(CorsLayer::permissive())
                .with_state(state_in);

            let addr = format!("127.0.0.1:{}", input_port);
            match tokio::net::TcpListener::bind(&addr).await {
                Ok(listener) => {
                    log_in(&format!("Inputサーバー開始: Port {}", input_port));
                    let h = ui_in.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = h.upgrade() {
                            ui.set_status_in(format!("{}: Input (実行中)", input_port).into());
                            ui.set_status_in_color(slint::Color::from_rgb_u8(22, 163, 74));
                        }
                    });
                    if let Err(e) = axum::serve(listener, app).await {
                        log_in(&format!("Inputサーバーエラー: {}", e));
                    }
                }
                Err(e) => {
                    log_in(&format!("Inputサーバーポートバインド失敗 ({}): {}", input_port, e));
                    let h = ui_in.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = h.upgrade() {
                            ui.set_status_in(format!("{}: Input (エラー)", input_port).into());
                            ui.set_status_in_color(slint::Color::from_rgb_u8(220, 38, 38));
                        }
                    });
                }
            }
        }));

        // Output サーバー
        let state_out = state.clone();
        let log_out = append_log.clone();
        let ui_out = ui_handle.clone();
        let _ = slint::invoke_from_event_loop({
            let ui_out = ui_out.clone();
            move || {
                if let Some(ui) = ui_out.upgrade() {
                    ui.set_status_out(format!("{}: Output (起動中)", output_port).into());
                    ui.set_status_out_color(slint::Color::from_rgb_u8(234, 179, 8));
                }
            }
        });

        self.output_task = Some(rt_handle.spawn(async move {
            let app = Router::new()
                .route("/sse", get(handle_sse))
                .layer(CorsLayer::permissive())
                .with_state(state_out);

            let addr = format!("127.0.0.1:{}", output_port);
            match tokio::net::TcpListener::bind(&addr).await {
                Ok(listener) => {
                    log_out(&format!("Outputサーバー開始: Port {}", output_port));
                    let h = ui_out.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = h.upgrade() {
                            ui.set_status_out(format!("{}: Output (実行中)", output_port).into());
                            ui.set_status_out_color(slint::Color::from_rgb_u8(22, 163, 74));
                        }
                    });
                    if let Err(e) = axum::serve(listener, app).await {
                        log_out(&format!("Outputサーバーエラー: {}", e));
                    }
                }
                Err(e) => {
                    log_out(&format!(
                        "Outputサーバーポートバインド失敗 ({}): {}",
                        output_port, e
                    ));
                    let h = ui_out.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = h.upgrade() {
                            ui.set_status_out(format!("{}: Output (エラー)", output_port).into());
                            ui.set_status_out_color(slint::Color::from_rgb_u8(220, 38, 38));
                        }
                    });
                }
            }
        }));
    }
}

fn append_ui_log(ui: &AppWindow, line: &str) {
    let mut current = ui.get_log_text().to_string();
    current.push_str(line);
    if current.len() > MAX_UI_LOG_BYTES {
        let mut offset = current.len() - TRIMMED_UI_LOG_BYTES;
        while !current.is_char_boundary(offset) {
            offset += 1;
        }
        current.drain(..offset);
    }
    ui.set_log_text(current.into());
}

fn populate_settings_form(ui: &AppWindow, settings: &AppSettings) {
    ui.set_edit_theme_mode(settings.theme_mode.setting_value());
    ui.set_edit_input_port(settings.input_port.to_string().into());
    ui.set_edit_output_port(settings.output_port.to_string().into());
    ui.set_edit_start_minimized(settings.start_minimized_to_tray);
    ui.set_settings_error("".into());
}

#[cfg(windows)]
fn sync_media_monitor(
    task: &mut Option<JoinHandle<()>>,
    source: InputSource,
    rt_handle: &Handle,
    state: &AppState,
) {
    match source {
        InputSource::MediaPlayer => {
            if task.is_none() {
                let state = state.clone();
                *task = Some(rt_handle.spawn(platform::media_player::monitor(move |title| {
                    state.update_player_title(title);
                })));
            }
        }
        InputSource::Chrome => {
            if let Some(handle) = task.take() {
                handle.abort();
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if !platform::ensure_single_instance() {
        return Ok(());
    }

    // バックグラウンド I/O・監視用のマルチコア Tokio ランタイムを分離
    let worker_threads = 2;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .thread_name("kco-relay-worker")
        .enable_all()
        .build()?;
    let rt_handle = runtime.handle().clone();

    let main_window = AppWindow::new()?;
    let ui_handle = main_window.as_weak();

    // 「×」ボタンでアプリ終了（トレイ格納は専用ボタンのみ）
    main_window.window().on_close_requested(|| {
        std::process::exit(0);
    });

    // ウィンドウ復帰処理の登録
    let h_restore = ui_handle.clone();
    platform::register_window_handle(move || {
        let h = h_restore.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = h.upgrade() {
                ui.window().set_minimized(false);
                let _ = ui.show();
            }
        });
    });

    let settings = AppSettings::load();
    let saved_settings = Rc::new(RefCell::new(settings.clone()));

    // 初期テーマ・UI設定の反映
    main_window.invoke_apply_theme_mode(settings.theme_mode.setting_value());
    main_window.set_player_supported(cfg!(windows));
    main_window.set_input_source(settings.input_source.setting_value());
    main_window.set_active_input_port(settings.input_port as i32);
    main_window.set_current_source_label(settings.input_source.label(settings.input_port).into());
    populate_settings_form(&main_window, &settings);

    // UIログ追記ヘルパー
    let append_log = {
        let handle = ui_handle.clone();
        move |msg: &str| {
            let time_str = Local::now().format("%H:%M:%S").to_string();
            let log_line = format!("[{}] {}\n", time_str, msg);
            let handle = handle.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = handle.upgrade() {
                    append_ui_log(&ui, &log_line);
                }
            });
        }
    };

    append_log(&format!(
        "KCO Relay (Slint 1.19 Fluent / Software / {} workers) 起動中...",
        worker_threads
    ));
    append_log(&format!(
        "入力ソース: {}",
        settings.input_source.label(settings.input_port)
    ));

    let (tx, _rx) = broadcast::channel::<NowPlayingData>(100);
    let (latest_tx, _latest_rx) = watch::channel::<Option<NowPlayingData>>(None);
    let playback = PlaybackState::with_source(settings.input_source);
    let state = AppState {
        playback: Arc::new(Mutex::new(playback)),
        tx: tx.clone(),
        latest_tx,
        ui_handle: ui_handle.clone(),
        input_port: Arc::new(AtomicU16::new(settings.input_port)),
    };

    #[cfg(windows)]
    let media_monitor = Rc::new(RefCell::new(None::<JoinHandle<()>>));
    #[cfg(windows)]
    sync_media_monitor(
        &mut media_monitor.borrow_mut(),
        settings.input_source,
        &rt_handle,
        &state,
    );

    let servers = Rc::new(RefCell::new(ServerHandles::new()));
    servers.borrow_mut().restart(
        &rt_handle,
        settings.input_port,
        settings.output_port,
        &state,
        &ui_handle,
        &append_log,
    );

    // タスクトレイ初期化
    let _tray = platform::setup_tray(
        move || {
            platform::show_main_window();
        },
        move || {
            std::process::exit(0);
        },
    )?;

    // --- UI コールバック設定 ---
    let h_tray = ui_handle.clone();
    main_window.on_minimize_to_tray(move || {
        if let Some(ui) = h_tray.upgrade() {
            platform::hide_to_tray(ui.window());
        }
    });

    let h_clear = ui_handle.clone();
    main_window.on_clear_log(move || {
        if let Some(ui) = h_clear.upgrade() {
            ui.set_log_text("".into());
        }
    });

    // 入力ソース切替
    let h_src = ui_handle.clone();
    let state_src = state.clone();
    let settings_src = saved_settings.clone();
    let log_src = append_log.clone();
    #[cfg(windows)]
    let media_monitor_src = media_monitor.clone();
    #[cfg(windows)]
    let rt_src = rt_handle.clone();
    main_window.on_select_input_source(move |src_val| {
        #[cfg(not(windows))]
        let requested = {
            let _ = src_val;
            InputSource::Chrome
        };
        #[cfg(windows)]
        let requested = InputSource::from_setting_value(src_val);

        if let Some(ui) = h_src.upgrade() {
            ui.set_input_source(requested.setting_value());
        }
        state_src.switch_source(requested);
        #[cfg(windows)]
        sync_media_monitor(
            &mut media_monitor_src.borrow_mut(),
            requested,
            &rt_src,
            &state_src,
        );

        let mut cfg = settings_src.borrow_mut();
        if cfg.input_source != requested {
            cfg.input_source = requested;
            let label = requested.label(cfg.input_port);
            if let Err(e) = cfg.save() {
                log_src(&format!("設定保存に失敗: {}", e));
            } else {
                log_src(&format!("入力ソースを切り替えました: {}", label));
            }
        }
    });

    // 設定画面を開く
    let h_open = ui_handle.clone();
    let settings_open = saved_settings.clone();
    main_window.on_open_settings(move || {
        if let Some(ui) = h_open.upgrade() {
            populate_settings_form(&ui, &settings_open.borrow());
            ui.set_show_settings(true);
        }
    });

    // 設定画面を閉じる（キャンセル / 戻る）
    let h_close = ui_handle.clone();
    let settings_close = saved_settings.clone();
    main_window.on_close_settings(move || {
        if let Some(ui) = h_close.upgrade() {
            populate_settings_form(&ui, &settings_close.borrow());
            ui.set_show_settings(false);
        }
    });

    // 設定保存
    let h_save = ui_handle.clone();
    let settings_save = saved_settings.clone();
    let servers_save = servers.clone();
    let state_save = state.clone();
    let log_save = append_log.clone();
    let rt_save = rt_handle.clone();
    main_window.on_save_settings(move |theme_val, in_str, out_str, start_min| {
        let Some(ui) = h_save.upgrade() else {
            return;
        };

        let (input_port, output_port) = match validate_ports(&in_str, &out_str) {
            Ok(ports) => ports,
            Err(msg) => {
                ui.set_settings_error(msg.into());
                return;
            }
        };

        let current_source = settings_save.borrow().input_source;
        let ports_changed = {
            let s = settings_save.borrow();
            s.input_port != input_port || s.output_port != output_port
        };

        let new_settings = AppSettings {
            theme_mode: ThemeMode::from_setting_value(theme_val),
            input_port,
            output_port,
            start_minimized_to_tray: start_min,
            input_source: current_source,
        };

        if let Err(e) = new_settings.save() {
            log_save(&format!("設定の保存に失敗: {}", e));
            ui.set_settings_error(
                "設定を保存できませんでした。保存先の権限を確認してください。".into(),
            );
            return;
        }

        *settings_save.borrow_mut() = new_settings.clone();
        ui.invoke_apply_theme_mode(new_settings.theme_mode.setting_value());
        ui.set_current_source_label(new_settings.input_source.label(input_port).into());
        ui.set_settings_error("".into());
        ui.set_show_settings(false);

        log_save(&format!(
            "設定を保存しました (Input: {}, Output: {}, 起動時トレイ格納: {})",
            input_port,
            output_port,
            if start_min { "ON" } else { "OFF" }
        ));

        if ports_changed {
            servers_save
                .borrow_mut()
                .restart(&rt_save, input_port, output_port, &state_save, &h_save, &log_save);
        }
    });

    if !settings.start_minimized_to_tray {
        main_window.show()?;
    } else {
        append_log("トレイ最小化モードで起動しました");
    }

    slint::run_event_loop_until_quit()?;
    Ok(())
}

// POST /update ハンドラ
async fn handle_update(
    axum::extract::State(state): axum::extract::State<AppState>,
    Json(payload): Json<NowPlayingData>,
) -> (StatusCode, Json<serde_json::Value>) {
    if payload.title.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "タイトルが空です"})),
        );
    }

    state.accept_post(payload);

    (StatusCode::OK, Json(serde_json::json!({"status": "ok"})))
}

// GET /sse ハンドラ
async fn handle_sse(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>> {
    let mut rx = state.tx.subscribe();
    let initial_data = state.latest_tx.borrow().clone();

    let stream = async_stream::stream! {
        if let Some(data) = initial_data {
            if let Ok(json_str) = serde_json::to_string(&data) {
                yield Ok(Event::default().event("nowplaying").data(json_str));
            }
        }

        while let Ok(data) = rx.recv().await {
            if let Ok(json_str) = serde_json::to_string(&data) {
                yield Ok(Event::default().event("nowplaying").data(json_str));
            }
        }
    };

    Sse::new(stream).keep_alive(KeepAlive::default().interval(Duration::from_secs(15)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(title: &str) -> NowPlayingData {
        NowPlayingData {
            title: title.into(),
            schema: default_schema(),
            ts: 1,
        }
    }

    #[test]
    fn switching_between_chrome_and_media_player_restores_cached_titles() {
        let mut playback = PlaybackState::with_source(InputSource::Chrome);

        // Chrome 選択中は POST が採用され、Player の更新はキャッシュのみ
        assert_eq!(playback.accept_post(post("chrome track")).unwrap().title, "chrome track");
        assert!(playback.update_player_title(Some("player track".into())).is_none());
        assert_eq!(playback.current.as_ref().unwrap().title, "chrome track");

        // メディアプレイヤーへ切り替え -> Player の最新キャッシュが即時反映
        let switched_to_player = playback.set_source(InputSource::MediaPlayer).unwrap();
        assert_eq!(switched_to_player.unwrap().title, "player track");

        // Player 選択中は POST はキャッシュのみ、Player 変更が即時反映
        assert!(playback.accept_post(post("chrome track 2")).is_none());
        let next_player = playback
            .update_player_title(Some("player track 2".into()))
            .unwrap();
        assert_eq!(next_player.unwrap().title, "player track 2");

        // Player が停止したら待機状態(None)に戻る
        assert_eq!(playback.update_player_title(None), Some(None));
        assert!(playback.current.is_none());

        // Chrome へ戻す -> 最新の Chrome キャッシュが復帰
        let switched_to_chrome = playback.set_source(InputSource::Chrome).unwrap();
        assert_eq!(switched_to_chrome.unwrap().title, "chrome track 2");
    }

    #[test]
    fn port_validation_rejects_invalid_and_duplicate_ports() {
        assert_eq!(validate_ports("5000", "5001"), Ok((5000, 5001)));
        assert!(validate_ports("0", "5001").is_err());
        assert!(validate_ports("5000", "5000").is_err());
        assert!(validate_ports("70000", "5001").is_err());
        assert!(validate_ports("abc", "5001").is_err());
    }
}
