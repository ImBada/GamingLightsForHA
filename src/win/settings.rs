//! The settings window: a modeless dialog built from an in-memory template.
//! Every change applies immediately; the file is written when the window closes.

use std::cell::{Cell, RefCell};

use windows::core::{PCWSTR, HSTRING};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, FrameRect, InvalidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{CheckDlgButton, IsDlgButtonChecked, BST_CHECKED, BST_UNCHECKED, DRAWITEMSTRUCT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateDialogIndirectParamW, DestroyWindow, GetDlgCtrlID, GetDlgItem, GetDlgItemTextW, GetSystemMetrics,
    LoadImageW, MessageBoxW, SendDlgItemMessageW, SendMessageW, SetDlgItemTextW, SetForegroundWindow, ShowWindow,
    IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, MB_ICONWARNING, MB_OK, SM_CXICON, SM_CXSMICON, SW_SHOWNORMAL, WM_CLOSE, WM_COMMAND,
    WM_DESTROY, WM_DRAWITEM, WM_HSCROLL, WM_INITDIALOG, WM_SETICON,
};

use crate::analyze::{ColorMethod, Region};
use crate::config::{self, Config, Trigger, MAX_RATE_HZ, MAX_TRANSITION_MS};
use crate::log;
use crate::mapper::LightTarget;
use crate::shared::{ConnState, EngineState};

use super::app::shared;
use super::dialog::*;
use super::sys::{self, wide};

// Control ids. 2 is IDCANCEL, so Esc and the title-bar X behave like the close button.
const ID_CLOSE: u16 = 2;
const ID_URL: u16 = 101;
const ID_TOKEN: u16 = 102;
const ID_ENTITY: u16 = 103;
const ID_CONNECT: u16 = 104;
const ID_CONN_STATUS: u16 = 105;
const ID_TRIGGER: u16 = 110;
const ID_PROGRAMS: u16 = 111;
const ID_MONITOR: u16 = 112;
const ID_PAUSE_EXT: u16 = 113;
const ID_RESTORE: u16 = 114;
const ID_AUTOSTART: u16 = 115;
const ID_METHOD: u16 = 120;
const ID_REGION: u16 = 121;
const ID_SAT: u16 = 122;
const ID_MIN_B: u16 = 124;
const ID_MAX_B: u16 = 126;
const ID_FOLLOW: u16 = 128;
const ID_WHITE: u16 = 129;
const ID_RATE: u16 = 130;
const ID_TRANSITION: u16 = 132;
const ID_RESPONSE: u16 = 134;
const ID_SWATCH: u16 = 140;
const ID_STATUS: u16 = 141;
const ID_DETAIL: u16 = 142;
const NO_ID: u16 = 0xFFFF;

// Notification codes / messages not worth importing typed constants for.
const BN_CLICKED: u32 = 0;
const CBN_SELCHANGE: u32 = 1;
const EN_KILLFOCUS: u32 = 0x200;
const CB_ADDSTRING: u32 = 0x143;
const CB_GETCURSEL: u32 = 0x147;
const CB_SETCURSEL: u32 = 0x14E;
const EM_SETCUEBANNER: u32 = 0x1501;
const TBM_GETPOS: u32 = 0x400;
const TBM_SETPOS: u32 = 0x405;
const TBM_SETRANGE: u32 = 0x406;
const TBM_SETPAGESIZE: u32 = 0x415;

const TRIGGERS: [(Trigger, &str); 3] = [
    (Trigger::Fullscreen, "전체화면 게임이 실행 중일 때"),
    (Trigger::Programs, "목록의 프로그램이 실행 중일 때"),
    (Trigger::Always, "항상"),
];
const METHODS: [(ColorMethod, &str); 3] = [
    (ColorMethod::Vivid, "선명한 색 우선"),
    (ColorMethod::Dominant, "가장 많이 보이는 색"),
    (ColorMethod::Average, "화면 평균색"),
];
const REGIONS: [(Region, &str); 3] = [(Region::Full, "화면 전체"), (Region::Edges, "가장자리"), (Region::Center, "가운데")];

struct Slider {
    id: u16,
    label: &'static str,
    range: (i32, i32),
    get: fn(&Config) -> i32,
    set: fn(&mut Config, i32),
    show: fn(i32) -> String,
}

