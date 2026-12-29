//! Native global Advance Hotkey service (replaces `Simulate Key.ahk`) + live `bginput` control.
//!
//! Runs directly inside Kiroku's native Rust backend so it uses 0% CPU and continues working
//! even in Zero-RAM Tray Mode when WebView2 is destroyed.

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    Advance,
    ToggleMode,
}

/// Maps a config hotkey identifier (friendly name or `"Label (0xXX)"` / `"VK:0xXX"`)
/// to its Win32 virtual key code.
pub fn hotkey_name_to_vk(name: &str) -> Option<u32> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Check explicit hex suffix `0xXX` (supports `"Label (0x5D)"` and `"VK:0x5D"`)
    if let Some(hex_pos) = trimmed.rfind("0x").or_else(|| trimmed.rfind("0X")) {
        let hex_part: String = trimmed[hex_pos + 2..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if let Ok(vk) = u32::from_str_radix(&hex_part, 16) {
            if (0x08..=0xFE).contains(&vk) {
                return Some(vk);
            }
        }
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "appskey" | "apps" | "menu" => Some(0x5D), // VK_APPS
        "backslash" | "\\" => Some(0xDC),          // VK_OEM_5
        "insert" | "ins" => Some(0x2D),            // VK_INSERT
        "pause" => Some(0x13),                     // VK_PAUSE
        "f13" => Some(0x7C),                       // VK_F13
        "numpad0" | "num0" => Some(0x60),          // VK_NUMPAD0
        _ => None,
    }
}

/// Formats a captured Win32 virtual key into a readable, lossless binding string.
pub fn format_vk_binding(vk: u32, os_name: Option<&str>) -> String {
    match vk {
        0x5D => return "AppsKey".to_string(),
        0xDC => return "Backslash".to_string(),
        0x2D => return "Insert".to_string(),
        0x13 => return "Pause".to_string(),
        0x70..=0x87 => return format!("F{} (0x{:02X})", vk - 0x70 + 1, vk),
        0x60..=0x69 => return format!("Numpad {} (0x{:02X})", vk - 0x60, vk),
        0xA2 => return "Left Ctrl (0xA2)".to_string(),
        0xA3 => return "Right Ctrl (0xA3)".to_string(),
        0xA0 => return "Left Shift (0xA0)".to_string(),
        0xA1 => return "Right Shift (0xA1)".to_string(),
        0xA4 => return "Left Alt (0xA4)".to_string(),
        0xA5 => return "Right Alt (0xA5)".to_string(),
        0x14 => return "CapsLock (0x14)".to_string(),
        0x91 => return "ScrollLock (0x91)".to_string(),
        0x2C => return "PrintScreen (0x2C)".to_string(),
        0x1D => return "Muhenkan (0x1D)".to_string(),
        0x1C => return "Henkan (0x1C)".to_string(),
        _ => {}
    }
    if let Some(label) = os_name {
        let clean = label.trim();
        if !clean.is_empty() {
            return format!("{} (0x{:02X})", clean, vk);
        }
    }
    format!("VK:0x{:02X}", vk)
}

static HOTKEY_ENABLED: AtomicBool = AtomicBool::new(true);
static HOTKEY_VK: AtomicU32 = AtomicU32::new(0x5D); // VK_APPS
static HAS_ATTACHED_GAME: AtomicBool = AtomicBool::new(false);
static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static CAPTURE_TX: Lazy<Mutex<Option<oneshot::Sender<Option<String>>>>> =
    Lazy::new(|| Mutex::new(None));

pub fn begin_hotkey_capture() -> oneshot::Receiver<Option<String>> {
    let (tx, rx) = oneshot::channel();
    if let Some(prev) = CAPTURE_TX.lock().replace(tx) {
        let _ = prev.send(None);
    }
    CAPTURE_ACTIVE.store(true, Ordering::SeqCst);
    rx
}

pub fn cancel_hotkey_capture() {
    CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
    if let Some(prev) = CAPTURE_TX.lock().take() {
        let _ = prev.send(None);
    }
}

pub fn update_hotkey_state(enabled: bool, hotkey_name: &str) {
    HOTKEY_ENABLED.store(enabled, Ordering::Relaxed);
    let vk = hotkey_name_to_vk(hotkey_name).unwrap_or(0);
    HOTKEY_VK.store(vk, Ordering::Relaxed);
}

