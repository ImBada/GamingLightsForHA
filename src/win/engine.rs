//! Engine thread: decides when a game is running, captures and analyzes the screen while it is,
//! and hands the resulting light target to the Home Assistant client.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::analyze::{Analysis, Analyzer, Frame};
use crate::config::{Config, Trigger};
use crate::log;
use crate::mapper::Mapper;
use crate::shared::{lock, ConnState, EngineState, Shared};

use super::capture::{Capturer, GrabError};
use super::foreground::{self, Foreground};
use super::sys;

/// Capture rate while a session runs. Commands go out at most `max_rate_hz`; the extra frames
/// feed the smoothing filter.
const FRAME_INTERVAL: Duration = Duration::from_millis(66);
/// How often the foreground window is checked.
const CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// Keep the session alive this long after the game loses focus (alt-tab, overlays).
const GRACE: Duration = Duration::from_secs(4);
const CAPTURE_RETRY: Duration = Duration::from_secs(2);

/// Trigger evaluation with a grace period.
struct Activation {
    active: bool,
    last_true: Option<Instant>,
    monitor: Option<isize>,
    game: Option<String>,
}

impl Activation {
    fn update(&mut self, cfg: &Config, fg: Foreground, away: bool, now: Instant) {
        if !cfg.enabled || away {
            self.active = false;
            self.last_true = None;
            return;
        }
        let raw = match fg {
            // Our settings window has focus: keep the current state so settings can be tuned live.
            Foreground::Own => self.active || cfg.trigger == Trigger::Always,
            Foreground::None => cfg.trigger == Trigger::Always,
            Foreground::Window(w) => {
                let listed = w.exe.as_deref().is_some_and(|e| cfg.is_listed_program(e));
                let hit = match cfg.trigger {
                    Trigger::Always => true,
                    Trigger::Fullscreen => w.fullscreen || listed,
                    Trigger::Programs => listed,
                };
                if hit {
                    self.monitor = Some(w.monitor);
                    if w.exe.is_some() {
                        self.game = w.exe;
                    }
                }
                hit
            }
        };
        if raw {
            self.last_true = Some(now);
        }
        self.active = raw || (self.active && self.last_true.is_some_and(|t| now.duration_since(t) < GRACE));
    }
}

fn capture_monitor(cfg: &Config, activation: &Activation) -> isize {
    if !cfg.monitor.is_empty() {
        if let Some(m) = sys::monitor_by_device(&cfg.monitor) {
            return m;
        }
    }
    activation.monitor.unwrap_or_else(sys::primary_monitor)
}

