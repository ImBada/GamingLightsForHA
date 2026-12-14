//! State shared by the UI thread, the capture engine and the Home Assistant client.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use crate::config::Config;
use crate::mapper::LightTarget;

#[derive(Clone, Debug, Default, PartialEq)]
pub enum ConnState {
    #[default]
    NotConfigured,
    Connecting,
    Connected,
    EntityMissing,
    AuthFailed,
    Error(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EngineState {
    #[default]
    Disabled,
    /// Enabled, waiting for a game (or for Home Assistant).
    Waiting,
    Active,
    /// The light was switched off from elsewhere during this game session.
    PausedExternal,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub conn: ConnState,
    pub ha_version: String,
    pub engine: EngineState,
    pub light_on: Option<bool>,
    pub last_sent: Option<LightTarget>,
    pub send_rate: f32,
    pub capture_fps: f32,
    pub capture_error: Option<String>,
    pub service_error: Option<String>,
    /// Executable in the foreground that triggered the session.
    pub game: Option<String>,
}

impl Status {
    /// One-line description for the tray tooltip and the settings window.
    pub fn summary(&self) -> String {
        if self.engine == EngineState::Disabled {
            return "연동 꺼짐".into();
        }
        match &self.conn {
            ConnState::NotConfigured => return "Home Assistant 설정이 필요합니다".into(),
            ConnState::Connecting => return "Home Assistant에 연결하는 중…".into(),
            ConnState::AuthFailed => return "인증 실패: 토큰을 확인하세요".into(),
            ConnState::EntityMissing => return "조명 엔티티를 찾을 수 없습니다".into(),
            ConnState::Error(e) => return format!("연결 오류: {e}"),
            ConnState::Connected => {}
        }
        match self.engine {
            EngineState::Disabled => "연동 꺼짐".into(),
            EngineState::Waiting => "게임 대기 중".into(),
            EngineState::PausedExternal => "일시정지: 조명이 다른 곳에서 꺼졌습니다".into(),
            EngineState::Active => match (&self.capture_error, &self.game) {
                (Some(e), _) => format!("화면 캡처 오류: {e}"),
                (None, Some(game)) => format!("동작 중 · {game}"),
                (None, None) => "동작 중".into(),
            },
        }
    }
}

/// Engine → HA client hand-off. `target` is latest-wins.
#[derive(Debug, Default)]
pub struct LightCtl {
    /// Set while the engine runs a sync session; a new id means a new session.
    pub session: Option<u64>,
    pub target: Option<LightTarget>,
    /// Set by the HA client when somebody else switched the light off.
    pub external_off: bool,
}

#[derive(Default)]
pub struct Signal {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl Signal {
    pub fn notify(&self) {
        *lock(&self.flag) = true;
        self.cv.notify_all();
    }

    /// Waits until notified or the timeout passes. Returns true if notified.
    pub fn wait(&self, timeout: Duration) -> bool {
        let guard = lock(&self.flag);
        let (mut guard, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |set| !*set)
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }
}

pub struct Shared {
    config: Mutex<Config>,
    /// Bumped on every settings change.
    pub config_rev: AtomicU64,
    /// Bumped whenever the HA address, token or entity changes (forces a reconnect).
    pub conn_rev: AtomicU64,
    status: Mutex<Status>,
    pub ctl: Mutex<LightCtl>,
    pub quit: AtomicBool,
    /// Set by the tray "resume" action; consumed by the engine.
    pub resume: AtomicBool,
    /// The PC is going to sleep: end the session now.
    pub suspended: AtomicBool,
    /// The Windows session is locked: nobody is playing.
    pub locked: AtomicBool,
    pub engine_done: AtomicBool,
    pub ha_done: AtomicBool,
    pub engine_signal: Signal,
    pub ha_signal: Signal,
    ui_notify: OnceLock<Box<dyn Fn() + Send + Sync>>,
    ui_pending: AtomicBool,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub fn new(config: Config) -> Self {
        Self {
            config: Mutex::new(config),
            config_rev: AtomicU64::new(0),
            conn_rev: AtomicU64::new(0),
            status: Mutex::new(Status::default()),
            ctl: Mutex::new(LightCtl::default()),
            quit: AtomicBool::new(false),
            resume: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            locked: AtomicBool::new(false),
            engine_done: AtomicBool::new(false),
            ha_done: AtomicBool::new(false),
            engine_signal: Signal::default(),
            ha_signal: Signal::default(),
            ui_notify: OnceLock::new(),
            ui_pending: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> Config {
        lock(&self.config).clone()
    }

    /// Applies a settings change and wakes the worker threads.
    pub fn update_config(&self, f: impl FnOnce(&mut Config)) {
        let reconnect = {
            let mut cfg = lock(&self.config);
            let before = (cfg.ha_url.clone(), cfg.token.clone(), cfg.entity_id.clone());
            f(&mut cfg);
            before != (cfg.ha_url.clone(), cfg.token.clone(), cfg.entity_id.clone())
        };
        self.config_rev.fetch_add(1, Ordering::SeqCst);
        if reconnect {
            self.conn_rev.fetch_add(1, Ordering::SeqCst);
        }
        self.wake_workers();
    }

    /// Forces the HA client to reconnect even if nothing changed.
    pub fn reconnect(&self) {
        self.conn_rev.fetch_add(1, Ordering::SeqCst);
        self.ha_signal.notify();
    }

    pub fn wake_workers(&self) {
        self.engine_signal.notify();
        self.ha_signal.notify();
    }

    pub fn quitting(&self) -> bool {
        self.quit.load(Ordering::SeqCst)
    }

    pub fn status(&self) -> Status {
        lock(&self.status).clone()
    }

    pub fn update_status(&self, f: impl FnOnce(&mut Status)) {
        let changed = {
            let mut st = lock(&self.status);
            let before = st.clone();
            f(&mut st);
            *st != before
        };
        if changed {
            self.notify_ui();
        }
    }

    pub fn set_ui_notifier(&self, f: Box<dyn Fn() + Send + Sync>) {
        let _ = self.ui_notify.set(f);
    }

    /// Asks the UI thread to refresh; coalesced so at most one request is pending.
    pub fn notify_ui(&self) {
        if !self.ui_pending.swap(true, Ordering::AcqRel) {
            if let Some(f) = self.ui_notify.get() {
                f();
            } else {
                self.ui_pending.store(false, Ordering::Release);
            }
        }
    }

    /// Called by the UI thread before reading the status.
    pub fn ui_refreshed(&self) {
        self.ui_pending.store(false, Ordering::Release);
    }
}
