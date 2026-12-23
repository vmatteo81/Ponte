//! Windows: hook low-level di mouse e tastiera (catturano e, se serve,
//! bloccano gli eventi) e SendInput per l'iniezione sul client.

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{bail, Result};
use windows_sys::Win32::Foundation::{
    GetLastError, BOOL, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    SECURITY_MAX_SID_SIZE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Power::{
    PowerRegisterSuspendResumeNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, MapVirtualKeyExW, SendInput, ToUnicodeEx,
    VkKeyScanExW, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MAPVK_VSC_TO_VK_EX, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
    VK_LWIN, VK_MENU, VK_NUMLOCK, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetForegroundWindow, GetMessageW,
    GetSystemMetrics, GetWindowThreadProcessId, PostThreadMessageW, SetCursorPos,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, DEVICE_NOTIFY_CALLBACK,
    EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINEVENT_OUTOFCONTEXT, WM_APP, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SYSKEYDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use super::{Injector, Rect, ServerPlatform};
use crate::keys::{self, CharKey, KeySet, Level, WinKey};
use crate::protocol::Button;
use crate::server::engine::{Engine, Input, Verdict};

/// Sfoca il desktop dietro la finestra senza estendere la cornice nativa.
pub fn enable_backdrop(hwnd: HWND) -> bool {
    const WCA_ACCENT_POLICY: u32 = 19;
    const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;

    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
        gradient_color: u32,
        animation_id: u32,
    }

    #[repr(C)]
    struct WindowCompositionAttributeData {
        attribute: u32,
        data: *mut c_void,
        size: usize,
    }

    type SetWindowCompositionAttribute =
        unsafe extern "system" fn(HWND, *const WindowCompositionAttributeData) -> BOOL;

    let user32 = unsafe { GetModuleHandleW(windows_sys::w!("user32.dll")) };
    let symbol = if user32.is_null() {
        None
    } else {
        unsafe { GetProcAddress(user32, windows_sys::s!("SetWindowCompositionAttribute")) }
    };
    let Some(symbol) = symbol else {
        log::info!("Sfondo acrilico non disponibile (SetWindowCompositionAttribute assente)");
        return false;
    };
    // Il simbolo esportato da user32 usa la firma Win32 dichiarata sopra.
    let set_composition: SetWindowCompositionAttribute = unsafe { std::mem::transmute(symbol) };

    let mut policy = AccentPolicy {
        state: ACCENT_ENABLE_ACRYLICBLURBEHIND,
        flags: 0,
        // AABBGGRR: l'acrilico richiede un alpha non nullo. Ponte disegna la tinta fumé.
        gradient_color: 0x01000000,
        animation_id: 0,
    };
    let data = WindowCompositionAttributeData {
        attribute: WCA_ACCENT_POLICY,
        data: std::ptr::from_mut(&mut policy).cast(),
        size: std::mem::size_of::<AccentPolicy>(),
    };
    if unsafe { set_composition(hwnd, &data) } == 0 {
        log::info!("Sfondo acrilico non disponibile (SetWindowCompositionAttribute fallita)");
        return false;
    }

    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            std::ptr::from_ref(&DWMWCP_ROUND).cast(),
            std::mem::size_of_val(&DWMWCP_ROUND) as u32,
        );
    }
    true
}

