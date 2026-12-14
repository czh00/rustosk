use std::mem::size_of;
use std::sync::atomic::Ordering;
use tauri::command;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD,
    KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow};

/// 判斷是否為擴展鍵 (如方向鍵、功能鍵區等)
fn is_extended_key(vk: u16) -> bool {
    (0x21..=0x2E).contains(&vk)
        || matches!(vk, 0x6F | 0xA1 | 0xA3 | 0xA5 | 0x5B | 0x5C)
}

#[command]
pub fn simulate_key(vk_code: u16, is_key_up: bool) {
    simulate_key_native(vk_code, is_key_up);
}

pub fn simulate_key_native(vk_code: u16, is_key_up: bool) {
    unsafe {
        let fg = GetForegroundWindow();
        let osk_hwnd = crate::system::input_detector::OSK_HWND.load(Ordering::Relaxed);
        if !is_key_up && osk_hwnd != 0 && (fg.0 as usize) == osk_hwnd {
            let target_val = crate::system::input_detector::get_effective_target_hwnd();
            if target_val != 0 && target_val != osk_hwnd {
                let _ = SetForegroundWindow(HWND(target_val as _));
            }
        }

        let scan_code = MapVirtualKeyW(vk_code as u32, MAPVK_VK_TO_VSC) as u16;

        let mut flags = if is_key_up {
            KEYEVENTF_KEYUP
        } else {
            KEYBD_EVENT_FLAGS(0)
        };

        if is_extended_key(vk_code) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }

        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk_code),
                    wScan: scan_code,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };

        if SendInput(&[input], size_of::<INPUT>() as i32) == 0 {
            windows::Win32::UI::Input::KeyboardAndMouse::keybd_event(
                vk_code as u8,
                scan_code as u8,
                flags,
                0,
            );
        }
    }
}

#[command]
pub fn release_all_modifiers() {
    // 強制放開所有「當前正被按下」的修飾鍵，避免干擾巨集
    let modifiers = [
        0xA0, 0xA1, // L/R SHIFT
        0xA2, 0xA3, // L/R CONTROL
        0xA4, 0xA5, // L/R MENU (ALT)
        0x5B, 0x5C, // L/R WIN
        0x10, 0x11, 0x12, // 通用 SHIFT/CTRL/ALT
    ];

    for &vk in &modifiers {
        unsafe {
            // 使用 GetAsyncKeyState 檢查全域按鍵狀態
            if (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 {
                simulate_key_native(vk, true);
                // 僅在必要時給予極短延遲 (1ms)
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

#[command]
pub fn simulate_combination(vk_codes: Vec<u8>) {
    let mut inputs = Vec::new();

    // 按下所有按鍵
    for &vk in &vk_codes {
        let mut flags = windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(0);
        if is_extended_key(vk as u16) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk as u16),
                    wScan: unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 },
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    // 以相反順序放開所有按鍵
    for &vk in vk_codes.iter().rev() {
        let mut flags = KEYEVENTF_KEYUP;
        if is_extended_key(vk as u16) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk as u16),
                    wScan: unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 },
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};

struct ClipboardFormatData {
    format: u32,
    data: Vec<u8>,
}

#[command]
pub fn type_text(text: String) {
    // 1. 拍攝剪貼簿全格式快照
    let snapshot = capture_clipboard_snapshot();

    // 2. 嘗試使用剪貼簿貼上
    let mut paste_success = false;
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        if clipboard.set_text(text.clone()).is_ok() {
            // 模擬 Ctrl + V (0x11 是 VK_CONTROL, 0x56 是 'V')
            simulate_combination(vec![0x11, 0x56]);
            paste_success = true;
        }
    }

    if !paste_success {
        // Fallback: 若剪貼簿無法寫入，使用批次 SendInput
        type_text_batch_fallback(text);
    }

    // 3. 非同步還原快照
    if let Some(data) = snapshot {
        std::thread::spawn(move || {
            // 給予目標程式足夠時間讀取 (200ms 確保長字串或複雜應用程式也能反應)
            std::thread::sleep(std::time::Duration::from_millis(200));
            restore_clipboard_snapshot(data);
        });
    }
}

fn capture_clipboard_snapshot() -> Option<Vec<ClipboardFormatData>> {
    unsafe {
        if OpenClipboard(HWND(std::ptr::null_mut())).is_err() {
            return None;
        }
        let mut formats = Vec::new();
        let mut format = EnumClipboardFormats(0);
        while format != 0 {
            if let Ok(handle) = GetClipboardData(format) {
                if !handle.is_invalid() {
                    let h_global = HGLOBAL(handle.0 as _);
                    let size = GlobalSize(h_global);
                    if size > 0 {
                        let ptr = GlobalLock(h_global);
                        if !ptr.is_null() {
                            let mut data = vec![0u8; size];
                            std::ptr::copy_nonoverlapping(ptr as *const u8, data.as_mut_ptr(), size);
                            let _ = GlobalUnlock(h_global);
                            formats.push(ClipboardFormatData { format, data });
                        }
                    }
                }
            }
            format = EnumClipboardFormats(format);
        }
        let _ = CloseClipboard();
        Some(formats)
    }
}

fn restore_clipboard_snapshot(snapshot: Vec<ClipboardFormatData>) {
    unsafe {
        if OpenClipboard(HWND(std::ptr::null_mut())).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        for item in snapshot {
            let handle = GlobalAlloc(GMEM_MOVEABLE, item.data.len());
            if let Ok(h) = handle {
                let ptr = GlobalLock(h);
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(item.data.as_ptr(), ptr as *mut u8, item.data.len());
                    let _ = GlobalUnlock(h);
                    let _ = SetClipboardData(item.format, HANDLE(h.0 as _));
                }
            }
        }
        let _ = CloseClipboard();
    }
}

fn type_text_batch_fallback(text: String) {
    let mut inputs = Vec::new();
    for c in text.chars() {
        let mut utf16 = [0u16; 2];
        let len = c.encode_utf16(&mut utf16).len();
        for &u in &utf16[..len] {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: u,
                        dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: u,
                        dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_UNICODE
                            | windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
    }
    
    if !inputs.is_empty() {
        unsafe {
            let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
        }
    }
}

#[command]
pub fn get_locks() -> (bool, bool) {
    unsafe {
        let caps = (GetKeyState(0x14) & 1) == 1; // VK_CAPITAL
        let num = (GetKeyState(0x90) & 1) == 1; // VK_NUMLOCK
        (caps, num)
    }
}
