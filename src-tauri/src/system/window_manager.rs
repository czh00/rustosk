use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use tauri::{Emitter, LogicalSize, PhysicalPosition, Position, Size, WebviewWindow};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, FindWindowW, GetWindowLongPtrW, IsWindowVisible, SetPropW, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, GWLP_WNDPROC, GWL_EXSTYLE, GWL_STYLE, HTBOTTOM, HTBOTTOMLEFT,
    HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    HWND_TOPMOST, MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE,
    SW_SHOWNOACTIVATE, SW_SHOWNORMAL, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_SYSCOMMAND,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    GetAncestor, GA_ROOT, GetWindowThreadProcessId, GetForegroundWindow, GetPropW,
};
const WM_EXITSIZEMOVE: u32 = 0x0232;
const WM_NCLBUTTONDBLCLK: u32 = 0x00A3;
const SC_MOVE: usize = 0xF010;
const SC_SIZE: usize = 0xF000;
const SC_MAXIMIZE: usize = 0xF030;
use windows::core::PCWSTR;
use windows::Win32::UI::Shell::ShellExecuteW;
use crate::system::input_detector::{update_osk_state, get_process_name, get_window_class};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use chrono::Local;



static CACHED_HWND: AtomicIsize = AtomicIsize::new(0);
pub static IS_PINNED: AtomicBool = AtomicBool::new(true);
pub static IS_MANUALLY_HIDDEN: AtomicBool = AtomicBool::new(false);
static PREV_WNDPROC: AtomicIsize = AtomicIsize::new(0);
pub static IS_DYNAMIC_DISPLAY: AtomicBool = AtomicBool::new(false);
pub static IS_TEMPORARY_NOT_TOPMOST: AtomicBool = AtomicBool::new(false);
static TARGET_ASPECT_RATIO: AtomicU64 = AtomicU64::new(0); // Bits of f64
static IS_MACRO_RUNNING: AtomicBool = AtomicBool::new(false);
static MACRO_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
pub static IS_RECORDING: AtomicBool = AtomicBool::new(false);
pub static IS_FOCUS_LOCKED: AtomicBool = AtomicBool::new(false);
pub static IS_AVOIDING: AtomicBool = AtomicBool::new(false);
static OUR_PID: AtomicIsize = AtomicIsize::new(0);
static LAST_FOCUS_TIME: AtomicU64 = AtomicU64::new(0);
static IS_POINTER_DOWN: AtomicBool = AtomicBool::new(false);
static ACTIVE_POINTER_ID: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
static IS_MOUSE_TRACKING: AtomicBool = AtomicBool::new(false);

lazy_static::lazy_static! {
    static ref KNOWN_HWNDS: Mutex<HashSet<isize>> = Mutex::new(HashSet::new());
    static ref USER_MANUAL_POS: Mutex<Option<(i32, i32)>> = Mutex::new(None);
    static ref PRE_AVOIDANCE_POS: Mutex<Option<(i32, i32)>> = Mutex::new(None);
    static ref CACHED_WINDOW: Mutex<Option<WebviewWindow>> = Mutex::new(None);
    static ref LAST_MOVE_XY: Mutex<(i32, i32)> = Mutex::new((i32::MIN, i32::MIN));
}

#[repr(C)]
struct TrackMouseEvent {
    cb_size: u32,
    dw_flags: u32,
    hwnd_track: *mut std::ffi::c_void,
    dw_hover_time: u32,
}

#[link(name = "user32")]
extern "system" {
    fn EnumChildWindows(
        hwnd_parent: *mut std::ffi::c_void,
        lp_enum_func: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32,
        lparam: isize,
    ) -> i32;
    fn EnableWindow(hwnd: *mut std::ffi::c_void, b_enable: i32) -> i32;
    fn SetCapture(hwnd: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    fn ReleaseCapture() -> i32;
    fn ScreenToClient(hwnd: *mut std::ffi::c_void, lp_point: *mut POINT) -> i32;
    fn TrackMouseEvent(lp_event_track: *mut TrackMouseEvent) -> i32;
}

unsafe extern "system" fn disable_child_proc(
    child: *mut std::ffi::c_void,
    our_pid_lparam: isize,
) -> i32 {
    let mut pid = 0u32;
    GetWindowThreadProcessId(HWND(child), Some(&mut pid));
    if pid as isize == our_pid_lparam {
        EnableWindow(child, 0);
    }
    1
}

/// 停用主視窗內層 WebView2 子視窗的原生輸入，防止 WebView2 繞過 WS_EX_NOACTIVATE 搶奪焦點，
/// 並改由外層 WS_EX_NOACTIVATE 視窗接收滑鼠與觸控訊息後轉發至前端。
pub fn disable_webview_children(hwnd: HWND) {
    let our_pid = OUR_PID.load(Ordering::SeqCst);
    if hwnd.0.is_null() || our_pid == 0 {
        return;
    }
    unsafe {
        let _ = EnumChildWindows(hwnd.0, disable_child_proc, our_pid);
    }
}

fn emit_osk_pointer(kind: &str, x: i32, y: i32, pointer_type: &str) {
    let win = if let Ok(guard) = CACHED_WINDOW.lock() {
        guard.as_ref().cloned()
    } else {
        None
    };
    if let Some(win) = win {
        let _ = win.emit(
            "osk_pointer",
            serde_json::json!({
                "kind": kind,
                "x": x,
                "y": y,
                "pointerType": pointer_type
            }),
        );
    }
}

fn hit_test_resize_dir(hwnd: HWND, x: i32, y: i32) -> Option<(isize, &'static str)> {
    unsafe {
        let mut rect = RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect);

        let border = 10;
        let corner = 20;

        let is_left = x < rect.left + border;
        let is_right = x >= rect.right - border;
        let is_top = y < rect.top + border;
        let is_bottom = y >= rect.bottom - border;

        let is_top_corner = y < rect.top + corner;
        let is_bottom_corner = y >= rect.bottom - corner;
        let is_left_corner = x < rect.left + corner;
        let is_right_corner = x >= rect.right - corner;

        if is_top_corner && is_left_corner {
            return Some((HTTOPLEFT as isize, "topleft"));
        }
        if is_top_corner && is_right_corner {
            return Some((HTTOPRIGHT as isize, "topright"));
        }
        if is_bottom_corner && is_left_corner {
            return Some((HTBOTTOMLEFT as isize, "bottomleft"));
        }
        if is_bottom_corner && is_right_corner {
            return Some((HTBOTTOMRIGHT as isize, "bottomright"));
        }
        if is_left {
            return Some((HTLEFT as isize, "left"));
        }
        if is_right {
            return Some((HTRIGHT as isize, "right"));
        }
        if is_top {
            return Some((HTTOP as isize, "top"));
        }
        if is_bottom {
            return Some((HTBOTTOM as isize, "bottom"));
        }
        None
    }
}