pub fn run(shared: Arc<Shared>) {
    let analyzer = Analyzer::default();
    let mut mapper = Mapper::new(Instant::now());
    let mut capturer: Option<Capturer> = None;
    let mut capture_retry_at = Instant::now();
    let mut pixels: Vec<u8> = Vec::new();
    let mut analysis: Option<Analysis> = None;

    let mut cfg = shared.config();
    let mut cfg_rev = shared.config_rev.load(Ordering::SeqCst);
    let mut activation = Activation { active: false, last_true: None, monitor: None, game: None };
    let mut monitor = sys::primary_monitor();
    let mut next_check = Instant::now();
    let mut session_id = 0u64;
    let mut in_session = false;
    let mut paused_external = false;
    let mut frames = 0u32;
    let mut fps_since = Instant::now();

    loop {
        let now = Instant::now();
        let quitting = shared.quitting();
        let rev = shared.config_rev.load(Ordering::SeqCst);
        if rev != cfg_rev {
            cfg_rev = rev;
            cfg = shared.config();
            next_check = now;
        }

        if now >= next_check {
            next_check = now + CHECK_INTERVAL;
            let fg = foreground::query();
            let away = shared.suspended.load(Ordering::SeqCst) || shared.locked.load(Ordering::SeqCst);
            activation.update(&cfg, fg, away, now);
            monitor = capture_monitor(&cfg, &activation);
        }

        if std::mem::take(&mut lock(&shared.ctl).external_off) {
            paused_external = true;
        }
        if shared.resume.swap(false, Ordering::SeqCst) {
            paused_external = false;
        }
        if !activation.active {
            // The next game session starts fresh.
            paused_external = false;
        }

        let connected = shared.status().conn == ConnState::Connected;
        let want = !quitting && activation.active && !paused_external && (in_session || connected);
        if want != in_session {
            in_session = want;
            {
                let mut ctl = lock(&shared.ctl);
                ctl.target = None;
                if want {
                    session_id += 1;
                    ctl.session = Some(session_id);
                } else {
                    ctl.session = None;
                }
            }
            if want {
                log!("세션 시작 ({})", activation.game.as_deref().unwrap_or("화면"));
                mapper = Mapper::new(now);
                analysis = None;
            } else {
                log!("세션 종료");
                capturer = None;
            }
            shared.ha_signal.notify();
        }

        let state = if !cfg.enabled {
            EngineState::Disabled
        } else if paused_external {
            EngineState::PausedExternal
        } else if in_session {
            EngineState::Active
        } else {
            EngineState::Waiting
        };
        let game = if in_session { activation.game.clone() } else { None };
        shared.update_status(|s| {
            s.engine = state;
            s.game = game;
            if !in_session {
                s.capture_fps = 0.0;
                s.capture_error = None;
            }
        });

        if quitting {
            break;
        }
        if !in_session {
            shared.engine_signal.wait(next_check.saturating_duration_since(Instant::now()).max(Duration::from_millis(10)));
            continue;
        }

        // --- capture & analyze -------------------------------------------------------------------
        let frame_start = Instant::now();
        if capturer.as_ref().is_some_and(|c| c.monitor != monitor) {
            capturer = None;
        }
        if capturer.is_none() && frame_start >= capture_retry_at {
            match Capturer::new(monitor) {
                Ok(c) => {
                    capturer = Some(c);
                    shared.update_status(|s| s.capture_error = None);
                }
                Err(e) => {
                    let msg = e.message().to_string();
                    log!("화면 캡처 시작 실패: {msg} ({:?})", e.code());
                    shared.update_status(|s| s.capture_error = Some(msg));
                    capture_retry_at = frame_start + CAPTURE_RETRY;
                }
            }
        }
        match capturer.as_mut() {
            Some(cap) => match cap.grab(FRAME_INTERVAL.as_millis() as u32, &mut pixels) {
                Ok(true) => {
                    frames += 1;
                    let frame = Frame { width: cap.width, height: cap.height, bgra: &pixels };
                    analysis = Some(analyzer.analyze(&frame, cfg.method, cfg.region));
                }
                Ok(false) => {}
                Err(GrabError::Lost) => {
                    // Mode change or secure desktop: recreate shortly.
                    capturer = None;
                    capture_retry_at = frame_start + Duration::from_millis(250);
                }
                Err(GrabError::Failed(e)) => {
                    let msg = e.message().to_string();
                    log!("화면 캡처 오류: {msg} ({:?})", e.code());
                    shared.update_status(|s| s.capture_error = Some(msg));
                    capturer = None;
                    capture_retry_at = frame_start + CAPTURE_RETRY;
                }
            },
            None => {
                shared.engine_signal.wait(FRAME_INTERVAL);
            }
        }

        if let Some(a) = analysis {
            let target = mapper.update(&a, &cfg.mapper_params(), Instant::now());
            lock(&shared.ctl).target = Some(target);
        }

        if fps_since.elapsed() >= Duration::from_secs(1) {
            let fps = frames as f32 / fps_since.elapsed().as_secs_f32();
            frames = 0;
            fps_since = Instant::now();
            shared.update_status(|s| s.capture_fps = (fps * 10.0).round() / 10.0);
        }

        let spent = frame_start.elapsed();
        if spent < FRAME_INTERVAL {
            shared.engine_signal.wait(FRAME_INTERVAL - spent);
        }
    }

    shared.engine_done.store(true, Ordering::SeqCst);
    shared.ha_signal.notify();
}