const SLIDERS: [Slider; 6] = [
    Slider {
        id: ID_SAT,
        label: "채도 강조",
        range: (0, 100),
        get: |c| c.saturation_boost as i32,
        set: |c, v| c.saturation_boost = v as u8,
        show: |v| format!("{v}%"),
    },
    Slider {
        id: ID_MIN_B,
        label: "최소 밝기",
        range: (1, 100),
        get: |c| c.min_brightness as i32,
        set: |c, v| {
            c.min_brightness = v as u8;
            c.max_brightness = c.max_brightness.max(v as u8);
        },
        show: |v| format!("{v}%"),
    },
    Slider {
        id: ID_MAX_B,
        label: "최대 밝기",
        range: (1, 100),
        get: |c| c.max_brightness as i32,
        set: |c, v| {
            c.max_brightness = v as u8;
            c.min_brightness = c.min_brightness.min(v as u8);
        },
        show: |v| format!("{v}%"),
    },
    Slider {
        id: ID_RATE,
        label: "최대 빈도",
        range: (1, MAX_RATE_HZ as i32),
        get: |c| c.max_rate_hz as i32,
        set: |c, v| c.max_rate_hz = v as u8,
        show: |v| format!("{v}회/초"),
    },
    Slider {
        id: ID_TRANSITION,
        label: "전환 시간",
        range: (0, MAX_TRANSITION_MS as i32 / 50),
        get: |c| c.transition_ms as i32 / 50,
        set: |c, v| c.transition_ms = (v * 50) as u16,
        show: |v| format!("{}ms", v * 50),
    },
    Slider {
        id: ID_RESPONSE,
        label: "반응 속도",
        range: (0, 100),
        get: |c| c.responsiveness as i32,
        set: |c, v| c.responsiveness = v as u8,
        show: |v| v.to_string(),
    },
];

struct Check {
    id: u16,
    get: fn(&Config) -> bool,
    set: fn(&mut Config, bool),
}

const CHECKS: [Check; 4] = [
    Check { id: ID_PAUSE_EXT, get: |c| c.pause_on_external_off, set: |c, v| c.pause_on_external_off = v },
    Check { id: ID_RESTORE, get: |c| c.restore_on_stop, set: |c, v| c.restore_on_stop = v },
    Check { id: ID_FOLLOW, get: |c| c.follow_brightness, set: |c, v| c.follow_brightness = v },
    Check { id: ID_WHITE, get: |c| c.white_for_gray, set: |c, v| c.white_for_gray = v },
];