#[tauri::command]
pub fn init_noactivate_shield(window: WebviewWindow) {
    if window.label() != "main" {
        return;
    }
    if let Ok(mut guard) = CACHED_WINDOW.lock() {
        *guard = Some(window.clone());
    }
    if let Ok(handle) = window.hwnd() {
        let hwnd = HWND(handle.0 as _);
        ensure_noactivate_exstyle(hwnd);
        disable_webview_children(hwnd);
    }
}

pub fn ensure_noactivate_exstyle(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let desired = ((ex_style & !(0x00040000isize)) // 清除 WS_EX_APPWINDOW
            | WS_EX_NOACTIVATE.0 as isize
            | WS_EX_TOOLWINDOW.0 as isize
            | WS_EX_TOPMOST.0 as isize) as isize;
        if desired != ex_style {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOACTIVATE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED,
            );
        }
    }
}

#[tauri::command]
pub fn start_manual_drag(window: WebviewWindow) {
    if window.label() != "main" {
        return;
    }
    if let Ok(handle) = window.hwnd() {
        start_manual_interaction(HWND(handle.0 as _), None);
    }
}

pub fn is_search_or_start_window(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let proc_name = get_process_name(hwnd).to_lowercase();
        let class_name = get_window_class(hwnd);
        proc_name == "searchhost.exe"
            || proc_name == "startmenuexperiencehost.exe"
            || (proc_name == "explorer.exe" && class_name == "Windows.UI.Core.CoreWindow")
    }
}

pub fn restore_avoidance_position() {
    let hwnd_ptr = CACHED_HWND.load(Ordering::Relaxed);
    if hwnd_ptr != 0 {
        restore_to_saved_pos(HWND(hwnd_ptr as _));
    }
}

pub fn restore_to_saved_pos(hwnd: HWND) {
    unsafe {
        IS_AVOIDING.store(false, Ordering::Relaxed);
        let restore_pos = {
            if let Ok(mut pre) = PRE_AVOIDANCE_POS.lock() {
                pre.take()
            } else {
                None
            }
        }.or_else(|| {
            if let Ok(manual) = USER_MANUAL_POS.lock() {
                *manual
            } else {
                None
            }
        });

        if let Some((rx, ry)) = restore_pos {
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                rx,
                ry,
                0,
                0,
                SWP_NOSIZE
                    | SWP_NOACTIVATE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
            );
            keep_hwnd_in_screen(hwnd);
        }
    }
}

pub fn save_user_manual_position(hwnd: HWND) {
    if IS_AVOIDING.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let mut rect = RECT::default();
        if windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect).is_ok() {
            if let Ok(mut pos) = USER_MANUAL_POS.lock() {
                *pos = Some((rect.left, rect.top));
            }
        }
    }
}

#[tauri::command]
pub fn is_avoiding() -> bool {
    IS_AVOIDING.load(Ordering::Relaxed)
}

#[tauri::command]
pub fn open_sos(window: WebviewWindow) {
    let original_pinned = IS_PINNED.load(Ordering::Relaxed);

    // 1. 設定鎖定模式與隱藏本體
    IS_PINNED.store(true, Ordering::Relaxed);
    IS_MANUALLY_HIDDEN.store(true, Ordering::Relaxed);

    // 2. 同步 UI 事件
    let _ = window.emit("backend_pin_updated", true);

    // 3. 執行隱藏並觸發顯示偵測
    std::thread::spawn(|| {
        update_osk_state();
    });

    // 4. 啟動系統 osk.exe
    unsafe {
        let path: Vec<u16> = "osk.exe\0".encode_utf16().collect();
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let _ = ShellExecuteW(
            HWND::default(),
            PCWSTR(operation.as_ptr()),
            PCWSTR(path.as_ptr()),
            PCWSTR(std::ptr::null()),
            PCWSTR(std::ptr::null()),
            SW_SHOWNORMAL,
        );
    }

    // 5. 啟動背景執行緒監控 osk.exe
    std::thread::spawn(move || {
        // 等待一下確保 osk.exe 視窗有機會出現
        std::thread::sleep(std::time::Duration::from_millis(1500));

        let class_name: Vec<u16> = "OSKMainClass\0".encode_utf16().collect();

        // 輪詢直到 OSK 視窗消失
        loop {
            let hwnd =
                unsafe { FindWindowW(PCWSTR(class_name.as_ptr()), PCWSTR(std::ptr::null())) }
                    .unwrap_or(HWND::default());

            if hwnd.0.is_null() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }

        // 恢復原始狀態
        IS_MANUALLY_HIDDEN.store(false, Ordering::Relaxed);
        IS_PINNED.store(original_pinned, Ordering::Relaxed);
        let _ = window.emit("backend_pin_updated", original_pinned);
        update_osk_state();
    });
}

#[tauri::command]
pub fn set_pinned(pinned: bool) {
    IS_PINNED.store(pinned, Ordering::Relaxed);
    if pinned {
        // 開啟固定模式時，自動解除手動隱藏狀態並恢復避讓前位置
        IS_MANUALLY_HIDDEN.store(false, Ordering::Relaxed);
        restore_avoidance_position();
    }
    std::thread::spawn(|| {
        update_osk_state();
    });
}

#[tauri::command]
pub fn set_manually_hidden(hidden: bool) {
    IS_MANUALLY_HIDDEN.store(hidden, Ordering::Relaxed);
    std::thread::spawn(|| {
        update_osk_state();
    });
}

