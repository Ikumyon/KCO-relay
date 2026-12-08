use std::sync::Mutex;
use tray_item::TrayItem;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
};

static SINGLE_INSTANCE_MUTEX: Mutex<Option<usize>> = Mutex::new(None);
static WINDOW_RESTORE_FN: Mutex<Option<Box<dyn Fn() + Send + Sync + 'static>>> = Mutex::new(None);
const WINDOW_TITLE: &str = "KCO Relay";

/// ウィンドウ復帰用コールバックを登録
pub fn register_window_handle<F>(restore_fn: F)
where
    F: Fn() + Send + Sync + 'static,
{
    let mut guard = WINDOW_RESTORE_FN.lock().unwrap();
    *guard = Some(Box::new(restore_fn));
}

/// 二重起動を防止し、すでに起動中の場合は既存ウィンドウを復元・前面化して false を返す
pub fn ensure_single_instance() -> bool {
    let mutex_name: Vec<u16> = "Local\\KCO_Relay_SingleInstance_Mutex\0"
        .encode_utf16()
        .collect();

    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            show_main_window();
            return false;
        }
        if !handle.is_null() {
            let mut guard = SINGLE_INSTANCE_MUTEX.lock().unwrap();
            *guard = Some(handle as usize);
        }
    }
    true
}

/// ウィンドウタイトルから HWND を取得
fn find_main_window() -> HWND {
    let title: Vec<u16> = format!("{}\0", WINDOW_TITLE).encode_utf16().collect();
    unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) }
}

/// メインウィンドウを非表示にし、イベントループを維持したままタスクトレイに常駐
pub fn hide_to_tray(_window: &slint::Window) {
    let hwnd = find_main_window();
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// タスクトレイまたは二重起動検知時にメインウィンドウを表示・前面化
pub fn show_main_window() {
    let hwnd = find_main_window();
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
    let guard = WINDOW_RESTORE_FN.lock().unwrap();
    if let Some(ref f) = *guard {
        f();
    }
}

/// タスクトレイの初期化
pub struct TrayHandle {
    _tray: TrayItem,
}

pub fn setup_tray<FShow, FQuit>(
    on_show: FShow,
    on_quit: FQuit,
) -> Result<TrayHandle, Box<dyn std::error::Error>>
where
    FShow: Fn() + Send + Sync + 'static,
    FQuit: Fn() + Send + Sync + 'static,
{
    let mut tray = TrayItem::new(
        "KCO Relay",
        tray_item::IconSource::Resource("tray-default"),
    )?;

    tray.add_menu_item("表示 (Show)", on_show)?;
    tray.add_menu_item("終了 (Exit)", on_quit)?;

    Ok(TrayHandle { _tray: tray })
}