thread_local! {
    static DIALOG: Cell<isize> = const { Cell::new(0) };
    /// True while controls are being filled, so their notifications are ignored.
    static LOADING: Cell<bool> = const { Cell::new(false) };
    static SWATCH: Cell<Option<[u8; 3]>> = const { Cell::new(None) };
    /// Monitor device names in combo order (index 0 is "auto").
    static MONITORS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn value_id(slider_id: u16) -> u16 {
    slider_id + 1
}

fn template() -> Vec<u32> {
    use Class::*;
    let mut t = Template::new(
        "GamingLights 설정",
        WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | DS_MODALFRAME | DS_CENTER,
        WS_EX_APPWINDOW,
        (400, 252),
        "Malgun Gothic",
        9,
    );
    let label = |t: &mut Template, text: &str, x: i16, y: i16| t.add(Static, text, NO_ID, SS_LEFT | SS_CENTERIMAGE, (x, y, 42, 12));
    let edit = ES_AUTOHSCROLL | WS_BORDER | WS_TABSTOP;
    let combo = CBS_DROPDOWNLIST | WS_VSCROLL | WS_TABSTOP;
    let check = BS_AUTOCHECKBOX | WS_TABSTOP;

    // Left column ---------------------------------------------------------------------------
    t.add(Button, "Home Assistant", NO_ID, BS_GROUPBOX, (7, 5, 190, 94));
    label(&mut t, "주소", 15, 17);
    t.add(Edit, "", ID_URL, edit | WS_GROUP, (58, 17, 131, 12));
    label(&mut t, "토큰", 15, 33);
    t.add(Edit, "", ID_TOKEN, edit | ES_PASSWORD, (58, 33, 131, 12));
    label(&mut t, "엔티티", 15, 49);
    t.add(Edit, "", ID_ENTITY, edit, (58, 49, 131, 12));
    t.add(Button, "연결", ID_CONNECT, BS_PUSHBUTTON | WS_TABSTOP, (58, 65, 50, 14));
    t.add(Static, "", ID_CONN_STATUS, SS_LEFT | SS_ENDELLIPSIS, (15, 84, 174, 10));

    t.add(Button, "동작", NO_ID, BS_GROUPBOX, (7, 104, 190, 112));
    label(&mut t, "켜는 조건", 15, 116);
    t.add(ComboBox, "", ID_TRIGGER, combo | WS_GROUP, (58, 116, 131, 100));
    label(&mut t, "게임 목록", 15, 132);
    t.add(Edit, "", ID_PROGRAMS, edit, (58, 132, 131, 12));
    t.add(Static, "쉼표로 구분, 예: eldenring.exe", NO_ID, SS_LEFT, (59, 146, 130, 10));
    label(&mut t, "모니터", 15, 158);
    t.add(ComboBox, "", ID_MONITOR, combo, (58, 158, 131, 100));
    t.add(Button, "다른 곳에서 조명을 끄면 일시정지", ID_PAUSE_EXT, check, (15, 175, 174, 10));
    t.add(Button, "게임이 끝나면 원래 조명으로 되돌리기", ID_RESTORE, check, (15, 188, 174, 10));
    t.add(Button, "Windows 시작 시 자동 실행", ID_AUTOSTART, check, (15, 201, 174, 10));

    // Right column --------------------------------------------------------------------------
    t.add(Button, "색과 밝기", NO_ID, BS_GROUPBOX, (203, 5, 190, 126));
    label(&mut t, "색 추출", 211, 17);
    t.add(ComboBox, "", ID_METHOD, combo | WS_GROUP, (254, 17, 131, 100));
    label(&mut t, "분석 영역", 211, 33);
    t.add(ComboBox, "", ID_REGION, combo, (254, 33, 131, 100));
    let slider_row = |t: &mut Template, s: &Slider, y: i16| {
        label(t, s.label, 211, y);
        t.add(Trackbar, "", s.id, TBS_NOTICKS | TBS_BOTH | WS_TABSTOP, (252, y - 1, 104, 14));
        t.add(Static, "", value_id(s.id), SS_RIGHT | SS_CENTERIMAGE, (356, y, 30, 12));
    };
    slider_row(&mut t, &SLIDERS[0], 50);
    slider_row(&mut t, &SLIDERS[1], 66);
    slider_row(&mut t, &SLIDERS[2], 82);
    t.add(Button, "화면 밝기에 맞춰 밝기 조절", ID_FOLLOW, check, (211, 99, 174, 10));
    t.add(Button, "색이 옅은 장면은 백색(색온도)으로", ID_WHITE, check, (211, 113, 174, 10));

    t.add(Button, "전송", NO_ID, BS_GROUPBOX, (203, 136, 190, 80));
    slider_row(&mut t, &SLIDERS[3], 148);
    slider_row(&mut t, &SLIDERS[4], 164);
    slider_row(&mut t, &SLIDERS[5], 180);
    t.add(Static, "Zigbee 부하를 생각해 초당 3~5회 이하를 권장", NO_ID, SS_LEFT, (211, 199, 178, 10));

    // Status row ----------------------------------------------------------------------------
    t.add(Static, "", ID_SWATCH, SS_OWNERDRAW, (7, 223, 22, 22));
    t.add(Static, "", ID_STATUS, SS_LEFT | SS_ENDELLIPSIS, (35, 223, 300, 10));
    t.add(Static, "", ID_DETAIL, SS_LEFT | SS_ENDELLIPSIS, (35, 235, 300, 10));
    t.add(Button, "닫기", ID_CLOSE, BS_DEFPUSHBUTTON | WS_TABSTOP, (343, 227, 50, 14));
    t.build()
}

pub fn hwnd() -> Option<HWND> {
    let raw = DIALOG.get();
    (raw != 0).then_some(HWND(raw as *mut _))
}

fn hinstance() -> Option<HINSTANCE> {
    unsafe { GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0)) }
}

