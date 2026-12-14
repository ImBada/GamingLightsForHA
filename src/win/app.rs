//! Process entry on Windows: single instance, hidden window, tray icon, worker threads.

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::{InitCommonControlsEx, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{self, Config};
use crate::shared::{lock, ConnState, EngineState, Shared};
use crate::{ha, log, logging};

use super::icon::{self, IconStyle};
use super::{engine, settings};

const WM_TRAY: u32 = WM_APP + 1;
const WM_STATUS: u32 = WM_APP + 2;
const WM_SHOW_SETTINGS: u32 = WM_APP + 3;
const CLASS_NAME: PCWSTR = w!("GamingLightsForHA.Main");
const TRAY_ID: u32 = 1;
const TIMER_TRAY_RETRY: usize = 1;

const IDM_TOGGLE: usize = 1;
const IDM_RESUME: usize = 2;
const IDM_SETTINGS: usize = 3;
const IDM_EXIT: usize = 4;

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

pub fn shared() -> &'static Arc<Shared> {
    SHARED.get().expect("shared state is initialized in run()")
}

thread_local! {
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static TRAY_ICON: Cell<isize> = const { Cell::new(0) };
    static TRAY_STYLE: Cell<Option<IconStyle>> = const { Cell::new(None) };
    static TRAY_TIP: RefCell<String> = const { RefCell::new(String::new()) };
    static MAIN_WINDOW: Cell<isize> = const { Cell::new(0) };
    static SHUT_DOWN: Cell<bool> = const { Cell::new(false) };
}

pub fn run() {
    logging::init(&config::app_dir().join("log.txt"));
    unsafe {
        // The manifest already asks for per-monitor DPI awareness; this covers a missing manifest.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let _instance = CreateMutexW(None, true, w!("Local\\GamingLightsForHA"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Already running: bring up its settings window instead.
            if let Ok(h) = FindWindowW(CLASS_NAME, PCWSTR::null()) {
                // We own the user's last input; let the running copy take the foreground.
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                let _ = AllowSetForegroundWindow(pid);
                let _ = PostMessageW(Some(h), WM_SHOW_SETTINGS, WPARAM(0), LPARAM(0));
            }
            return;
        }
        log!("GamingLights {} 시작", env!("CARGO_PKG_VERSION"));

        let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
        });

        let cfg = Config::load(&config::config_path());
        let needs_setup = cfg.token.is_empty();
        let shared = Arc::new(Shared::new(cfg));
        let _ = SHARED.set(shared.clone());

        let Some(hwnd) = create_main_window() else {
            log!("메인 창을 만들 수 없습니다");
            return;
        };
        MAIN_WINDOW.set(hwnd.0 as isize);
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let raw = hwnd.0 as isize;
        shared.set_ui_notifier(Box::new(move || {
            let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_STATUS, WPARAM(0), LPARAM(0));
        }));
        tray_add(hwnd);
        // Lock/unlock notifications (WM_WTSSESSION_CHANGE): a locked PC ends the session.
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);

        let spawn = |name: &str, f: fn(Arc<Shared>)| {
            let s = shared.clone();
            std::thread::Builder::new().name(name.into()).spawn(move || f(s)).expect("spawn worker thread");
        };
        spawn("engine", engine::run);
        spawn("home-assistant", ha::run);

        if needs_setup {
            settings::open();
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if let Some(dlg) = settings::hwnd() {
                if IsDialogMessageW(dlg, &msg).as_bool() {
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        shutdown();
    }
}

fn hinstance() -> HINSTANCE {
    unsafe { GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).unwrap_or_default() }
}

unsafe fn create_main_window() -> Option<HWND> {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance(),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    if RegisterClassExW(&class) == 0 {
        return None;
    }
    // A hidden top-level window (not message-only) so it also receives "TaskbarCreated".
    CreateWindowExW(
        WINDOW_EX_STYLE(0),
        CLASS_NAME,
        w!("GamingLights"),
        WS_OVERLAPPED,
        0,
        0,
        0,
        0,
        None,
        None,
        Some(hinstance()),
        None,
    )
    .ok()
}