#[tauri::command]
pub fn reset_config() -> Result<(), String> {
    let path = get_config_path();
    if path.exists() {
        // 建立備份檔名: osk_YYMMDDHHMMSS.ini
        let timestamp = Local::now().format("%y%m%d%H%M%S").to_string();
        let backup_path = path.with_file_name(format!("osk_{}.ini", timestamp));
        
        // 將現有的 osk.ini 改名為備份檔 (達到重置效果並保留備份)
        fs::rename(&path, backup_path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn set_dynamic_display(enabled: bool) {
    IS_DYNAMIC_DISPLAY.store(enabled, Ordering::Relaxed);
    std::thread::spawn(|| {
        update_osk_state();
    });
}

#[tauri::command]
pub fn set_topmost(enabled: bool) {
    IS_TEMPORARY_NOT_TOPMOST.store(!enabled, Ordering::Relaxed);
    std::thread::spawn(|| {
        update_osk_state();
    });
}

#[tauri::command]
pub fn set_recording_mode(enabled: bool) {
    let was_recording = IS_RECORDING.swap(enabled, Ordering::SeqCst);
    
    // 開啟錄製時，強制鎖定焦點狀態
    IS_FOCUS_LOCKED.store(enabled, Ordering::SeqCst);
    
    if enabled && !was_recording {
        OUR_PID.store(unsafe { windows::Win32::System::Threading::GetCurrentProcessId() } as isize, Ordering::SeqCst);
        
        // 錄製模式防護：若本程式為前景，暫時移交焦點以允許攔截系統快捷鍵 (如 Alt+Tab)
        // 這樣 Windows 就不會因保護前景視窗而導致底層 Hook 被繞過

        unsafe {
            let fg_hwnd = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
            let mut pid = 0;
            windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(fg_hwnd, Some(&mut pid));
            if pid == (OUR_PID.load(Ordering::SeqCst) as u32) {
                // 移交焦點給桌面
                let desktop = windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow();
                let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(desktop);
            }
        }
    }
}

pub fn is_app_focused() -> bool {
    // 如果焦點被鎖定（正在錄製中），直接認定為擁有焦點
    if IS_FOCUS_LOCKED.load(Ordering::SeqCst) {
        return true;
    }

    unsafe {
        let hwnd = GetForegroundWindow();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        if !hwnd.0.is_null() {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            
            let root_hwnd = GetAncestor(hwnd, GA_ROOT);
            let mut root_pid = 0;
            GetWindowThreadProcessId(root_hwnd, Some(&mut root_pid));
            
            let our_pid = OUR_PID.load(Ordering::SeqCst) as u32;
            
            let is_known = if let Ok(hwnds) = KNOWN_HWNDS.lock() {
                hwnds.contains(&(hwnd.0 as isize)) || hwnds.contains(&(root_hwnd.0 as isize))
            } else {
                false
            };

            if pid == our_pid || root_pid == our_pid || is_known {
                LAST_FOCUS_TIME.store(now, Ordering::SeqCst);
                return true;
            }

            // 檢查視窗屬性作為最後手段
            let prop_name: Vec<u16> = "IS_RUSTOSK_WINDOW\0".encode_utf16().collect();
            let pcwstr = PCWSTR::from_raw(prop_name.as_ptr());
            if !GetPropW(hwnd, pcwstr).0.is_null() || !GetPropW(root_hwnd, pcwstr).0.is_null() {
                LAST_FOCUS_TIME.store(now, Ordering::SeqCst);
                return true;
            }
        }

        // 緩衝機制：如果 500ms 內曾經獲得焦點，仍認定為焦點中
        let last_focus = LAST_FOCUS_TIME.load(Ordering::SeqCst);
        if last_focus > 0 && now - last_focus < 500 {
            return true;
        }

        false
    }
}


#[tauri::command]
pub fn resize_window(window: WebviewWindow, width: f64, height: f64) {
    let _ = window.set_size(Size::Logical(LogicalSize::new(width, height)));
}

// 手動拖曳與縮放的共用邏輯
fn start_manual_interaction(hwnd: HWND, direction: Option<&'static str>) {
    let hwnd_ptr = hwnd.0 as isize;
    std::thread::spawn(move || {
        let hwnd = windows::Win32::Foundation::HWND(hwnd_ptr as _);
        unsafe {
            let mut start_pt = POINT::default();
            if GetCursorPos(&mut start_pt).is_err() {
                return;
            }

            let mut start_rect = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut start_rect);

            let ratio_bits = TARGET_ASPECT_RATIO.load(Ordering::Relaxed);
            let ratio = if ratio_bits != 0 {
                Some(f64::from_bits(ratio_bits))
            } else {
                Some(2.38)
            };

            let offset_x = start_pt.x - start_rect.left;
            let offset_y = start_pt.y - start_rect.top;

            std::thread::sleep(std::time::Duration::from_millis(10));
            loop {
                // 檢查左鍵或觸控指標是否仍按下
                let lbutton_down = GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 != 0;
                if !lbutton_down && !IS_POINTER_DOWN.load(Ordering::Relaxed) {
                    break;
                }

                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    if let Some(dir) = direction {
                        let mut new_rect = start_rect;
                        let dx = pt.x - start_pt.x;
                        let dy = pt.y - start_pt.y;

                        match dir {
                            "left" => {
                                new_rect.left += dx;
                            }
                            "right" => {
                                new_rect.right += dx;
                            }
                            "top" => {
                                new_rect.top += dy;
                            }
                            "bottom" => {
                                new_rect.bottom += dy;
                            }
                            "topleft" => {
                                new_rect.left += dx;
                                new_rect.top += dy;
                            }
                            "topright" => {
                                new_rect.right += dx;
                                new_rect.top += dy;
                            }
                            "bottomleft" => {
                                new_rect.left += dx;
                                new_rect.bottom += dy;
                            }
                            "bottomright" => {
                                new_rect.right += dx;
                                new_rect.bottom += dy;
                            }
                            _ => {}
                        }

                        let mut width = (new_rect.right - new_rect.left) as f64;
                        let mut height = (new_rect.bottom - new_rect.top) as f64;

                        if let Some(r) = ratio {
                            match dir {
                                "left" | "right" | "bottomleft" | "bottomright" | "topleft"
                                | "topright" => {
                                    height = width / r;
                                    if dir.contains("top") {
                                        new_rect.top = new_rect.bottom - height as i32;
                                    } else {
                                        new_rect.bottom = new_rect.top + height as i32;
                                    }
                                }
                                "top" | "bottom" => {
                                    width = height * r;
                                    new_rect.right = new_rect.left + width as i32;
                                }
                                _ => {}
                            }
                        }

                        let _ = SetWindowPos(
                            hwnd,
                            HWND::default(),
                            new_rect.left,
                            new_rect.top,
                            new_rect.right - new_rect.left,
                            new_rect.bottom - new_rect.top,
                            SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    } else {
                        let _ = SetWindowPos(
                            hwnd,
                            HWND::default(),
                            pt.x - offset_x,
                            pt.y - offset_y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            keep_hwnd_in_screen(hwnd);
            save_user_manual_position(hwnd);
        }
    });
}

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SWP_NOZORDER};

#[tauri::command]
pub fn start_poll_drag(_window: WebviewWindow, _pointer_id: u32) {
    // 此 API 保留以維持與前端舊版本之相容性。
    // 目前實際的視窗拖曳行為已由底層 Windows 訊息處理常式 (WndProc) 中的 WM_NCHITTEST 原生接管，
    // 以達到零延遲且無邊框之流暢拖拽體驗。
}

#[tauri::command]
pub fn start_poll_resize(_window: WebviewWindow, _direction: String, _pointer_id: u32) {
    // 此 API 保留以維持與前端舊版本之相容性。
    // 目前實際的視窗縮放與邊緣拉伸行為已由底層 Windows 訊息處理常式 (WndProc) 中的 WM_NCHITTEST 原生接管，
    // 配合 aspect ratio 計算，提供高可靠度且不產生畫面鬼影框的原生拉伸體驗。
}

#[tauri::command]
pub fn stop_macro() {
    MACRO_STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[tauri::command]
pub fn force_exit() {
    std::process::exit(0);
}

#[tauri::command]
pub fn execute_app(window: tauri::WebviewWindow, cmd: String, start_vk: Option<u16>) {
    let _ = std::thread::spawn(move || {
        // 判定是否為巨集格式 (0xXX, wXXXX, ...)
        if cmd.contains(',') && (cmd.contains("0x") || cmd.contains(",w") || cmd.contains(",l")) {
            // 防止巨集重複執行衝突
            if IS_MACRO_RUNNING.swap(true, Ordering::SeqCst) {
                return;
            }
            MACRO_STOP_REQUESTED.store(false, Ordering::SeqCst);

            let _ = window.emit("macro_status", "🎬 開始執行巨集");
            if let Some(vk) = start_vk {
                let _ = window.emit("macro_loop_status", serde_json::json!({ "active": true, "vk": vk }));
            }

            // 強制清理修飾鍵
            crate::system::keyboard_simulator::release_all_modifiers();

            // 給予焦點穩定時間
            std::thread::sleep(std::time::Duration::from_millis(10));

            let parts: Vec<String> = cmd.split(',').map(|s| s.trim().to_string()).collect();
            
            // 解析指令與循環
            let mut resolved_parts = Vec::new();
            let mut is_infinite = false;

            for (index, p) in parts.iter().enumerate() {
                let p_lower = p.to_lowercase();
                if p_lower.starts_with('l') {
                    if p_lower == "l" {
                        if index == parts.len() - 1 {
                            is_infinite = true;
                        } else {
                            continue;
                        }
                    } else if let Ok(num) = p_lower[1..].parse::<u32>() {
                        if num > 1 {
                            let current_batch = resolved_parts.clone();
                            for _ in 0..(num - 1) {
                                resolved_parts.extend(current_batch.clone());
                            }
                        }
                    }
                } else {
                    resolved_parts.push(p.clone());
                }
            }

            let mut current_iteration = 0;
            loop {
                if MACRO_STOP_REQUESTED.load(Ordering::SeqCst) {
                    let _ = window.emit("macro_status", "🛑 巨集已手動中斷");
                    break;
                }

                if !is_infinite && current_iteration >= 1 {
                    break;
                }

                let total_parts = resolved_parts.len();
                for (index, p) in resolved_parts.iter().enumerate() {
                    if MACRO_STOP_REQUESTED.load(Ordering::SeqCst) {
                        break;
                    }

                    let iter_info = if is_infinite {
                        format!(" (無限循環: 第 {} 次)", current_iteration + 1)
                    } else {
                        "".to_string()
                    };

                    let progress = format!("🔄 進度: {}/{}{}", index + 1, total_parts, iter_info);
                    let _ = window.emit("macro_status", &progress);

                    let p_lower = p.to_lowercase();
                    if p_lower.contains('+') || p_lower.starts_with("0x") {
                        let keys: Vec<u16> = p_lower.split('+')
                            .filter_map(|s| {
                                let s = s.trim();
                                if s.starts_with("0x") {
                                    u16::from_str_radix(&s[2..], 16).ok()
                                } else {
                                    None
                                }
                            })
                            .collect();
                        
                        if !keys.is_empty() {
                            for &k in &keys {
                                crate::system::keyboard_simulator::simulate_key_native(k, false);
                            }
                            std::thread::sleep(std::time::Duration::from_millis(30));
                            for &k in keys.iter().rev() {
                                crate::system::keyboard_simulator::simulate_key_native(k, true);
                            }
                        }
                    } else if p_lower.starts_with('w') {
                        if let Ok(ms) = p_lower[1..].parse::<u64>() {
                            let actual_ms = ms.saturating_sub(30);
                            if actual_ms > 0 {
                                // 分段等待以便及時響應中斷
                                let wait_chunks = (actual_ms / 50) as u64;
                                let remainder = (actual_ms % 50) as u64;
                                for _ in 0..wait_chunks {
                                    if MACRO_STOP_REQUESTED.load(Ordering::SeqCst) { break; }
                                    std::thread::sleep(std::time::Duration::from_millis(50));
                                }
                                if !MACRO_STOP_REQUESTED.load(Ordering::SeqCst) && remainder > 0 {
                                    std::thread::sleep(std::time::Duration::from_millis(remainder));
                                }
                            }
                        }
                    }
                }
                current_iteration += 1;
            }

            let _ = window.emit("macro_status", "✅ 巨集執行完畢");
            let _ = window.emit("macro_loop_status", serde_json::json!({ "active": false }));
            IS_MACRO_RUNNING.store(false, Ordering::SeqCst);
            MACRO_STOP_REQUESTED.store(false, Ordering::SeqCst);
            return;
        }

        unsafe {
            let path: Vec<u16> = format!("{}\0", cmd).encode_utf16().collect();
            let operation: Vec<u16> = "open\0".encode_utf16().collect();
            let _ = ShellExecuteW(
                HWND::default(),
                PCWSTR(operation.as_ptr()),
                PCWSTR(path.as_ptr()),
                PCWSTR(std::ptr::null()),
                PCWSTR(std::ptr::null()),
                SW_SHOWNORMAL,
            );
        }
    });
}

fn get_config_path() -> PathBuf {
    // 優先存放在與執行檔相同的目錄下 (Portable Mode)
    if let Ok(mut exe_path) = std::env::current_exe() {
        exe_path.pop(); // 移除檔名，保留目錄
        return exe_path.join("osk.ini");
    }

    // 環境變數回退機制
    if let Ok(appdata) = std::env::var("APPDATA") {
        let mut path = PathBuf::from(appdata);
        path.push("rustosk");
        let _ = fs::create_dir_all(&path);
        path.push("osk.ini");
        return path;
    }

    PathBuf::from("osk.ini")
}

#[tauri::command]
pub fn save_config(data: String) -> Result<(), String> {
    let path = get_config_path();
    fs::write(path, data).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn load_config() -> Result<String, String> {
    let path = get_config_path();
    if path.exists() {
        fs::read_to_string(path).map_err(|e| e.to_string())
    } else {
        Err("No config found".to_string())
    }
}

pub fn adjust_osk_position_for_avoidance(hwnd: HWND) -> bool {
    unsafe {
        let mut osk_rect = RECT::default();
        if windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut osk_rect).is_err() {
            return false;
        }
        let osk_width = osk_rect.right - osk_rect.left;

        let monitor_handle = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor_handle, &mut info).as_bool() {
            return false;
        }

        let work_rect = info.rcWork;
        let work_width = work_rect.right - work_rect.left;

        let fg_hwnd = GetForegroundWindow();
        let is_search_or_start = is_search_or_start_window(fg_hwnd);
        let is_pinned = IS_PINNED.load(Ordering::Relaxed);

        if is_pinned {
            // 📍狀態時不要因開始選單出現而改變位置
            if IS_AVOIDING.load(Ordering::Relaxed) {
                restore_to_saved_pos(hwnd);
            }
            return is_search_or_start;
        }

        if is_search_or_start {
            // 首次進入避讓狀態時，記錄避讓前的確切位置
            if !IS_AVOIDING.load(Ordering::Relaxed) {
                if let Ok(mut pre) = PRE_AVOIDANCE_POS.lock() {
                    *pre = Some((osk_rect.left, osk_rect.top));
                }
                if let Ok(mut manual) = USER_MANUAL_POS.lock() {
                    if manual.is_none() {
                        *manual = Some((osk_rect.left, osk_rect.top));
                    }
                }
                IS_AVOIDING.store(true, Ordering::Relaxed);
            }

            // 搜尋或開始選單，強制放在正上方中央
            let target_x = work_rect.left + (work_width - osk_width) / 2;
            let target_y = work_rect.top;

            if osk_rect.left != target_x || osk_rect.top != target_y {
                let _ = SetWindowPos(
                    hwnd,
                    HWND::default(),
                    target_x,
                    target_y,
                    0,
                    0,
                    SWP_NOSIZE
                        | SWP_NOACTIVATE
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
                );
                keep_hwnd_in_screen(hwnd);
            }
        } else {
            // 開始選單已關閉，若處於避讓狀態，還原到避讓前位置
            if IS_AVOIDING.load(Ordering::Relaxed) {
                restore_to_saved_pos(hwnd);
            }
        }

        is_search_or_start
    }
}

pub fn show_osk_no_activate() {
    let hwnd_ptr = CACHED_HWND.load(Ordering::Relaxed);
    if hwnd_ptr != 0 {
        unsafe {
            let hwnd = HWND(hwnd_ptr as _);
            ensure_noactivate_exstyle(hwnd);
            disable_webview_children(hwnd);
            
            // 實作自動避讓 (Avoidance) 邏輯
            // 無論是否在固定模式 (IS_PINNED) 下，遇到開始選單或搜尋時都應該避讓
            let is_search_or_start = adjust_osk_position_for_avoidance(hwnd);

            let is_temp_no_top = IS_TEMPORARY_NOT_TOPMOST.load(Ordering::Relaxed);
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let is_currently_topmost = (ex_style as u32 & WS_EX_TOPMOST.0) != 0;
            // 搜尋與開始選單強制置頂，否則依據 temp_no_top 決定
            let should_be_topmost = is_search_or_start || !is_temp_no_top;

            // 視窗顯示邏輯：若目前不可見，執行置頂與顯示指令
            if !IsWindowVisible(hwnd).as_bool() {
                let _ = SetWindowPos(
                    hwnd,
                    HWND(-2 as _), // HWND_NOTOPMOST
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );

                if should_be_topmost {
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            } else {
                // 若已經可見，僅在置頂屬性不符合預期時才調用 SetWindowPos
                // 這能避免在暫時取消置頂期間，因輪詢而不斷將視窗提至非置頂層的最前端，導致遮擋調色盤
                if is_currently_topmost != should_be_topmost {
                    let target_z = if should_be_topmost {
                        HWND_TOPMOST
                    } else {
                        HWND(-2 as _)
                    };
                    let _ = SetWindowPos(
                        hwnd,
                        target_z,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }

            if !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }
}

pub fn hide_osk() {
    let hwnd_ptr = CACHED_HWND.load(Ordering::Relaxed);
    if hwnd_ptr != 0 {
        unsafe {
            let hwnd = HWND(hwnd_ptr as _);
            if IS_AVOIDING.load(Ordering::Relaxed) {
                restore_to_saved_pos(hwnd);
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub fn is_osk_visible() -> bool {
    let hwnd_ptr = CACHED_HWND.load(Ordering::Relaxed);
    if hwnd_ptr != 0 {
        unsafe { IsWindowVisible(HWND(hwnd_ptr as _)).as_bool() }
    } else {
        false
    }
}

unsafe extern "system" fn osk_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    const WM_PARENTNOTIFY: u32 = 0x0210;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_MOUSELEAVE: u32 = 0x02A3;
    const WM_POINTERUPDATE: u32 = 0x0245;
    const WM_POINTERDOWN: u32 = 0x0246;
    const WM_POINTERUP: u32 = 0x0247;
    const WM_POINTERCAPTURECHANGED: u32 = 0x024C;
    const WM_CREATE_NOTIFY: usize = 1;

    const WM_STYLECHANGING: u32 = 0x007C;
    if msg == WM_STYLECHANGING && (wparam.0 as i32) == GWL_EXSTYLE.0 {
        #[repr(C)]
        struct StyleStruct {
            style_old: u32,
            style_new: u32,
        }
        let ss = &mut *(lparam.0 as *mut StyleStruct);
        ss.style_new = (ss.style_new & !0x00040000) | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0;
    }

    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as i32 as isize);
    }

    if msg == WM_PARENTNOTIFY && (wparam.0 & 0xFFFF) == WM_CREATE_NOTIFY {
        disable_webview_children(hwnd);
    }

    if msg == WM_LBUTTONDOWN {
        let x = (lparam.0 & 0xFFFF) as i16 as i32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        SetCapture(hwnd.0);
        if let Ok(mut last) = LAST_MOVE_XY.lock() {
            *last = (x, y);
        }
        emit_osk_pointer("down", x, y, "mouse");
        return LRESULT(0);
    }

    if msg == WM_MOUSEMOVE {
        let x = (lparam.0 & 0xFFFF) as i16 as i32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        if !IS_MOUSE_TRACKING.swap(true, Ordering::Relaxed) {
            let mut tme = TrackMouseEvent {
                cb_size: std::mem::size_of::<TrackMouseEvent>() as u32,
                dw_flags: 0x00000002, // TME_LEAVE
                hwnd_track: hwnd.0,
                dw_hover_time: 0,
            };
            TrackMouseEvent(&mut tme);
        }
        let changed = if let Ok(mut last) = LAST_MOVE_XY.lock() {
            if *last != (x, y) {
                *last = (x, y);
                true
            } else {
                false
            }
        } else {
            true
        };
        if changed {
            emit_osk_pointer("move", x, y, "mouse");
        }
        return LRESULT(0);
    }

    if msg == WM_LBUTTONUP {
        let x = (lparam.0 & 0xFFFF) as i16 as i32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let _ = ReleaseCapture();
        emit_osk_pointer("up", x, y, "mouse");
        return LRESULT(0);
    }

    if msg == WM_MOUSELEAVE {
        IS_MOUSE_TRACKING.store(false, Ordering::Relaxed);
        if let Ok(mut last) = LAST_MOVE_XY.lock() {
            *last = (i32::MIN, i32::MIN);
        }
        emit_osk_pointer("leave", -1, -1, "mouse");
        return LRESULT(0);
    }

    if msg == WM_POINTERDOWN {
        let pointer_id = (wparam.0 & 0xFFFF) as u16;
        let screen_x = (lparam.0 & 0xFFFF) as i16 as i32;
        let screen_y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        ACTIVE_POINTER_ID.store(pointer_id, Ordering::Relaxed);
        IS_POINTER_DOWN.store(true, Ordering::Relaxed);

        if let Some((_, dir)) = hit_test_resize_dir(hwnd, screen_x, screen_y) {
            start_manual_interaction(hwnd, Some(dir));
            return LRESULT(0);
        }

        let mut pt = POINT {
            x: screen_x,
            y: screen_y,
        };
        ScreenToClient(hwnd.0, &mut pt);
        if let Ok(mut last) = LAST_MOVE_XY.lock() {
            *last = (pt.x, pt.y);
        }
        emit_osk_pointer("down", pt.x, pt.y, "touch");
        return LRESULT(0);
    }

    if msg == WM_POINTERUPDATE {
        let pointer_id = (wparam.0 & 0xFFFF) as u16;
        if IS_POINTER_DOWN.load(Ordering::Relaxed)
            && ACTIVE_POINTER_ID.load(Ordering::Relaxed) == pointer_id
        {
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            ScreenToClient(hwnd.0, &mut pt);
            let changed = if let Ok(mut last) = LAST_MOVE_XY.lock() {
                if *last != (pt.x, pt.y) {
                    *last = (pt.x, pt.y);
                    true
                } else {
                    false
                }
            } else {
                true
            };
            if changed {
                emit_osk_pointer("move", pt.x, pt.y, "touch");
            }
        }
        return LRESULT(0);
    }

    if msg == WM_POINTERUP || msg == WM_POINTERCAPTURECHANGED {
        let pointer_id = (wparam.0 & 0xFFFF) as u16;
        if ACTIVE_POINTER_ID.load(Ordering::Relaxed) == pointer_id
            || msg == WM_POINTERCAPTURECHANGED
        {
            ACTIVE_POINTER_ID.store(0, Ordering::Relaxed);
            IS_POINTER_DOWN.store(false, Ordering::Relaxed);
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            ScreenToClient(hwnd.0, &mut pt);
            emit_osk_pointer("up", pt.x, pt.y, "touch");
        }
        return LRESULT(0);
    }

    if msg == WM_NCHITTEST {
        let x = (lparam.0 & 0xFFFF) as i16 as i32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;

        if let Some((ht, _)) = hit_test_resize_dir(hwnd, x, y) {
            return LRESULT(ht);
        }

        return LRESULT(HTCLIENT as i32 as isize);
    }

    if msg == WM_SYSCOMMAND {
        let cmd = wparam.0 & 0xFFF0;
        match cmd as usize {
            SC_MOVE => {
                // 攔截系統拖曳，改用自定義輪詢以避免鬼影框
                start_manual_interaction(hwnd, None);
                return LRESULT(0);
            }
            SC_SIZE => {
                // 攔截系統縮放
                // 注意：SC_SIZE 的具體方向在 wparam 低位，但這裡簡化處理
                // 實際上大部份縮放會由下面的 WM_NCLBUTTONDOWN 觸發
            }
            _ => {}
        }
    }

    const WM_NCLBUTTONDOWN: u32 = 0x00A1;
    if msg == WM_NCLBUTTONDOWN {
        let hit_test = wparam.0 as i32;
        match hit_test {
            h if h == HTLEFT as i32 => {
                start_manual_interaction(hwnd, Some("left"));
                return LRESULT(0);
            }
            h if h == HTRIGHT as i32 => {
                start_manual_interaction(hwnd, Some("right"));
                return LRESULT(0);
            }
            h if h == HTTOP as i32 => {
                start_manual_interaction(hwnd, Some("top"));
                return LRESULT(0);
            }
            h if h == HTBOTTOM as i32 => {
                start_manual_interaction(hwnd, Some("bottom"));
                return LRESULT(0);
            }
            h if h == HTTOPLEFT as i32 => {
                start_manual_interaction(hwnd, Some("topleft"));
                return LRESULT(0);
            }
            h if h == HTTOPRIGHT as i32 => {
                start_manual_interaction(hwnd, Some("topright"));
                return LRESULT(0);
            }
            h if h == HTBOTTOMLEFT as i32 => {
                start_manual_interaction(hwnd, Some("bottomleft"));
                return LRESULT(0);
            }
            h if h == HTBOTTOMRIGHT as i32 => {
                start_manual_interaction(hwnd, Some("bottomright"));
                return LRESULT(0);
            }
            _ => {}
        }
    }

    // 禁用雙擊標題列自動放大 (Aero Snap 觸發)
    if msg == WM_NCLBUTTONDBLCLK && wparam.0 == HTCAPTION as usize {
        return LRESULT(0);
    }

    // 禁用系統選單或快捷鍵觸發的最大化
    if msg == WM_SYSCOMMAND && (wparam.0 & 0xFFF0) == SC_MAXIMIZE {
        return LRESULT(0);
    }

    const WM_SIZING: u32 = 0x0214;
    const WMSZ_LEFT: usize = 1;
    const WMSZ_RIGHT: usize = 2;
    const WMSZ_TOP: usize = 3;
    const WMSZ_TOPLEFT: usize = 4;
    const WMSZ_TOPRIGHT: usize = 5;
    const WMSZ_BOTTOM: usize = 6;
    const WMSZ_BOTTOMLEFT: usize = 7;
    const WMSZ_BOTTOMRIGHT: usize = 8;

    if msg == WM_SIZING {
        let ratio_bits = TARGET_ASPECT_RATIO.load(Ordering::Relaxed);
        let ratio = if ratio_bits != 0 {
            f64::from_bits(ratio_bits)
        } else {
            2.38
        };

        if ratio > 0.0 {
            let rect = &mut *(lparam.0 as *mut RECT);
            let width = (rect.right - rect.left) as f64;
            let height = (rect.bottom - rect.top) as f64;

            match wparam.0 as usize {
                WMSZ_LEFT | WMSZ_RIGHT => {
                    let target_h = (width / ratio).round() as i32;
                    rect.bottom = rect.top + target_h;
                }
                WMSZ_TOP | WMSZ_BOTTOM => {
                    let target_w = (height * ratio).round() as i32;
                    rect.right = rect.left + target_w;
                }
                WMSZ_TOPLEFT | WMSZ_TOPRIGHT => {
                    let target_h = (width / ratio).round() as i32;
                    rect.top = rect.bottom - target_h;
                }
                WMSZ_BOTTOMLEFT | WMSZ_BOTTOMRIGHT => {
                    let target_h = (width / ratio).round() as i32;
                    rect.bottom = rect.top + target_h;
                }
                _ => {}
            }
            return LRESULT(1);
        }
    }

    const WM_DPICHANGED: u32 = 0x02E0;
    if msg == WM_DPICHANGED {
        let suggested_rect = &*(lparam.0 as *const RECT);
        let ratio_bits = TARGET_ASPECT_RATIO.load(Ordering::Relaxed);
        let ratio = if ratio_bits != 0 {
            f64::from_bits(ratio_bits)
        } else {
            2.38
        };
        let new_w = suggested_rect.right - suggested_rect.left;
        let new_h = (new_w as f64 / ratio).round() as i32;
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            suggested_rect.left,
            suggested_rect.top,
            new_w,
            new_h,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
        keep_hwnd_in_screen(hwnd);
        return LRESULT(0);
    }

    if msg == WM_EXITSIZEMOVE {
        keep_hwnd_in_screen(hwnd);
        IS_AVOIDING.store(false, Ordering::Relaxed);
        if let Ok(mut pre) = PRE_AVOIDANCE_POS.lock() {
            *pre = None;
        }
        save_user_manual_position(hwnd);
    }

    let prev_proc = PREV_WNDPROC.load(Ordering::Relaxed);
    if prev_proc != 0 {
        return CallWindowProcW(std::mem::transmute(prev_proc), hwnd, msg, wparam, lparam);
    }

    windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub fn register_hwnd(hwnd: isize) {
    if let Ok(mut hwnds) = KNOWN_HWNDS.lock() {
        hwnds.insert(hwnd);
    }
}

pub fn setup_osk_window(window: &WebviewWindow) {
    let hwnd_ptr = match window.hwnd() {
        Ok(handle) => handle.0 as isize,
        Err(_) => return,
    };
    let hwnd = HWND(hwnd_ptr as _);
    CACHED_HWND.store(hwnd_ptr, Ordering::Relaxed);
    if let Ok(mut guard) = CACHED_WINDOW.lock() {
        *guard = Some(window.clone());
    }
    
    OUR_PID.store(unsafe { windows::Win32::System::Threading::GetCurrentProcessId() } as isize, Ordering::SeqCst);
    register_hwnd(hwnd_ptr);

    unsafe {
        let prop_name: Vec<u16> = "IS_RUSTOSK_WINDOW\0".encode_utf16().collect();
        let _ = SetPropW(hwnd, PCWSTR::from_raw(prop_name.as_ptr()), HANDLE(1 as *mut _));
        ensure_noactivate_exstyle(hwnd);

        let current_wndproc = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        if current_wndproc != osk_wndproc as *const () as isize {
            PREV_WNDPROC.store(current_wndproc, Ordering::Relaxed);
            let _ = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, osk_wndproc as *const () as isize);
        }

        // 移除 WS_MAXIMIZEBOX / WS_MINIMIZEBOX 來避免 Windows 觸發畫面邊緣自動放大 (Aero Snap)
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if style != 0 {
            let new_style = (style as u32 & !WS_MAXIMIZEBOX.0 & !WS_MINIMIZEBOX.0) as isize;
            let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, new_style);
        }

        // 禁用 Windows 10/11 的畫面邊緣動作 (Edge Gestures)
        let prop_name: Vec<u16> = "Microsoft.TabletPC.DisableEdgeGestures\0"
            .encode_utf16()
            .collect();
        let _ = SetPropW(hwnd, PCWSTR(prop_name.as_ptr()), HANDLE(1 as *mut _));

        // 停用內層 WebView2 子視窗的原生輸入，改由外層 WS_EX_NOACTIVATE 視窗分派
        disable_webview_children(hwnd);
    }
}

#[tauri::command]
pub fn resize_and_recenter(
    window: WebviewWindow,
    width: f64,
    height: f64,
    force_center: bool,
) -> Result<(), String> {
    // 設定視窗尺寸
    let _ = window.set_size(Size::Logical(LogicalSize::new(width, height)));
    if force_center {
        let hwnd_ptr = CACHED_HWND.load(Ordering::Relaxed);
        if hwnd_ptr != 0 {
            unsafe {
                let hwnd = HWND(hwnd_ptr as _);
                let monitor_handle = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };

                if GetMonitorInfoW(monitor_handle, &mut info).as_bool() {
                    let work_rect = info.rcWork;
                    let work_width = (work_rect.right - work_rect.left) as f64;

                    // 獲取目前的縮放倍率 (DPI)
                    let scale_factor = match window.primary_monitor() {
                        Ok(Some(m)) => m.scale_factor(),
                        _ => 1.0,
                    };

                    // 計算目標物理尺寸 (v1.3.2)
                    let target_width = (width * scale_factor) as f64;
                    let target_height = (height * scale_factor) as f64;

                    // 定位至工作區域 (Work Area) 的底部中央，避開工作列
                    let x = work_rect.left as f64 + (work_width - target_width) / 2.0;
                    let y = work_rect.bottom as f64 - target_height;

                    let _ = window.set_position(Position::Physical(PhysicalPosition {
                        x: x as i32,
                        y: y as i32,
                    }));
                }
            }
        } else if let Some(monitor) = window.primary_monitor().ok().flatten() {
            // 回退機制：若無 HWND 則使用 Tauri 預設主螢幕
            let scale_factor = monitor.scale_factor();
            let screen_size = monitor.size();

            let target_width = (width * scale_factor) as u32;
            let target_height = (height * scale_factor) as u32;

            // 安全回退：若無 HWND 則使用螢幕底部中央 (暫不排除工作列，因為無法從 tauri::Monitor 拿到 rcWork)
            // 但實務上 Windows 平台幾乎總是有 HWND
            let x = (screen_size.width as f64 - target_width as f64) / 2.0;
            let y = screen_size.height as f64 - target_height as f64;

            let _ = window.set_position(Position::Physical(PhysicalPosition {
                x: x as i32,
                y: y as i32,
            }));
        }
    } else {
        // 如果不是強制居中，也應確保視窗在工作區域內 (v1.3.2)
        if let Ok(handle) = window.hwnd() {
            keep_hwnd_in_screen(HWND(handle.0 as _));
        } else {
            let _ = keep_window_in_screen(&window);
        }
    }
    if let Ok(handle) = window.hwnd() {
        save_user_manual_position(HWND(handle.0 as _));
    }
    Ok(())
}

#[tauri::command]
pub fn get_relative_pos(window: WebviewWindow) -> Result<(f64, f64), String> {
    let pre_pos = if IS_AVOIDING.load(Ordering::Relaxed) {
        if let Ok(pre) = PRE_AVOIDANCE_POS.lock() {
            *pre
        } else {
            None
        }.or_else(|| {
            if let Ok(manual) = USER_MANUAL_POS.lock() {
                *manual
            } else {
                None
            }
        })
    } else {
        None
    };

    let (px, py) = if let Some((x, y)) = pre_pos {
        (x, y)
    } else {
        let pos = window.outer_position().map_err(|e| e.to_string())?;
        (pos.x, pos.y)
    };

    // 優先獲取當前視窗所在的螢幕資訊
    let monitor_opt = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten());

    if let Some(monitor) = monitor_opt {
        let size = monitor.size();
        let origin = monitor.position(); // 螢幕左上角的全局座標

        // 計算相對於該螢幕原點的比例 (0.0 ~ 1.0 代表在該螢幕內)
        let rx = (px - origin.x) as f64 / size.width as f64;
        let ry = (py - origin.y) as f64 / size.height as f64;
        return Ok((rx, ry));
    }

    Ok((0.0, 0.0))
}

#[tauri::command]
pub fn apply_relative_pos(window: WebviewWindow, rx: f64, ry: f64) -> Result<(), String> {
    // 這裡我們需要決定該套用到哪一個螢幕。
    // 通常載入時視窗會在預設位置，我們假設使用者希望恢復到「當前主螢幕」或「上次所在的螢幕」。
    // 由於我們只存了比例，如果螢幕佈局沒變，用原來的邏輯找 monitor 即可。
    let monitor_opt = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten());

    if let Some(monitor) = monitor_opt {
        let size = monitor.size();
        let origin = monitor.position();

        // 根據比例與螢幕原點還原全局座標
        let x = origin.x + (rx * size.width as f64) as i32;
        let y = origin.y + (ry * size.height as f64) as i32;
        let _ = window.set_position(Position::Physical(PhysicalPosition { x, y }));
        let _ = keep_window_in_screen(&window);
    }
    if let Ok(handle) = window.hwnd() {
        save_user_manual_position(HWND(handle.0 as _));
    }
    Ok(())
}
#[tauri::command]
pub fn update_aspect_ratio(width: f64, height: f64) {
    if height > 0.0 {
        let ratio = width / height;
        TARGET_ASPECT_RATIO.store(ratio.to_bits(), Ordering::Relaxed);
    }
}

pub fn keep_window_in_screen(window: &WebviewWindow) -> Result<(), String> {
    if let Ok(handle) = window.hwnd() {
        keep_hwnd_in_screen(HWND(handle.0 as _));
        return Ok(());
    }

    // 回退機制 (Fallback): 雖然 Windows 平台應優先使用 HWND 版本
    let monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten())
        .ok_or("No monitor found")?;

    let monitor_pos = monitor.position();
    let monitor_size = monitor.size();

    let window_pos = window.outer_position().map_err(|e| e.to_string())?;
    let window_size = window.outer_size().map_err(|e| e.to_string())?;

    let mut new_x = window_pos.x;
    let mut new_y = window_pos.y;

    let screen_right = monitor_pos.x + monitor_size.width as i32;
    let screen_bottom = monitor_pos.y + monitor_size.height as i32;

    if new_x < monitor_pos.x {
        new_x = monitor_pos.x;
    }
    if new_y < monitor_pos.y {
        new_y = monitor_pos.y;
    }
    if (new_x + window_size.width as i32) > screen_right {
        new_x = screen_right - window_size.width as i32;
    }
    if (new_y + window_size.height as i32) > screen_bottom {
        new_y = screen_bottom - window_size.height as i32;
    }

    if new_x != window_pos.x || new_y != window_pos.y {
        let _ = window.set_position(Position::Physical(PhysicalPosition { x: new_x, y: new_y }));
    }

    Ok(())
}

fn keep_hwnd_in_screen(hwnd: HWND) {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let mut rect = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect);

            let win_width = rect.right - rect.left;
            let win_height = rect.bottom - rect.top;

            let mut new_x = rect.left;
            let mut new_y = rect.top;

            let monitor_rect = info.rcWork;

            if new_x < monitor_rect.left {
                new_x = monitor_rect.left;
            }
            if new_y < monitor_rect.top {
                new_y = monitor_rect.top;
            }
            if (new_x + win_width) > monitor_rect.right {
                new_x = monitor_rect.right - win_width;
            }
            if (new_y + win_height) > monitor_rect.bottom {
                new_y = monitor_rect.bottom - win_height;
            }

            if new_x != rect.left || new_y != rect.top {
                let _ = SetWindowPos(
                    hwnd,
                    HWND::default(),
                    new_x,
                    new_y,
                    0,
                    0,
                    SWP_NOSIZE
                        | SWP_NOACTIVATE
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
                );
            }
        }
    }
}