pub fn message_box(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (t, m) = (wide(title), wide(text));
    unsafe {
        MessageBoxW(null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

pub fn init_process() {
    // Coordinate in pixel fisici anche con scaling al 125/150%.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn virtual_screen() -> Rect {
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        }
    }
}

fn cursor() -> Option<(i32, i32)> {
    let mut p = POINT { x: 0, y: 0 };
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}

/// Layout di tastiera della finestra in primo piano (su Windows è per finestra).
fn foreground_layout() -> HKL {
    unsafe {
        let tid = GetWindowThreadProcessId(GetForegroundWindow(), null_mut());
        GetKeyboardLayout(tid)
    }
}

/// Carattere prodotto dal tasto `code` col layout attivo.
fn char_for(code: u16, level: Level) -> Option<char> {
    let WinKey::Scan {
        scan,
        extended: false,
    } = keys::evdev_to_win(code)?
    else {
        return None;
    };
    unsafe {
        let hkl = foreground_layout();
        let vk = MapVirtualKeyExW(scan as u32, MAPVK_VSC_TO_VK_EX, hkl);
        if vk == 0 {
            return None;
        }
        let mut state = [0u8; 256];
        if level.shift {
            state[VK_SHIFT as usize] = 0x80;
            state[VK_LSHIFT as usize] = 0x80;
        }
        if level.altgr {
            // AltGr per Windows è Ctrl+Alt.
            for vk in [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU] {
                state[vk as usize] = 0x80;
            }
        }
        let mut buf = [0u16; 8];
        // Flag 4: non toccare lo stato dei tasti morti del sistema.
        let n = ToUnicodeEx(
            vk,
            scan as u32,
            state.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as i32,
            4,
            hkl,
        );
        if n <= 0 {
            return None; // nessun carattere o tasto morto
        }
        let mut chars = char::decode_utf16(buf[..n as usize].iter().copied());
        match (chars.next(), chars.next()) {
            (Some(Ok(c)), None) => Some(c),
            _ => None,
        }
    }
}

/// Tasto che produce `ch` col layout della finestra in primo piano.
fn char_key(ch: char) -> Option<CharKey> {
    let mut units = [0u16; 2];
    let [u] = ch.encode_utf16(&mut units) else {
        return None;
    };
    unsafe {
        let hkl = foreground_layout();
        let r = VkKeyScanExW(*u, hkl);
        if r == -1 {
            return None;
        }
        let vk = (r & 0xff) as u32;
        let st = (r >> 8) & 0xff;
        let (shift, ctrl, alt) = (st & 1 != 0, st & 2 != 0, st & 4 != 0);
        if st & !7 != 0 || ctrl != alt {
            return None;
        }
        let scan = MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC, hkl);
        let code = keys::win_to_evdev(vk, scan, false)?;
        (keys::is_text_key(code) || code == 57).then_some(CharKey {
            code,
            level: Level {
                shift,
                altgr: ctrl && alt,
            },
        })
    }
}

// ------------------------------------------------------------------ server

type Slot = Arc<OnceLock<Arc<Engine>>>;
static SLOT: OnceLock<Slot> = OnceLock::new();

thread_local! {
    static DOWN: RefCell<KeySet> = RefCell::new(KeySet::default());
}

fn engine() -> Option<&'static Arc<Engine>> {
    SLOT.get()?.get()
}

pub struct WinPlatform;