unsafe extern "system" fn wnd_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match (lp.0 & 0xffff) as u32 {
                WM_LBUTTONUP => settings::open(),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(h),
                _ => {}
            }
            LRESULT(0)
        }
        WM_STATUS => {
            shared().ui_refreshed();
            refresh_tray();
            settings::refresh();
            LRESULT(0)
        }
        WM_SHOW_SETTINGS => {
            settings::open();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_TRAY_RETRY => {
            let _ = KillTimer(Some(h), TIMER_TRAY_RETRY);
            tray_add(h);
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            match wp.0 as u32 {
                PBT_APMSUSPEND => {
                    log!("절전 모드 진입");
                    shared().suspended.store(true, Ordering::SeqCst);
                    shared().wake_workers();
                    wait_for_session_end(Duration::from_millis(1500));
                }
                PBT_APMRESUMEAUTOMATIC => {
                    log!("절전 모드 해제");
                    shared().suspended.store(false, Ordering::SeqCst);
                    shared().reconnect();
                    shared().wake_workers();
                }
                _ => {}
            }
            LRESULT(1)
        }
        WM_WTSSESSION_CHANGE => {
            let locked = match wp.0 as u32 {
                WTS_SESSION_LOCK => Some(true),
                WTS_SESSION_UNLOCK => Some(false),
                _ => None,
            };
            if let Some(locked) = locked {
                log!("{}", if locked { "PC 잠금" } else { "PC 잠금 해제" });
                shared().locked.store(locked, Ordering::SeqCst);
                shared().wake_workers();
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wp.0 != 0 {
                shutdown();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if m != 0 && m == TASKBAR_CREATED.get() => {
            // Explorer restarted: the icon has to be added again.
            tray_add(h);
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

/// Gives the engine and the HA client a moment to end the session and restore the light.
fn wait_for_session_end(max: Duration) {
    let deadline = Instant::now() + max;
    while Instant::now() < deadline {
        if lock(&shared().ctl).session.is_none() {
            std::thread::sleep(Duration::from_millis(300));
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

unsafe fn show_menu(h: HWND) {
    let st = shared().status();
    let enabled = shared().config().enabled;
    let Ok(menu) = CreatePopupMenu() else { return };
    let mut summary = st.summary();
    if summary.chars().count() > 48 {
        summary = summary.chars().take(47).collect::<String>() + "…";
    }
    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(summary));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING | if enabled { MF_CHECKED } else { MF_UNCHECKED }, IDM_TOGGLE, w!("조명 연동 사용"));
    if st.engine == EngineState::PausedExternal {
        let _ = AppendMenuW(menu, MF_STRING, IDM_RESUME, w!("다시 시작"));
    }
    let _ = AppendMenuW(menu, MF_STRING | MF_DEFAULT, IDM_SETTINGS, w!("설정…"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, IDM_EXIT, w!("종료"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    // Required so the menu closes when clicking elsewhere.
    let _ = SetForegroundWindow(h);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, None, h, None).0;
    let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);

    match cmd as usize {
        IDM_TOGGLE => {
            shared().update_config(|c| c.enabled = !c.enabled);
            save_config();
        }
        IDM_RESUME => {
            shared().resume.store(true, Ordering::SeqCst);
            shared().wake_workers();
        }
        IDM_SETTINGS => settings::open(),
        IDM_EXIT => {
            // Restore the light and remove the icon before the window goes away.
            shutdown();
            let _ = DestroyWindow(h);
        }
        _ => {}
    }
}

fn save_config() {
    if let Err(e) = shared().config().save(&config::config_path()) {
        log!("설정 저장 실패: {e}");
    }
}

fn tray_data(h: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: h,
        uID: TRAY_ID,
        uCallbackMessage: WM_TRAY,
        ..Default::default()
    }
}

unsafe fn tray_add(h: HWND) {
    if tray_update(h, true) {
        let _ = KillTimer(Some(h), TIMER_TRAY_RETRY);
    } else {
        // Right after login the taskbar may not be ready yet: try again shortly
        // ("TaskbarCreated" also triggers a retry).
        SetTimer(Some(h), TIMER_TRAY_RETRY, 2000, None);
    }
}

fn icon_style() -> IconStyle {
    let st = shared().status();
    if st.engine == EngineState::Disabled {
        return IconStyle::Disabled;
    }
    match st.conn {
        ConnState::Connected => {}
        ConnState::Connecting => return IconStyle::Waiting,
        _ => return IconStyle::Problem,
    }
    match st.engine {
        EngineState::Active if st.capture_error.is_some() => IconStyle::Problem,
        EngineState::Active => {
            // Coarse steps so tiny color changes don't rebuild the icon.
            let c = st.last_sent.map_or([255, 255, 255], |t| t.preview_rgb());
            IconStyle::Active(c.map(|v| v & 0xF0 | 0x08))
        }
        EngineState::PausedExternal => IconStyle::Paused,
        _ => IconStyle::Waiting,
    }
}

fn refresh_tray() {
    let raw = MAIN_WINDOW.get();
    if raw != 0 {
        unsafe { tray_update(HWND(raw as *mut _), false) };
    }
}

/// Adds the tray icon (`add`) or updates its picture and tooltip when they changed.
/// Returns false if the shell refused.
unsafe fn tray_update(h: HWND, add: bool) -> bool {
    let style = icon_style();
    let tip = format!("GamingLights\n{}", shared().status().summary());
    let style_changed = add || TRAY_STYLE.get() != Some(style);
    if !style_changed && TRAY_TIP.with(|t| *t.borrow() == tip) {
        return true;
    }
    let mut data = tray_data(h);
    data.uFlags = NIF_TIP | if add { NIF_MESSAGE } else { Default::default() };
    let units: Vec<u16> = tip.encode_utf16().take(data.szTip.len() - 1).collect();
    data.szTip[..units.len()].copy_from_slice(&units);
    let new_icon = if style_changed { icon::create(style, GetSystemMetrics(SM_CXSMICON)) } else { None };
    if let Some(icon) = new_icon {
        data.uFlags |= NIF_ICON;
        data.hIcon = icon;
    }
    // NIM_ADD can report failure (timeout) although the icon was added: then NIM_MODIFY works.
    let ok = (add && Shell_NotifyIconW(NIM_ADD, &data).as_bool()) || Shell_NotifyIconW(NIM_MODIFY, &data).as_bool();
    if ok {
        TRAY_STYLE.set(Some(style));
        TRAY_TIP.with(|t| *t.borrow_mut() = tip);
        if let Some(icon) = new_icon {
            let old = TRAY_ICON.replace(icon.0 as isize);
            if old != 0 {
                let _ = DestroyIcon(HICON(old as *mut _));
            }
        }
    } else if let Some(icon) = new_icon {
        let _ = DestroyIcon(icon);
    }
    ok
}

unsafe fn tray_remove() {
    let raw = MAIN_WINDOW.get();
    if raw != 0 {
        let _ = Shell_NotifyIconW(NIM_DELETE, &tray_data(HWND(raw as *mut _)));
    }
}

/// Saves settings, ends the session (restoring the light) and removes the tray icon.
fn shutdown() {
    if SHUT_DOWN.replace(true) {
        return;
    }
    settings::close();
    save_config();
    let shared = shared();
    shared.quit.store(true, Ordering::SeqCst);
    shared.wake_workers();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !shared.ha_done.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe { tray_remove() };
    log!("종료");
}