pub fn set_has_attached_game(has_game: bool) {
    HAS_ATTACHED_GAME.store(has_game, Ordering::Relaxed);
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use crate::process::window_list::query_process_info;
    use once_cell::sync::Lazy;
    use parking_lot::RwLock;
    use std::path::Path;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, TRUE, WPARAM};
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, GetKeyNameTextW, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
        KEYEVENTF_KEYUP, SendInput, VK_ESCAPE, VK_LWIN, VK_RETURN, VK_RWIN,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, EnumWindows, GWL_EXSTYLE, GetClientRect, GetForegroundWindow, GetMessageW,
        GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
        KBDLLHOOKSTRUCT, MSG, PostMessageW, RegisterWindowMessageW, SetForegroundWindow,
        SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WS_EX_TOOLWINDOW,
    };

    const MK_LBUTTON: usize = 0x0001;
    const LLKHF_INJECTED: u32 = 0x10;
    /// Unassigned VK used to mask Windows Start Menu activation when swallowing `Win + Key`
    /// (same mechanism as AutoHotkey's `A_MenuMaskKey`).
    const VK_MENU_MASK: u16 = 0xE8;

    static ACTION_TX: Lazy<RwLock<Option<mpsc::UnboundedSender<HotkeyAction>>>> =
        Lazy::new(|| RwLock::new(None));
    static SWALLOWED_VK: AtomicU32 = AtomicU32::new(0);

    unsafe fn send_menu_mask_key() {
        unsafe {
            let inputs = [
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VK_MENU_MASK,
                            wScan: 0,
                            dwFlags: 0,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VK_MENU_MASK,
                            wScan: 0,
                            dwFlags: KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                },
            ];
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            );
        }
    }

    unsafe extern "system" fn ll_keyboard_proc(
        n_code: i32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        unsafe {
            if n_code >= 0 {
                let info = &*(l_param as *const KBDLLHOOKSTRUCT);
                // Never re-process synthetic SendInput events (e.g. menu mask key or Focus Mode Enter)
                if (info.flags & LLKHF_INJECTED) != 0 {
                    return CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param);
                }

                let vk = info.vkCode;
                let msg = w_param as u32;

                // Swallow the matching KEYUP for a hotkey we already intercepted on KEYDOWN
                // (crucial for VK_APPS, which opens the Windows context menu on KEYUP!).
                if msg == WM_KEYUP || msg == WM_SYSKEYUP {
                    let prev = SWALLOWED_VK.load(Ordering::Relaxed);
                    if prev != 0 && vk == prev {
                        SWALLOWED_VK.store(0, Ordering::Relaxed);
                        return 1;
                    }
                }

                // One-shot native key capture mode (triggered from Settings "Press any key")
                if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN)
                    && CAPTURE_ACTIVE.load(Ordering::SeqCst)
                {
                    // Ignore bare Win key so user doesn't accidentally bind the Start key
                    if vk == VK_LWIN as u32 || vk == VK_RWIN as u32 {
                        return CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param);
                    }
                    CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
                    SWALLOWED_VK.store(vk, Ordering::Relaxed);
                    let result = if vk == VK_ESCAPE as u32 {
                        None
                    } else {
                        let extended_bit = if (info.flags & 0x01) != 0 { 1 << 24 } else { 0 };
                        let lparam_name = ((info.scanCode as i32) << 16) | extended_bit;
                        let mut name_buf = [0u16; 64];
                        let len = GetKeyNameTextW(
                            lparam_name,
                            name_buf.as_mut_ptr(),
                            name_buf.len() as i32,
                        );
                        let os_label = if len > 0 {
                            Some(String::from_utf16_lossy(&name_buf[..len as usize]))
                        } else {
                            None
                        };
                        Some(format_vk_binding(vk, os_label.as_deref()))
                    };
                    if let Some(tx) = CAPTURE_TX.lock().take() {
                        let _ = tx.send(result);
                    }
                    return 1;
                }

                if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN)
                    && HOTKEY_ENABLED.load(Ordering::Relaxed)
                    && HAS_ATTACHED_GAME.load(Ordering::Relaxed)
                {
                    let target_vk = HOTKEY_VK.load(Ordering::Relaxed);
                    if target_vk != 0 && vk == target_vk {
                        let win_held = ((GetAsyncKeyState(VK_LWIN as i32) as u16 & 0x8000) != 0)
                            || ((GetAsyncKeyState(VK_RWIN as i32) as u16 & 0x8000) != 0);
                        let action = if win_held {
                            // Inject unassigned mask key while Win is held so releasing Win
                            // does not trigger the Windows Start Menu.
                            send_menu_mask_key();
                            HotkeyAction::ToggleMode
                        } else {
                            HotkeyAction::Advance
                        };
                        if let Some(tx) = ACTION_TX.read().as_ref() {
                            let _ = tx.send(action);
                        }
                        SWALLOWED_VK.store(vk, Ordering::Relaxed);
                        return 1;
                    }
                }
            }
            CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param)
        }
    }

    pub fn start_hotkey_listener(tx: mpsc::UnboundedSender<HotkeyAction>) {
        *ACTION_TX.write() = Some(tx);
        std::thread::Builder::new()
            .name("kiroku-advance-hotkey".to_string())
            .spawn(|| unsafe {
                let hook = SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(ll_keyboard_proc),
                    std::ptr::null_mut(),
                    0,
                );
                if hook.is_null() {
                    log::warn!("Failed to install WH_KEYBOARD_LL for Advance Hotkey");
                    return;
                }
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
                let _ = UnhookWindowsHookEx(hook);
            })
            .ok();
    }

    struct BestHwndCtx {
        target_pid: u32,
        best_hwnd: HWND,
        best_area: i64,
    }

    unsafe extern "system" fn find_best_hwnd_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam as *mut BestHwndCtx);
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != ctx.target_pid {
                return TRUE;
            }
            if IsWindowVisible(hwnd) == 0 {
                return TRUE;
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TOOLWINDOW) != 0 {
                return TRUE;
            }
            if GetWindowTextLengthW(hwnd) <= 0 {
                return TRUE;
            }
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut cr);
            let area = (cr.right - cr.left) as i64 * (cr.bottom - cr.top) as i64;
            if ctx.best_hwnd.is_null() || area > ctx.best_area {
                ctx.best_hwnd = hwnd;
                ctx.best_area = area;
            }
            TRUE
        }
    }

    fn find_main_game_hwnd(pid: u32) -> Option<HWND> {
        if pid == 0 {
            return None;
        }
        let mut ctx = BestHwndCtx {
            target_pid: pid,
            best_hwnd: std::ptr::null_mut(),
            best_area: -1,
        };
        unsafe {
            EnumWindows(
                Some(find_best_hwnd_proc),
                (&mut ctx as *mut BestHwndCtx) as LPARAM,
            );
        }
        if ctx.best_hwnd.is_null() {
            None
        } else {
            Some(ctx.best_hwnd)
        }
    }

    /// Sends a silent background click (`WM_LBUTTONDOWN` held ~35ms then `WM_LBUTTONUP`) at the
    /// safe upper-center `(w / 2, h / 3)` of the attached game's client area.
    /// The 35ms hold is 0ms latency on mouse-down engines while spanning ~2 frames at 60 FPS so
    /// frame-polled engines (SDL2/Light.vn, Unity, etc.) never cancel Down+Up in the same frame.
    pub fn send_background_click(pid: u32) -> bool {
        let Some(hwnd) = find_main_game_hwnd(pid) else {
            return false;
        };
        unsafe {
            let mut cr: RECT = std::mem::zeroed();
            let (x, y) = if GetClientRect(hwnd, &mut cr) != 0 {
                let w = cr.right - cr.left;
                let h = cr.bottom - cr.top;
                if w > 20 && h > 20 {
                    (w / 2, h / 3)
                } else {
                    (375, 250)
                }
            } else {
                (375, 250)
            };
            let lparam: LPARAM = (((y as isize) & 0xFFFF) << 16) | ((x as isize) & 0xFFFF);
            let _ = PostMessageW(hwnd, WM_LBUTTONDOWN, MK_LBUTTON, lparam);
            std::thread::sleep(Duration::from_millis(35));
            let _ = PostMessageW(hwnd, WM_LBUTTONUP, 0, lparam);
            true
        }
    }

    unsafe fn force_activate(hwnd: HWND) -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg == hwnd {
                return true;
            }
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, std::ptr::null_mut())
            } else {
                0
            };
            let target_tid = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());

            // Attach to the thread that currently owns Windows' foreground lock (e.g. Chrome),
            // as well as the target thread, so SetForegroundWindow succeeds reliably.
            let attached_fg =
                fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
            let attached_target = target_tid != 0
                && target_tid != cur_tid
                && target_tid != fg_tid
                && AttachThreadInput(cur_tid, target_tid, 1) != 0;

            // Intentionally omit BringWindowToTop to avoid fighting Magpie's overlay Z-order
            let _ = SetForegroundWindow(hwnd);

            if attached_target {
                let _ = AttachThreadInput(cur_tid, target_tid, 0);
            }
            if attached_fg {
                let _ = AttachThreadInput(cur_tid, fg_tid, 0);
            }

            if GetForegroundWindow() == hwnd {
                return true;
            }

            // Fallback: inject unassigned mask key to satisfy ForegroundLockTimeout if needed
            send_menu_mask_key();
            let _ = SetForegroundWindow(hwnd);
            GetForegroundWindow() == hwnd
        }
    }

    fn is_magpie_or_target(fg: HWND, target_pid: u32) -> bool {
        if fg.is_null() {
            return false;
        }
        unsafe {
            let mut fg_pid: u32 = 0;
            GetWindowThreadProcessId(fg, &mut fg_pid);
            if fg_pid == target_pid {
                return true;
            }
            if fg_pid != 0 {
                if let Some((path, _)) = query_process_info(fg_pid) {
                    if let Some(name) = Path::new(&path).file_name().and_then(|s| s.to_str()) {
                        return name.eq_ignore_ascii_case("magpie.exe");
                    }
                }
            }
            false
        }
    }

    /// Magpie-safe Focus Mode advance (exact native port of `Simulate Key.ahk`'s `KbdEnter`).
    pub fn send_focus_enter(pid: u32) -> bool {
        let Some(hwnd) = find_main_game_hwnd(pid) else {
            return false;
        };
        unsafe {
            let previous = GetForegroundWindow();
            let already_active = is_magpie_or_target(previous, pid);

            if !already_active {
                let _ = force_activate(hwnd);
                // Confirm foreground switch actually landed before sending Enter so we never
                // drop clicks or leak Enter into Chrome/Anki during ForegroundLockTimeout.
                let mut activated = false;
                for _ in 0..24 {
                    if is_magpie_or_target(GetForegroundWindow(), pid) {
                        activated = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if !activated {
                    let _ = force_activate(hwnd);
                    for _ in 0..10 {
                        if is_magpie_or_target(GetForegroundWindow(), pid) {
                            activated = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                if !activated {
                    return false;
                }
                // Let the game pump WM_ACTIVATE / WM_SETFOCUS (1-2 frames) before keydown
                std::thread::sleep(Duration::from_millis(25));
            }

            // Hardware scan code 0x1C for VK_RETURN (needed for DirectInput / stubborn engines)
            let down = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_RETURN,
                        wScan: 0x1C,
                        dwFlags: 0,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            let up = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_RETURN,
                        wScan: 0x1C,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };

            SendInput(1, &down, std::mem::size_of::<INPUT>() as i32);
            std::thread::sleep(Duration::from_millis(60));
            SendInput(1, &up, std::mem::size_of::<INPUT>() as i32);

            if !already_active && !previous.is_null() {
                std::thread::sleep(Duration::from_millis(25));
                let _ = force_activate(previous);
            }
            true
        }
    }

    /// Live-enables or disables an already-injected `kiroku_bginput` DLL inside `pid`
    /// without restarting the game.
    pub fn send_bginput_control(pid: u32, enabled: bool) {
        let Some(hwnd) = find_main_game_hwnd(pid) else {
            return;
        };
        let mut msg_name: Vec<u16> = "KIROKU_BGINPUT_CTRL".encode_utf16().collect();
        msg_name.push(0);
        unsafe {
            let ctrl_msg = RegisterWindowMessageW(msg_name.as_ptr());
            if ctrl_msg != 0 {
                let _ = PostMessageW(hwnd, ctrl_msg, if enabled { 1 } else { 0 }, 0);
            }
        }
    }
}

#[cfg(not(windows))]
mod win_impl {
    use super::*;
    pub fn start_hotkey_listener(_tx: mpsc::UnboundedSender<HotkeyAction>) {}
    pub fn send_background_click(_pid: u32) -> bool {
        false
    }
    pub fn send_focus_enter(_pid: u32) -> bool {
        false
    }
    pub fn send_bginput_control(_pid: u32, _enabled: bool) {}
}

pub use win_impl::{
    send_background_click, send_bginput_control, send_focus_enter, start_hotkey_listener,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hotkey_name_mapping() {
        assert_eq!(hotkey_name_to_vk("AppsKey"), Some(0x5D));
        assert_eq!(hotkey_name_to_vk("Backslash"), Some(0xDC));
        assert_eq!(hotkey_name_to_vk("Insert"), Some(0x2D));
        assert_eq!(hotkey_name_to_vk("Pause"), Some(0x13));
        assert_eq!(hotkey_name_to_vk("F13"), Some(0x7C));
        assert_eq!(hotkey_name_to_vk("Right Ctrl (0xA3)"), Some(0xA3));
        assert_eq!(hotkey_name_to_vk("VK:0xDD"), Some(0xDD));
        assert_eq!(hotkey_name_to_vk("Disabled"), None);
        assert_eq!(format_vk_binding(0x5D, None), "AppsKey");
        assert_eq!(format_vk_binding(0x7D, None), "F14 (0x7D)");
        assert_eq!(format_vk_binding(0xDD, Some("]")), "] (0xDD)");
    }
}