impl ServerPlatform for WinPlatform {
    fn bounds(&self) -> Rect {
        virtual_screen()
    }
    fn cursor_pos(&self) -> Option<(i32, i32)> {
        cursor()
    }
    fn warp(&self, x: i32, y: i32) {
        unsafe {
            SetCursorPos(x, y);
        }
    }
    fn capture(&self, _mice: bool, _keyboards: bool) {}
    fn num_lock(&self) -> Option<bool> {
        Some(unsafe { GetKeyState(i32::from(VK_NUMLOCK)) } & 1 != 0)
    }
    fn held(&self, code: u16) -> Option<bool> {
        let vk = match code {
            keys::KEY_LEFTSHIFT => VK_LSHIFT,
            keys::KEY_RIGHTSHIFT => VK_RSHIFT,
            keys::KEY_LEFTCTRL => VK_LCONTROL,
            keys::KEY_RIGHTCTRL => VK_RCONTROL,
            keys::KEY_LEFTALT => VK_LMENU,
            keys::KEY_RIGHTALT => VK_RMENU,
            keys::KEY_LEFTMETA => VK_LWIN,
            keys::KEY_RIGHTMETA => VK_RWIN,
            _ => return None,
        };
        Some(unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
    }
    fn char_for(&self, code: u16, level: Level) -> Option<char> {
        char_for(code, level)
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let ms = &*(lparam as *const MSLLHOOKSTRUCT);
        if ms.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) == 0 {
            if let Some(engine) = engine() {
                let hi = (ms.mouseData >> 16) as u16;
                let xbtn = if hi == 1 {
                    Button::Back
                } else {
                    Button::Forward
                };
                let ev = match wparam as u32 {
                    WM_MOUSEMOVE => Some(Input::MotionAbs {
                        x: ms.pt.x,
                        y: ms.pt.y,
                    }),
                    WM_LBUTTONDOWN => Some(Input::Button {
                        button: Button::Left,
                        down: true,
                    }),
                    WM_LBUTTONUP => Some(Input::Button {
                        button: Button::Left,
                        down: false,
                    }),
                    WM_RBUTTONDOWN => Some(Input::Button {
                        button: Button::Right,
                        down: true,
                    }),
                    WM_RBUTTONUP => Some(Input::Button {
                        button: Button::Right,
                        down: false,
                    }),
                    WM_MBUTTONDOWN => Some(Input::Button {
                        button: Button::Middle,
                        down: true,
                    }),
                    WM_MBUTTONUP => Some(Input::Button {
                        button: Button::Middle,
                        down: false,
                    }),
                    WM_XBUTTONDOWN => Some(Input::Button {
                        button: xbtn,
                        down: true,
                    }),
                    WM_XBUTTONUP => Some(Input::Button {
                        button: xbtn,
                        down: false,
                    }),
                    WM_MOUSEWHEEL => Some(Input::Wheel {
                        dx: 0,
                        dy: hi as i16,
                    }),
                    WM_MOUSEHWHEEL => Some(Input::Wheel {
                        dx: hi as i16,
                        dy: 0,
                    }),
                    _ => None,
                };
                if let Some(ev) = ev {
                    if engine.input(ev) == Verdict::Swallow {
                        return 1;
                    }
                }
            }
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
        if kb.flags & LLKHF_INJECTED == 0 {
            if let Some(engine) = engine() {
                let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                let extended = kb.flags & LLKHF_EXTENDED != 0;
                if let Some(key) = keys::win_to_evdev(kb.vkCode, kb.scanCode, extended) {
                    let repeat = DOWN.with(|d| {
                        let mut d = d.borrow_mut();
                        if down {
                            !d.insert(key)
                        } else {
                            d.remove(key);
                            false
                        }
                    });
                    if engine.windows_key(key, down, repeat, kb.vkCode) == Verdict::Swallow {
                        return 1;
                    }
                }
            }
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn desktop_switch_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    // I rilasci sul desktop protetto possono sfuggire all'hook LL.
    DOWN.with(|d| d.borrow_mut().clear());
    if let Some(e) = engine() {
        e.forget_keys();
    }
}

enum Integrity {
    Level(u32),
    AccessDenied,
    Unknown,
}

fn process_integrity(process: HANDLE) -> Integrity {
    #[repr(C)]
    struct IntegrityLabel {
        label: TOKEN_MANDATORY_LABEL,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }

    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return if GetLastError() == ERROR_ACCESS_DENIED {
                Integrity::AccessDenied
            } else {
                Integrity::Unknown
            };
        }
        let token = OwnedHandle::from_raw_handle(token);
        // Il SID segue l'etichetta e va letto prima che il buffer esca dallo scope.
        let mut buffer = MaybeUninit::<IntegrityLabel>::uninit();
        let mut size = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            buffer.as_mut_ptr().cast(),
            std::mem::size_of::<IntegrityLabel>() as u32,
            &mut size,
        ) == 0
        {
            return Integrity::Unknown;
        }
        let sid = (*buffer.as_ptr()).label.Label.Sid;
        let Some(last) = (*GetSidSubAuthorityCount(sid)).checked_sub(1) else {
            return Integrity::Unknown;
        };
        Integrity::Level(*GetSidSubAuthority(sid, u32::from(last)))
    }
}

fn process_exe(process: HANDLE) -> Option<String> {
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len)
    } == 0
    {
        return None;
    }
    let path = String::from_utf16_lossy(&path[..len as usize]);
    Some(Path::new(&path).file_name()?.to_string_lossy().into_owned())
}

