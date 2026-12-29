//! Windows controller routing. Work in virtual keys, never translated text.
//! Do not attach to the foreground input queue or invoke the current IME in
//! the low-level hook. The separate Raw Input window owns button/wheel data.
use rdev::Key;

pub(super) fn key(vk: u32, scan: u32, extended: bool) -> Key {
    use Key::*;
    const LETTERS: [Key; 26] = [
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN, KeyO,
        KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    ];
    const DIGITS: [Key; 10] = [Num0, Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8, Num9];
    const KEYPAD: [Key; 10] = [Kp0, Kp1, Kp2, Kp3, Kp4, Kp5, Kp6, Kp7, Kp8, Kp9];
    const FUNCTION: [Key; 12] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];
    match vk {
        0x41..=0x5a => LETTERS[(vk - 0x41) as usize],
        0x30..=0x39 => DIGITS[(vk - 0x30) as usize],
        0x60..=0x69 => KEYPAD[(vk - 0x60) as usize],
        0x70..=0x7b => FUNCTION[(vk - 0x70) as usize],
        0x5b => MetaLeft,
        0x5c => MetaRight,
        0x10 if scan == 0x36 => ShiftRight,
        0x10 | 0xa0 => ShiftLeft,
        0xa1 => ShiftRight,
        0x11 if extended => ControlRight,
        0x11 | 0xa2 => ControlLeft,
        0xa3 => ControlRight,
        0x12 if extended => AltGr,
        0x12 | 0xa4 => Alt,
        0xa5 => AltGr,
        0x08 => Backspace,
        0x09 => Tab,
        0x0d if extended => KpReturn,
        0x0d => Return,
        0x13 => Pause,
        0x14 => CapsLock,
        0x1b => Escape,
        0x20 => Space,
        0x21 => PageUp,
        0x22 => PageDown,
        0x23 => End,
        0x24 => Home,
        0x25 => LeftArrow,
        0x26 => UpArrow,
        0x27 => RightArrow,
        0x28 => DownArrow,
        0x2c => PrintScreen,
        0x2d => Insert,
        0x2e => Delete,
        0x6a => KpMultiply,
        0x6b => KpPlus,
        0x6d => KpMinus,
        0x6e => KpDelete,
        0x6f => KpDivide,
        0x90 => NumLock,
        0x91 => ScrollLock,
        0xba => SemiColon,
        0xbb => Equal,
        0xbc => Comma,
        0xbd => Minus,
        0xbe => Dot,
        0xbf => Slash,
        0xc0 => BackQuote,
        0xdb => LeftBracket,
        0xdc => BackSlash,
        0xdd => RightBracket,
        0xde => Quote,
        0xe2 => IntlBackslash,
        _ => Unknown(vk),
    }
}

#[cfg(windows)]
pub(super) use platform::run;

#[cfg(windows)]
mod platform {
    use super::super::{ControllerInput, EventType, Ordering, Platform, Shared};
    use std::{cell::RefCell, ptr::null_mut, sync::Arc};
    use windows_sys::Win32::{System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*};

    thread_local! {
        static CONTROLLER: RefCell<Option<(Arc<Shared>,ControllerInput)>> = const {RefCell::new(None)};
    }

    unsafe extern "system" fn keyboard(code: i32, msg: usize, data: isize) -> isize {
        if code == HC_ACTION as i32
            && CONTROLLER.with(|slot| {
                let Ok(mut state) = slot.try_borrow_mut() else {
                    return false;
                };
                let Some((shared, input)) = state.as_mut() else {
                    return false;
                };
                if !shared.ready.load(Ordering::Relaxed)
                    || shared.is_receiver.load(Ordering::Relaxed)
                {
                    *input = ControllerInput::default();
                    return false;
                }
                let event = &*(data as *const KBDLLHOOKSTRUCT);
                let key = super::key(
                    event.vkCode,
                    event.scanCode,
                    event.flags & LLKHF_EXTENDED != 0,
                );
                let action = match msg as u32 {
                    WM_SYSKEYDOWN | WM_KEYDOWN => EventType::KeyPress(key),
                    WM_SYSKEYUP | WM_KEYUP => EventType::KeyRelease(key),
                    _ => return false,
                };
                input.route(shared, Platform::Windows, action)
            })
        {
            return 1;
        }
        CallNextHookEx(null_mut(), code, msg, data)
    }

    unsafe extern "system" fn mouse(code: i32, msg: usize, data: isize) -> isize {
        if code == HC_ACTION as i32
            && CONTROLLER.with(|slot| {
                let Ok(mut state) = slot.try_borrow_mut() else {
                    return false;
                };
                let Some((shared, input)) = state.as_mut() else {
                    return false;
                };
                if msg as u32 == WM_MOUSEMOVE {
                    let pt = (*(data as *const MSLLHOOKSTRUCT)).pt;
                    input.route(
                        shared,
                        Platform::Windows,
                        EventType::MouseMove {
                            x: pt.x as f64,
                            y: pt.y as f64,
                        },
                    )
                } else {
                    // Raw Input already forwards button transitions and wheel deltas.
                    shared.ready.load(Ordering::Relaxed)
                        && !shared.is_receiver.load(Ordering::Relaxed)
                        && shared.active.load(Ordering::Relaxed)
                }
            })
        {
            return 1;
        }
        CallNextHookEx(null_mut(), code, msg, data)
    }

    pub(crate) fn run(shared: Arc<Shared>) -> Result<(), String> {
        struct Hook(HHOOK);
        impl Drop for Hook {
            fn drop(&mut self) {
                unsafe {
                    UnhookWindowsHookEx(self.0);
                }
            }
        }
        let install = |kind, callback: HOOKPROC| {
            let hook =
                unsafe { SetWindowsHookExW(kind, callback, GetModuleHandleW(null_mut()), 0) };
            if hook.is_null() {
                Err(format!(
                    "Windows input hook {kind}: {}",
                    std::io::Error::last_os_error()
                ))
            } else {
                Ok(Hook(hook))
            }
        };
        let _keyboard = install(WH_KEYBOARD_LL, Some(keyboard))?;
        let _mouse = install(WH_MOUSE_LL, Some(mouse))?;
        CONTROLLER.with(|slot| *slot.borrow_mut() = Some((shared, ControllerInput::default())));
        // GetMessage needs writable storage. A queued window message must
        // never terminate KVM's keyboard and mouse routing.
        let mut msg = MSG::default();
        loop {
            match unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } {
                -1 => {
                    return Err(format!(
                        "Windows input loop: {}",
                        std::io::Error::last_os_error()
                    ))
                }
                0 => return Err("Windows input loop stopped".into()),
                _ => unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_extended_keys_and_keep_unknown_codes() {
        for (vk, scan, ordinary, extended) in [
            (0x0d, 0, Key::Return, Key::KpReturn),
            (0x11, 0, Key::ControlLeft, Key::ControlRight),
            (0x12, 0, Key::Alt, Key::AltGr),
            (0x10, 0x36, Key::ShiftRight, Key::ShiftRight),
            (0x7b, 0, Key::F12, Key::F12),
            (0x69, 0, Key::Kp9, Key::Kp9),
            (0xff, 0, Key::Unknown(0xff), Key::Unknown(0xff)),
        ] {
            assert_eq!(key(vk, scan, false), ordinary);
            assert_eq!(key(vk, scan, true), extended);
        }
    }
}