pub fn open() {
    unsafe {
        if let Some(h) = hwnd() {
            let _ = ShowWindow(h, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(h);
            return;
        }
        let tpl = template();
        match CreateDialogIndirectParamW(hinstance(), tpl.as_ptr().cast(), None, Some(dlg_proc), LPARAM(0)) {
            Ok(h) => {
                let _ = ShowWindow(h, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(h);
            }
            Err(e) => log!("설정 창을 열 수 없습니다: {e}"),
        }
    }
}

/// Applies pending edits, saves and closes the window (no-op if it is not open).
pub fn close() {
    if let Some(h) = hwnd() {
        unsafe { close_dialog(h) };
    }
}

/// Updates the live status area (called whenever the shared status changes).
pub fn refresh() {
    if let Some(h) = hwnd() {
        unsafe { refresh_status(h) };
    }
}

unsafe extern "system" fn dlg_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    match msg {
        WM_INITDIALOG => {
            DIALOG.set(h.0 as isize);
            init(h);
            1
        }
        WM_COMMAND => {
            on_command(h, (wp.0 & 0xffff) as u16, ((wp.0 >> 16) & 0xffff) as u32);
            0
        }
        WM_HSCROLL => {
            if lp.0 != 0 {
                on_slider(h, GetDlgCtrlID(HWND(lp.0 as *mut _)) as u16);
            }
            0
        }
        WM_DRAWITEM => {
            draw_swatch(&*(lp.0 as *const DRAWITEMSTRUCT));
            1
        }
        WM_CLOSE => {
            close_dialog(h);
            1
        }
        WM_DESTROY => {
            DIALOG.set(0);
            0
        }
        _ => 0,
    }
}

// --- small control helpers ---------------------------------------------------------------------

unsafe fn text(h: HWND, id: u16) -> String {
    let mut buf = vec![0u16; 4096];
    let n = GetDlgItemTextW(h, id as i32, &mut buf) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

unsafe fn set_text(h: HWND, id: u16, s: &str) {
    let _ = SetDlgItemTextW(h, id as i32, &HSTRING::from(s));
}

/// Avoids repainting (and flicker) when the text is unchanged.
unsafe fn set_text_if_changed(h: HWND, id: u16, s: &str) {
    if text(h, id) != s {
        set_text(h, id, s);
    }
}

unsafe fn send(h: HWND, id: u16, msg: u32, wp: usize, lp: isize) -> isize {
    SendDlgItemMessageW(h, id as i32, msg, WPARAM(wp), LPARAM(lp)).0
}

unsafe fn fill_combo(h: HWND, id: u16, items: impl IntoIterator<Item = String>, selected: usize) {
    for item in items {
        let w = wide(&item);
        send(h, id, CB_ADDSTRING, 0, w.as_ptr() as isize);
    }
    send(h, id, CB_SETCURSEL, selected, 0);
}

unsafe fn combo_index(h: HWND, id: u16) -> usize {
    send(h, id, CB_GETCURSEL, 0, 0).max(0) as usize
}

unsafe fn checked(h: HWND, id: u16) -> bool {
    IsDlgButtonChecked(h, id as i32) == BST_CHECKED.0
}

unsafe fn set_checked(h: HWND, id: u16, on: bool) {
    let _ = CheckDlgButton(h, id as i32, if on { BST_CHECKED } else { BST_UNCHECKED });
}

unsafe fn set_cue(h: HWND, id: u16, cue: &str) {
    let w = wide(cue);
    send(h, id, EM_SETCUEBANNER, 1, w.as_ptr() as isize);
}

unsafe fn slider_pos(h: HWND, id: u16) -> i32 {
    send(h, id, TBM_GETPOS, 0, 0) as i32
}

unsafe fn set_slider(h: HWND, s: &Slider, value: i32) {
    send(h, s.id, TBM_SETPOS, 1, value as isize);
    set_text(h, value_id(s.id), &(s.show)(value));
}

// --- behaviour ---------------------------------------------------------------------------------

unsafe fn init(h: HWND) {
    LOADING.set(true);
    let cfg = shared().config();

    set_text(h, ID_URL, &cfg.ha_url);
    set_text(h, ID_TOKEN, &cfg.token);
    set_text(h, ID_ENTITY, &cfg.entity_id);
    set_cue(h, ID_URL, "http://homeassistant.local:8123");
    set_cue(h, ID_TOKEN, "장기 액세스 토큰");
    set_cue(h, ID_ENTITY, "light.…");
    set_cue(h, ID_PROGRAMS, "비워 두면 전체화면만 감지");

    let pick = |pos: Option<usize>| pos.unwrap_or(0);
    fill_combo(h, ID_TRIGGER, TRIGGERS.iter().map(|t| t.1.to_string()), pick(TRIGGERS.iter().position(|t| t.0 == cfg.trigger)));
    fill_combo(h, ID_METHOD, METHODS.iter().map(|t| t.1.to_string()), pick(METHODS.iter().position(|t| t.0 == cfg.method)));
    fill_combo(h, ID_REGION, REGIONS.iter().map(|t| t.1.to_string()), pick(REGIONS.iter().position(|t| t.0 == cfg.region)));

    let monitors = sys::monitors();
    let mut devices: Vec<String> = monitors.iter().map(|m| m.device.clone()).collect();
    let mut labels: Vec<String> = vec!["자동 (게임이 있는 모니터)".into()];
    labels.extend(monitors.iter().map(|m| m.label.clone()));
    if !cfg.monitor.is_empty() && !devices.iter().any(|d| d.eq_ignore_ascii_case(&cfg.monitor)) {
        devices.push(cfg.monitor.clone());
        labels.push(format!("{} (연결 안 됨)", cfg.monitor));
    }
    let selected = devices.iter().position(|d| d.eq_ignore_ascii_case(&cfg.monitor)).map_or(0, |i| i + 1);
    fill_combo(h, ID_MONITOR, labels, if cfg.monitor.is_empty() { 0 } else { selected });
    MONITORS.with(|m| *m.borrow_mut() = devices);

    set_text(h, ID_PROGRAMS, &cfg.programs_text());
    for c in &CHECKS {
        set_checked(h, c.id, (c.get)(&cfg));
    }
    set_checked(h, ID_AUTOSTART, sys::autostart_enabled());

    for s in &SLIDERS {
        send(h, s.id, TBM_SETRANGE, 0, ((s.range.1 << 16) | (s.range.0 & 0xffff)) as isize);
        send(h, s.id, TBM_SETPAGESIZE, 0, ((s.range.1 - s.range.0) / 10).max(1) as isize);
        set_slider(h, s, (s.get)(&cfg));
    }

    if let Some(inst) = hinstance() {
        let res = PCWSTR(std::ptr::without_provenance(1)); // MAKEINTRESOURCE(1)
        for (kind, metric) in [(1usize, SM_CXICON), (0usize, SM_CXSMICON)] {
            let size = GetSystemMetrics(metric);
            if let Ok(icon) = LoadImageW(Some(inst), res, IMAGE_ICON, size, size, LR_DEFAULTCOLOR | LR_SHARED) {
                SendMessageW(h, WM_SETICON, Some(WPARAM(kind)), Some(LPARAM(icon.0 as isize)));
            }
        }
    }

    LOADING.set(false);
    refresh_status(h);
}

unsafe fn on_command(h: HWND, id: u16, code: u32) {
    if LOADING.get() {
        return;
    }
    let shared = shared();
    match (id, code) {
        (ID_CLOSE, BN_CLICKED) => close_dialog(h),
        (ID_CONNECT, BN_CLICKED) => {
            apply_connection(h, true);
            save();
        }
        (ID_TRIGGER, CBN_SELCHANGE) => {
            let trigger = TRIGGERS[combo_index(h, id).min(TRIGGERS.len() - 1)].0;
            shared.update_config(|c| c.trigger = trigger);
        }
        (ID_METHOD, CBN_SELCHANGE) => {
            let method = METHODS[combo_index(h, id).min(METHODS.len() - 1)].0;
            shared.update_config(|c| c.method = method);
        }
        (ID_REGION, CBN_SELCHANGE) => {
            let region = REGIONS[combo_index(h, id).min(REGIONS.len() - 1)].0;
            shared.update_config(|c| c.region = region);
        }
        (ID_MONITOR, CBN_SELCHANGE) => {
            let i = combo_index(h, id);
            let device = if i == 0 { String::new() } else { MONITORS.with(|m| m.borrow().get(i - 1).cloned()).unwrap_or_default() };
            shared.update_config(|c| c.monitor = device);
        }
        (ID_PROGRAMS, EN_KILLFOCUS) => apply_programs(h),
        (ID_AUTOSTART, BN_CLICKED) => {
            let on = checked(h, id);
            if let Err(e) = sys::set_autostart(on) {
                set_checked(h, id, !on);
                MessageBoxW(Some(h), &HSTRING::from(e), &HSTRING::from("GamingLights"), MB_OK | MB_ICONWARNING);
            }
        }
        (_, BN_CLICKED) => {
            if let Some(c) = CHECKS.iter().find(|c| c.id == id) {
                let on = checked(h, id);
                shared.update_config(|cfg| (c.set)(cfg, on));
            }
        }
        _ => {}
    }
}

unsafe fn on_slider(h: HWND, id: u16) {
    let Some(s) = SLIDERS.iter().find(|s| s.id == id) else { return };
    let pos = slider_pos(h, id);
    shared().update_config(|c| (s.set)(c, pos));
    set_text(h, value_id(id), &(s.show)(pos));
    // Keep min ≤ max visible on both sliders.
    let cfg = shared().config();
    for other in SLIDERS.iter().filter(|o| o.id != id && (o.id == ID_MIN_B || o.id == ID_MAX_B)) {
        let v = (other.get)(&cfg);
        if slider_pos(h, other.id) != v {
            set_slider(h, other, v);
        }
    }
}

unsafe fn apply_programs(h: HWND) {
    let typed = text(h, ID_PROGRAMS);
    shared().update_config(|c| c.set_programs_text(&typed));
    let normalized = shared().config().programs_text();
    if normalized != typed {
        LOADING.set(true);
        set_text(h, ID_PROGRAMS, &normalized);
        LOADING.set(false);
    }
}

/// Applies address/token/entity. `force` reconnects even if nothing changed (the Connect button).
unsafe fn apply_connection(h: HWND, force: bool) {
    let (url, token, entity) = (text(h, ID_URL), text(h, ID_TOKEN), text(h, ID_ENTITY));
    let shared = shared();
    let before = shared.config();
    let changed =
        before.ha_url != url.trim() || before.token != token.trim() || before.entity_id != entity.trim();
    if changed {
        shared.update_config(|c| {
            c.ha_url = url.trim().to_string();
            c.token = token.trim().to_string();
            c.entity_id = entity.trim().to_string();
        });
    } else if force {
        shared.reconnect();
    }
}

unsafe fn close_dialog(h: HWND) {
    apply_programs(h);
    apply_connection(h, false);
    save();
    // Focus changes while the window is torn down must not be treated as edits.
    LOADING.set(true);
    DIALOG.set(0);
    let _ = DestroyWindow(h);
}

fn save() {
    if let Err(e) = shared().config().save(&config::config_path()) {
        log!("설정 저장 실패: {e}");
    }
}

fn describe_target(t: &LightTarget) -> String {
    let color = match *t {
        LightTarget::Color { rgb, .. } => format!("RGB {},{},{}", rgb[0], rgb[1], rgb[2]),
        LightTarget::White { kelvin, .. } => format!("백색 {kelvin}K"),
    };
    format!("{color} · 밝기 {}%", (t.brightness() as f32 / 255.0 * 100.0).round())
}

unsafe fn refresh_status(h: HWND) {
    let st = shared().status();
    let conn = match &st.conn {
        ConnState::Connected => format!("연결됨 · Home Assistant {}", st.ha_version),
        ConnState::Connecting => "연결하는 중…".into(),
        ConnState::NotConfigured => "주소와 토큰을 입력하고 [연결]을 누르세요".into(),
        ConnState::AuthFailed => "인증 실패: 토큰을 확인하세요".into(),
        ConnState::EntityMissing => "이 엔티티를 찾을 수 없습니다".into(),
        ConnState::Error(e) => format!("연결 실패: {e}"),
    };
    set_text_if_changed(h, ID_CONN_STATUS, &conn);
    set_text_if_changed(h, ID_STATUS, &st.summary());

    let detail = if let Some(e) = &st.service_error {
        format!("Home Assistant 오류: {e}")
    } else if let Some(t) = &st.last_sent {
        let mut s = format!("마지막 전송: {}", describe_target(t));
        if st.engine == EngineState::Active {
            s.push_str(&format!(" · {:.1}회/초 · 캡처 {:.0}fps", st.send_rate, st.capture_fps));
        }
        s
    } else {
        "아직 조명에 보낸 색이 없습니다".into()
    };
    set_text_if_changed(h, ID_DETAIL, &detail);

    let swatch = st.last_sent.map(|t| t.preview_rgb());
    if SWATCH.get() != swatch {
        SWATCH.set(swatch);
        if let Ok(ctl) = GetDlgItem(Some(h), ID_SWATCH as i32) {
            let _ = InvalidateRect(Some(ctl), None, false);
        }
    }
}

unsafe fn draw_swatch(dis: &DRAWITEMSTRUCT) {
    if dis.CtlID != ID_SWATCH as u32 {
        return;
    }
    let rgb = |c: [u8; 3]| COLORREF(c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16);
    let fill = CreateSolidBrush(rgb(SWATCH.get().unwrap_or([48, 48, 48])));
    FillRect(dis.hDC, &dis.rcItem, fill);
    let _ = DeleteObject(fill.into());
    let frame = CreateSolidBrush(rgb([128, 128, 128]));
    FrameRect(dis.hDC, &dis.rcItem, frame);
    let _ = DeleteObject(frame.into());
}