/// Nome dell'eseguibile in primo piano se Windows può nasconderci i suoi tasti.
fn foreground_keys_blocked_by() -> Option<String> {
    static OWN_INTEGRITY: OnceLock<Integrity> = OnceLock::new();
    const UNKNOWN_EXE: &str = "programma in primo piano";

    let window = unsafe { GetForegroundWindow() };
    if window.is_null() {
        return None;
    }
    let mut pid = 0;
    if unsafe { GetWindowThreadProcessId(window, &mut pid) } == 0 || pid == 0 {
        return None;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return (unsafe { GetLastError() } == ERROR_ACCESS_DENIED).then(|| UNKNOWN_EXE.to_owned());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let process = process.as_raw_handle();
    match process_integrity(process) {
        Integrity::AccessDenied => Some(process_exe(process).unwrap_or_else(|| UNKNOWN_EXE.into())),
        Integrity::Level(level)
            if matches!(
                OWN_INTEGRITY.get_or_init(|| process_integrity(unsafe { GetCurrentProcess() })),
                Integrity::Level(own_level) if level > *own_level
            ) =>
        {
            process_exe(process)
        }
        _ => None,
    }
}

unsafe extern "system" fn foreground_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    // Il callback può rientrare durante una chiamata a Windows. Il ciclo dei
    // messaggi esegue il controllo dopo il ritorno dal callback.
    PostThreadMessageW(GetCurrentThreadId(), WM_PONTE_FOREGROUND, 0, 0);
}

/// Messaggio al thread degli hook: il PC si è risvegliato.
const WM_PONTE_RESUMED: u32 = WM_APP + 1;
const WM_PONTE_FOREGROUND: u32 = WM_APP + 2;
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);

unsafe fn install_hooks() -> Option<(HHOOK, HHOOK)> {
    let module = GetModuleHandleW(std::ptr::null());
    let mh = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0);
    let kh = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0);
    if mh.is_null() || kh.is_null() {
        if !mh.is_null() {
            UnhookWindowsHookEx(mh);
        }
        if !kh.is_null() {
            UnhookWindowsHookEx(kh);
        }
        return None;
    }
    Some((mh, kh))
}

/// Sospensione e risveglio del PC. Prima di dormire il controllo torna al
/// server (il client riceve `Leave`); al risveglio si riparte in locale.
unsafe extern "system" fn power_proc(_ctx: *const c_void, kind: u32, _s: *const c_void) -> u32 {
    match kind {
        PBT_APMSUSPEND => {
            if let Some(e) = engine() {
                e.suspend();
                // Lascia allo scrittore il tempo di spedire `Leave` prima che
                // la scheda di rete si spenga.
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
            log::info!("risveglio del server");
            if let Some(e) = engine() {
                e.resume();
            }
            let tid = HOOK_THREAD.load(Ordering::Relaxed);
            if tid != 0 {
                PostThreadMessageW(tid, WM_PONTE_RESUMED, 0, 0);
            }
        }
        _ => {}
    }
    0
}

fn register_power_events() {
    let params = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(power_proc),
        Context: null_mut(),
    }));
    let mut handle = null_mut();
    let err = unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS as _,
            &mut handle,
        )
    };
    if err != 0 {
        log::warn!("notifiche di sospensione non disponibili (errore {err})");
    }
}

pub fn start_capture(slot: Slot) -> Result<Arc<dyn ServerPlatform>> {
    if SLOT.set(slot).is_err() {
        bail!("cattura già avviata");
    }
    let (tx, rx) = crossbeam_channel::bounded::<Result<(), String>>(1);
    std::thread::Builder::new()
        .name("ponte-hooks".into())
        .spawn(move || unsafe {
            let Some(mut hooks) = install_hooks() else {
                let _ = tx.send(Err("SetWindowsHookEx fallita".into()));
                return;
            };
            let desktop_hook = SetWinEventHook(
                EVENT_SYSTEM_DESKTOPSWITCH,
                EVENT_SYSTEM_DESKTOPSWITCH,
                null_mut(),
                Some(desktop_switch_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if desktop_hook.is_null() {
                log::warn!("notifiche di cambio desktop non disponibili (SetWinEventHook fallita)");
            }
            let foreground_hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                null_mut(),
                Some(foreground_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if foreground_hook.is_null() {
                log::warn!(
                    "notifiche di cambio finestra non disponibili (SetWinEventHook fallita)"
                );
            }
            crate::status::keys_blocked_by(foreground_keys_blocked_by());
            HOOK_THREAD.store(GetCurrentThreadId(), Ordering::Relaxed);
            let _ = tx.send(Ok(()));
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                if msg.hwnd.is_null() && msg.message == WM_PONTE_FOREGROUND {
                    crate::status::keys_blocked_by(foreground_keys_blocked_by());
                    continue;
                }
                if msg.hwnd.is_null() && msg.message == WM_PONTE_RESUMED {
                    // Windows può aver tolto gli hook durante la sospensione
                    // senza avvisare: si reinstallano, e i tasti "premuti"
                    // prima di dormire si dimenticano.
                    DOWN.with(|d| d.borrow_mut().clear());
                    UnhookWindowsHookEx(hooks.0);
                    UnhookWindowsHookEx(hooks.1);
                    match install_hooks() {
                        Some(h) => hooks = h,
                        None => log::error!("risveglio: impossibile reinstallare gli hook"),
                    }
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if !desktop_hook.is_null() {
                UnhookWinEvent(desktop_hook);
            }
            if !foreground_hook.is_null() {
                UnhookWinEvent(foreground_hook);
            }
        })?;
    match rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => bail!(e),
        Err(_) => bail!("thread degli hook terminato"),
    }
    register_power_events();
    Ok(Arc::new(WinPlatform))
}

// ------------------------------------------------------------------ client

pub struct SendInputInjector;

impl SendInputInjector {
    pub fn new() -> Self {
        SendInputInjector
    }
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as _,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send(inputs: &[INPUT]) {
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        );
    }
}

impl Injector for SendInputInjector {
    fn screen(&self) -> Rect {
        virtual_screen()
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        cursor()
    }

    fn move_to(&mut self, x: i32, y: i32) {
        let s = virtual_screen();
        let nx = ((x - s.x) as i64 * 65535 / (s.w - 1).max(1) as i64) as i32;
        let ny = ((y - s.y) as i64 * 65535 / (s.h - 1).max(1) as i64) as i32;
        send(&[mouse_input(
            nx,
            ny,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )]);
    }

    fn button(&mut self, button: Button, down: bool) {
        let (flags, data) = match (button, down) {
            (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (Button::Back, true) => (MOUSEEVENTF_XDOWN, 1),
            (Button::Back, false) => (MOUSEEVENTF_XUP, 1),
            (Button::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
            (Button::Forward, false) => (MOUSEEVENTF_XUP, 2),
        };
        send(&[mouse_input(0, 0, data, flags)]);
    }

    fn wheel(&mut self, dx: i16, dy: i16) {
        if dy != 0 {
            send(&[mouse_input(0, 0, dy as i32, MOUSEEVENTF_WHEEL)]);
        }
        if dx != 0 {
            send(&[mouse_input(0, 0, dx as i32, MOUSEEVENTF_HWHEEL)]);
        }
    }

    fn key(&mut self, code: u16, down: bool) {
        let up = if down { 0 } else { KEYEVENTF_KEYUP };
        match keys::evdev_to_win(code) {
            Some(WinKey::Scan { scan, extended }) => {
                let ext = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
                send(&[key_input(0, scan, KEYEVENTF_SCANCODE | ext | up)]);
            }
            Some(WinKey::Vk(vk)) => send(&[key_input(vk, 0, up)]),
            None => log::debug!("tasto {code} non mappato su Windows"),
        }
    }

    fn char_key(&mut self, ch: char) -> Option<CharKey> {
        char_key(ch)
    }

    fn type_char(&mut self, ch: char) -> bool {
        let mut units = [0u16; 2];
        let mut inputs = Vec::with_capacity(4);
        for u in ch.encode_utf16(&mut units).iter() {
            inputs.push(key_input(0, *u, KEYEVENTF_UNICODE));
            inputs.push(key_input(0, *u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
        }
        send(&inputs);
        true
    }
}
