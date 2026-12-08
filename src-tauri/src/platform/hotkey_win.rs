//! Windows driver for the hotkey engine: WH_KEYBOARD_LL + WH_MOUSE_LL hooks on a dedicated thread.
//!
//! hook thread (callback: normalize event -> machine -> swallow?) --channel--> worker thread (timers + `on_action`).
//!
//! Windows specifics handled here:
//! - Releasing Alt or Win after they took part in a shortcut would open the Start menu / activate the menu
//!   bar of the focused app (which then eats the Ctrl+V of the paste). Such releases are swallowed and
//!   replayed after a tap of an unassigned key (`VK_MASK`), exactly like AutoHotkey does.
//! - AltGr layouts send a fake Left Ctrl together with Right Alt; it is ignored.
//! - Windows silently uninstalls low-level hooks that time out (a busy or power-throttled hook thread is
//!   enough), after which no shortcut fires. The hook thread runs at time-critical priority and opts out of
//!   EcoQoS throttling; a health check compares the system's last-input time with the last event the hooks
//!   saw and re-installs them within a couple of seconds when input bypasses them; idle hooks are also
//!   re-installed periodically, and held modifiers are re-checked against the async key state.
//! - Input aimed at an elevated (administrator) window never reaches a non-elevated hook (UIPI). That is
//!   not a dead hook: the health check leaves the hooks alone and logs it once per window.

use super::*;
use crate::platform::gesture::{
    code_for_key, is_modifier, key_for_code, mouse_button_name, mouse_button_number, unknown_key_name, KeyName,
    VK_NUMPAD_ENTER,
};
use crate::platform::win::{
    is_alt_or_win, key_down_now, key_input, modifier_bit, send_inputs, HOOK_RUNNING, MASK_ON_RELEASE, MODIFIERS,
    PHYSICAL_MODS, SYNTH_MAGIC, VK_MASK,
};
use parking_lot::{Mutex, RwLock};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, SetThreadPriority, ThreadPowerThrottling,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
    THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO, VIRTUAL_KEY, VK_LCONTROL};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, KillTimer, PeekMessageW, PostThreadMessageW, SetTimer,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG,
    MSLLHOOKSTRUCT, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_QUIT, WM_SYSKEYDOWN, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

/// Replay a swallowed Alt/Win release behind a mask key. wParam = virtual key.
const WM_MASKED_RELEASE: u32 = WM_APP + 1;
/// Re-install the hooks if nothing is going on (Windows drops hooks that once timed out, without telling).
const REINSTALL_EVERY: Duration = Duration::from_secs(30);
/// While modifiers are held, compare them with the async key state this often.
const RESYNC_EVERY: Duration = Duration::from_millis(250);
/// How often the hook thread checks that its hooks still see the user's input.
const HEALTH_EVERY: Duration = Duration::from_secs(1);
/// Input this much newer than anything the hooks saw means they were removed (ms of GetTickCount).
const DEAD_GAP_MS: u32 = 1_500;
/// Ignore input younger than this: its hook call may simply not have been delivered yet.
const IN_FLIGHT_MS: u32 = 300;
/// Never re-install for a dead-hook suspicion more often than this.
const MIN_REINSTALL_GAP: Duration = Duration::from_secs(5);

/// Event time (GetTickCount clock) of the last call into either hook, filtered or not.
static LAST_HOOK_TIME: AtomicU32 = AtomicU32::new(0);

enum Msg {
    Actions(Vec<HotkeyAction>),
    Capture(String, bool),
    /// Diagnostics (`HOSHIRO_HOOK_TRACE=1`): logged by the worker, never from inside the hook.
    Trace(String),
    /// Deadline may have changed; recompute the wait.
    Wake,
    Stop,
}

struct Shared {
    machine: Mutex<GestureMachine>,
    capture: Mutex<CaptureMachine>,
    capture_cb: Mutex<Option<CaptureCallback>>,
    capturing: AtomicBool,
    phase: PhaseReader,
    tx: Mutex<Sender<Msg>>,
    epoch: Instant,
    thread_id: AtomicU32,
    active: AtomicBool,
    last_event_ms: AtomicU64,
    /// Held keys that the async key state already reported as released once (confirmed on the next check).
    suspects: Mutex<Vec<KeyName>>,
}

static TRACE: once_cell::sync::Lazy<bool> =
    once_cell::sync::Lazy::new(|| std::env::var("HOSHIRO_HOOK_TRACE").is_ok_and(|v| v == "1"));

/// The engine the hook procedures talk to (hooks carry no user data).
static CURRENT: RwLock<Option<Arc<Shared>>> = RwLock::new(None);

fn vk_of(name: &str) -> Option<VIRTUAL_KEY> {
    code_for_key(name).map(VIRTUAL_KEY)
}

/// The virtual key to poll with GetAsyncKeyState for a held key name, including the "KeyNN"/"MouseNN"
/// names invented for unmappable events. Numpad Enter polls as VK_RETURN (the up we check only
/// cares that some Enter is still down).
fn async_vk(key: KeyName) -> Option<VIRTUAL_KEY> {
    if let Some(c) = code_for_key(key) {
        return Some(VIRTUAL_KEY(if c == VK_NUMPAD_ENTER { 0x0D } else { c }));
    }
    if let Some(b) = mouse_button_number(key) {
        return Some(VIRTUAL_KEY(match b {
            2 => 0x04, // VK_MBUTTON
            3 => 0x05, // VK_XBUTTON1
            4 => 0x06, // VK_XBUTTON2
            _ => return None,
        }));
    }
    if let Some(id) = key.strip_prefix("Key").and_then(|s| s.parse::<u16>().ok()) {
        return (id <= 0xFF).then_some(VIRTUAL_KEY(id));
    }
    if let Some(n) = key.strip_prefix("Mouse").and_then(|s| s.parse::<i64>().ok()) {
        // Unknown "MouseNN" names are button+1, matching `mouse_button_name`'s numbering.
        return match n - 1 {
            2 => Some(VIRTUAL_KEY(0x04)),
            3 => Some(VIRTUAL_KEY(0x05)),
            4 => Some(VIRTUAL_KEY(0x06)),
            _ => None,
        };
    }
    None
}

/// PHYSICAL_MODS mirrors what the hook saw; (re)seed it from the async key state so `physically_down`
/// callers never act on bits a dead hook left behind.
fn seed_physical_mods() {
    let mut bits = 0;
    for m in MODIFIERS {
        if key_down_now(m) {
            if let Some(b) = modifier_bit(m) {
                bits |= b;
            }
        }
    }
    PHYSICAL_MODS.store(bits, Ordering::Release);
}

impl Shared {
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn send(&self, m: Msg) {
        let _ = self.tx.lock().send(m);
    }

    /// Alt / Win keys currently held get their release masked: something happened while they were down.
    fn mark_held_alt_win(&self, held: &[KeyName]) {
        for k in held {
            if let Some(vk) = vk_of(k).filter(|vk| is_alt_or_win(*vk)) {
                if let Some(b) = modifier_bit(vk) {
                    MASK_ON_RELEASE.fetch_or(b, Ordering::AcqRel);
                }
            }
        }
    }

    /// Feed one normalized event. Returns true if the original event should be swallowed.
    fn process(&self, key: KeyName, down: bool) -> bool {
        self.last_event_ms.store(self.now_ms(), Ordering::Relaxed);
        let regular = !is_modifier(key);

        if self.capturing.load(Ordering::Acquire) {
            if code_for_key(key).is_none() && mouse_button_number(key).is_none() && !is_modifier(key) {
                // "KeyNN"/"MouseNN" names don't survive the binding parser, so letting them into a
                // combo would record a shortcut that can never fire. Still swallow the event.
                return regular;
            }
            let report = {
                let mut c = self.capture.lock();
                let r = c.on_key(key, down);
                if regular {
                    let held = c.held().to_vec();
                    self.mark_held_alt_win(&held);
                }
                r
            };
            if let Some((keys, done)) = report {
                self.send(Msg::Capture(keys, done));
            }
            return regular;
        }

        let phase = (self.phase)(); // before taking the lock: the controller may call into us under its own lock
        let now = self.now_ms();
        let (actions, swallow, deadline_before, deadline_after, still_held) = {
            let mut m = self.machine.lock();
            let was_held = m.held_keys().contains(&key);
            let before = m.next_deadline();
            let o = m.handle(KeyEvent { key, down, t_ms: now }, phase);
            if !o.actions.is_empty() || o.swallow {
                let mut held = m.held_keys().to_vec();
                if !down && was_held {
                    held.push(key); // its own release is being processed right now
                }
                self.mark_held_alt_win(&held);
            }
            (
                o.actions,
                o.swallow && regular,
                before,
                m.next_deadline(),
                !m.held_keys().is_empty(),
            )
        };
        if !actions.is_empty() {
            self.send(Msg::Actions(actions));
        } else if deadline_before != deadline_after || still_held {
            // Wake the worker whenever keys remain held: otherwise a key-up lost while the worker
            // slept would leave a phantom key in `held` that resync can never reach (the machine
            // then rejects every binding forever).
            self.send(Msg::Wake);
        }
        swallow
    }

    /// Keyboard hook body. Returns true to swallow the event.
    fn on_key(&self, kb: &KBDLLHOOKSTRUCT, down: bool) -> bool {
        if *TRACE {
            self.send(Msg::Trace(format!(
                "vk={:#04x} scan={:#x} flags={:#x} extra={:#x} down={down}",
                kb.vkCode, kb.scanCode, kb.flags.0, kb.dwExtraInfo
            )));
        }
        if kb.dwExtraInfo == SYNTH_MAGIC {
            return false; // our own SendInput (paste / copy / replayed release)
        }
        let mut vk = kb.vkCode as u16;
        if vk == VK_MASK.0 || vk == 0xFF {
            return false;
        }
        // AltGr = fake Left Ctrl (scan code 0x21D) + Right Alt: only Right Alt is real.
        if vk == VK_LCONTROL.0 && kb.scanCode & 0x200 != 0 {
            return false;
        }
        if vk == 0x0D && kb.flags.0 & LLKHF_EXTENDED.0 != 0 {
            vk = VK_NUMPAD_ENTER;
        }
        // Remapping tools inject the side-agnostic VKs (VK_SHIFT/CONTROL/MENU): resolve the side
        // from the scan code / extended flag, or they would land in `held` as unmatchable keys.
        vk = match vk {
            0x10 => {
                if kb.scanCode & 0xFF == 0x36 {
                    0xA1
                } else {
                    0xA0
                } // -> Right/Left Shift
            }
            0x11 => {
                if kb.flags.0 & LLKHF_EXTENDED.0 != 0 {
                    0xA3
                } else {
                    0xA2
                } // -> Right/Left Ctrl
            }
            0x12 => {
                if kb.flags.0 & LLKHF_EXTENDED.0 != 0 {
                    0xA5
                } else {
                    0xA4
                } // -> Right/Left Alt
            }
            v => v,
        };
        // Everything not tagged by us counts as the user's input, including events injected by remapping
        // tools (AutoHotkey, PowerToys) and remote-desktop clients.
        let vkey = VIRTUAL_KEY(vk);
        let bit = modifier_bit(vkey);
        if let Some(b) = bit {
            if down {
                PHYSICAL_MODS.fetch_or(b, Ordering::AcqRel);
            } else {
                PHYSICAL_MODS.fetch_and(!b, Ordering::AcqRel);
            }
        }

        let key = key_for_code(vk).unwrap_or_else(|| unknown_key_name("Key", vk as i64));
        let swallow = self.process(key, down);

        // A paste/copy is being injected: hold the user's modifier release back until it is done.
        if !down && bit.is_some() && crate::platform::win::defer_release(vk) {
            return true;
        }

        if !down && is_alt_or_win(vkey) {
            let b = bit.unwrap_or(0);
            if MASK_ON_RELEASE.fetch_and(!b, Ordering::AcqRel) & b != 0 {
                // Replay the release after a mask key once this callback returned.
                let tid = self.thread_id.load(Ordering::Acquire);
                if tid != 0
                    && unsafe { PostThreadMessageW(tid, WM_MASKED_RELEASE, WPARAM(vk as usize), LPARAM(0)) }.is_ok()
                {
                    return true;
                }
            }
        }
        swallow
    }

    fn on_mouse(&self, msg: u32, ms: &MSLLHOOKSTRUCT) -> bool {
        if ms.dwExtraInfo == SYNTH_MAGIC {
            return false;
        }
        let (button, down) = match msg {
            WM_MBUTTONDOWN => (2, true),
            WM_MBUTTONUP => (2, false),
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let which = (ms.mouseData >> 16) & 0xFFFF; // XBUTTON1 = 1, XBUTTON2 = 2
                (2 + which as i64, msg == WM_XBUTTONDOWN)
            }
            _ => return false,
        };
        let key = mouse_button_name(button).unwrap_or_else(|| unknown_key_name("Mouse", button + 1));
        self.process(key, down)
    }

    /// Hooks can lose events (timeouts, secure desktop, UAC prompts): release held keys that the async
    /// key state reports as up. A missed release must disagree on two consecutive checks, except with
    /// `force` — used when the queue has been quiet for seconds, where a disagreement cannot be an
    /// in-flight event. Keys whose name can't map to a vk can't be polled; they are released too,
    /// because an unverifiable stuck key permanently wedges the engine and the periodic re-install.
    fn resync(&self, force: bool) {
        if self.capturing.load(Ordering::Acquire) {
            return;
        }
        let held = self.machine.lock().held_keys().to_vec();
        let mut suspects = self.suspects.lock();
        let mut released = Vec::new();
        let mut next = Vec::new();
        for k in held {
            if async_vk(k).is_some_and(key_down_now) {
                continue;
            }
            if force || suspects.contains(&k) {
                released.push(k);
            } else {
                next.push(k);
            }
        }
        *suspects = next;
        drop(suspects);
        if released.is_empty() {
            return;
        }
        let phase = (self.phase)();
        let now = self.now_ms();
        let mut actions = Vec::new();
        {
            let mut m = self.machine.lock();
            for k in released {
                log::debug!("hotkey resync: {k} is no longer down");
                actions.extend(
                    m.handle(
                        KeyEvent {
                            key: k,
                            down: false,
                            t_ms: now,
                        },
                        phase,
                    )
                    .actions,
                );
            }
        }
        if !actions.is_empty() {
            self.send(Msg::Actions(actions));
        }
    }
}

fn current() -> Option<Arc<Shared>> {
    CURRENT.read().clone()
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        LAST_HOOK_TIME.store(kb.time, Ordering::Relaxed);
        if let Some(shared) = current() {
            let msg = wparam.0 as u32;
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            match std::panic::catch_unwind(AssertUnwindSafe(|| shared.on_key(kb, down))) {
                Ok(true) => return LRESULT(1),
                Ok(false) => {}
                Err(_) => log::error!("panic in keyboard hook"),
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let msg = wparam.0 as u32;
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        // Every mouse move counts: the health check needs to see that the hooks are still called.
        LAST_HOOK_TIME.store((*(lparam.0 as *const MSLLHOOKSTRUCT)).time, Ordering::Relaxed);
    }
    if code == HC_ACTION as i32
        && lparam.0 != 0
        && matches!(msg, WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP)
    {
        if let Some(shared) = current() {
            let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            match std::panic::catch_unwind(AssertUnwindSafe(|| shared.on_mouse(msg, ms))) {
                Ok(true) => return LRESULT(1),
                Ok(false) => {}
                Err(_) => log::error!("panic in mouse hook"),
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

struct Hooks {
    keyboard: HHOOK,
    mouse: Option<HHOOK>,
}

/// Pure: do the hooks look removed? `last_input` is the system's last input time, `last_hook` the last
/// event time a hook saw, `now` the current tick (all GetTickCount ms, wrapping).
fn hooks_look_dead(now: u32, last_input: u32, last_hook: u32) -> bool {
    let missed = last_input.wrapping_sub(last_hook) as i32;
    let age = now.wrapping_sub(last_input) as i32;
    missed > DEAD_GAP_MS as i32 && age >= IN_FLIGHT_MS as i32
}

fn last_input_time() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    unsafe { GetLastInputInfo(&mut info) }.as_bool().then_some(info.dwTime)
}

/// Low-level hooks are called on this thread and Windows removes them for good once a call times out, so
/// keep the thread responsive: top priority, and no EcoQoS / efficiency-mode throttling (Windows 11 applies
/// it to background apps, which is exactly what Hoshiro is while it waits in the tray).
fn make_hook_thread_responsive() {
    unsafe {
        let me = GetCurrentThread();
        if let Err(e) = SetThreadPriority(me, THREAD_PRIORITY_TIME_CRITICAL) {
            log::debug!("SetThreadPriority failed: {e}");
        }
        let state = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0, // controlled and off = never throttle
        };
        if let Err(e) = SetThreadInformation(
            me,
            ThreadPowerThrottling,
            &state as *const _ as *const _,
            std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        ) {
            log::debug!("opting the hook thread out of power throttling failed: {e}");
            // pre-1709 Windows
        }
    }
}

fn install_hooks() -> anyhow::Result<Hooks> {
    unsafe {
        let module = GetModuleHandleW(None).map_err(|e| anyhow::anyhow!("GetModuleHandle: {e}"))?;
        let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(module.into()), 0)
            .map_err(|e| anyhow::anyhow!("could not install the keyboard hook: {e}"))?;
        let mouse = match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(module.into()), 0) {
            Ok(h) => Some(h),
            Err(e) => {
                log::warn!("could not install the mouse hook (mouse-button shortcuts disabled): {e}");
                None
            }
        };
        Ok(Hooks { keyboard, mouse })
    }
}

fn remove_hooks(h: Hooks) {
    unsafe {
        let _ = UnhookWindowsHookEx(h.keyboard);
        if let Some(m) = h.mouse {
            let _ = UnhookWindowsHookEx(m);
        }
    }
}

pub struct Driver {
    shared: Arc<Shared>,
    hook_thread: Option<std::thread::JoinHandle<()>>,
}

impl Driver {
    pub fn start(bindings: ShortcutBindings, phase: PhaseReader, on_action: ActionCallback) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let shared = Arc::new(Shared {
            machine: Mutex::new(GestureMachine::new(&bindings)),
            capture: Mutex::new(CaptureMachine::default()),
            capture_cb: Mutex::new(None),
            capturing: AtomicBool::new(false),
            phase,
            tx: Mutex::new(tx),
            epoch: Instant::now(),
            thread_id: AtomicU32::new(0),
            active: AtomicBool::new(false),
            last_event_ms: AtomicU64::new(0),
            suspects: Mutex::new(Vec::new()),
        });

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let thread_shared = shared.clone();
        let hook_thread = std::thread::Builder::new()
            .name("hoshiro-hotkey-hook".into())
            .spawn(move || hook_thread_main(thread_shared, ready_tx))
            .map_err(|e| anyhow::anyhow!("failed to spawn hotkey thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = hook_thread.join();
                anyhow::bail!(e);
            }
            Err(_) => {
                // The hook thread may still come up: make sure it quits instead of installing hooks
                // that feed a dead channel (keys would be swallowed into the void).
                let tid = shared.thread_id.load(Ordering::Acquire);
                if tid != 0 {
                    unsafe {
                        let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                    }
                }
                let _ = hook_thread.join();
                anyhow::bail!("timed out installing the keyboard hook");
            }
        }

        let worker_shared = shared.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("hoshiro-hotkey-worker".into())
            .spawn(move || worker_main(worker_shared, rx, on_action))
        {
            // Don't leave the hook thread running: its channel is dead and it would swallow keys.
            let tid = shared.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            let _ = hook_thread.join();
            anyhow::bail!("failed to spawn hotkey worker: {e}");
        }

        log::info!("hotkey engine started (low-level hooks)");
        Ok(Self {
            shared,
            hook_thread: Some(hook_thread),
        })
    }

    pub fn update_bindings(&self, bindings: ShortcutBindings) {
        self.shared.machine.lock().set_bindings(&bindings);
        self.shared.send(Msg::Wake);
    }

    pub fn start_capture(&self, cb: CaptureCallback) {
        self.shared.machine.lock().reset();
        self.shared.capture.lock().reset();
        *self.shared.capture_cb.lock() = Some(cb);
        self.shared.capturing.store(true, Ordering::Release);
        self.shared.send(Msg::Wake);
    }

    pub fn stop_capture(&self) {
        // Only an active capture may reset the machine: a gratuitous call (the hub window closing
        // mid-gesture, frontend cleanup after a failed start) must not wipe in-flight state.
        if !self.shared.capturing.swap(false, Ordering::AcqRel) {
            return;
        }
        *self.shared.capture_cb.lock() = None;
        self.shared.capture.lock().reset();
        self.shared.machine.lock().reset();
    }

    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::Acquire) && self.hook_thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.shared.send(Msg::Stop);
        let tid = self.shared.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = self.hook_thread.take() {
            let _ = t.join();
        }
    }
}

fn hook_thread_main(shared: Arc<Shared>, ready: Sender<Result<(), String>>) {
    make_hook_thread_responsive();
    unsafe {
        // Make sure this thread has a message queue before anyone posts to it.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        shared.thread_id.store(GetCurrentThreadId(), Ordering::Release);
    }
    *CURRENT.write() = Some(shared.clone());
    let mut hooks = match install_hooks() {
        Ok(h) => h,
        Err(e) => {
            {
                // Only clear CURRENT if it is still ours — a newer driver may have already replaced it.
                let mut cur = CURRENT.write();
                if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &shared)) {
                    *cur = None;
                }
            }
            let _ = ready.send(Err(format!("{e:#}")));
            return;
        }
    };
    HOOK_RUNNING.store(true, Ordering::Release);
    seed_physical_mods();
    shared.active.store(true, Ordering::Release);
    if ready.send(Ok(())).is_err() {
        // The caller timed out and gave up: leave no live hooks feeding a dead engine.
        shared.active.store(false, Ordering::Release);
        remove_hooks(hooks);
        {
            let mut cur = CURRENT.write();
            if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &shared)) {
                *cur = None;
            }
        }
        HOOK_RUNNING.store(false, Ordering::Release);
        return;
    }

    let timer = unsafe { SetTimer(None, 0, REINSTALL_EVERY.as_millis() as u32, None) };
    let health_timer = unsafe { SetTimer(None, 0, HEALTH_EVERY.as_millis() as u32, None) };
    if let Some(t) = last_input_time() {
        LAST_HOOK_TIME.store(t, Ordering::Relaxed); // nothing was missed before the hooks existed
    }
    let mut last_reinstall = Instant::now();
    let mut unreachable_logged: u32 = 0;
    let reinstall = |hooks: &mut Hooks, why: &str| match install_hooks() {
        Ok(fresh) => {
            remove_hooks(std::mem::replace(hooks, fresh));
            seed_physical_mods();
            if let Some(t) = last_input_time() {
                LAST_HOOK_TIME.store(t, Ordering::Relaxed);
            }
            log::debug!("hooks re-installed ({why})");
        }
        Err(e) => log::warn!("re-installing hooks failed: {e:#}"),
    };
    let mut msg = MSG::default();
    loop {
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break; // WM_QUIT or error
        }
        match msg.message {
            WM_MASKED_RELEASE => {
                let vk = VIRTUAL_KEY(msg.wParam.0 as u16);
                let seq = [key_input(VK_MASK, false), key_input(VK_MASK, true), key_input(vk, true)];
                if let Err(e) = send_inputs(&seq) {
                    log::warn!("replaying a masked release failed: {e:#}");
                }
            }
            WM_TIMER if health_timer != 0 && msg.wParam.0 == health_timer => {
                // Only judge with the mouse hook in place: without it, mouse moves never reach a hook.
                let (Some(input), true) = (last_input_time(), hooks.mouse.is_some()) else {
                    continue;
                };
                let now = unsafe { GetTickCount() };
                if !hooks_look_dead(now, input, LAST_HOOK_TIME.load(Ordering::Relaxed)) {
                    continue;
                }
                if crate::platform::win::foreground_out_of_reach() {
                    let fg = crate::platform::win::foreground().map(|f| f.pid).unwrap_or(0);
                    if unreachable_logged != fg {
                        unreachable_logged = fg;
                        log::info!(
                            "the focused window runs as administrator: Windows hides its input from Hoshiro, \
                             shortcuts work there only if Hoshiro runs as administrator too"
                        );
                    }
                    continue;
                }
                if last_reinstall.elapsed() < MIN_REINSTALL_GAP {
                    continue;
                }
                log::warn!("keyboard/mouse hooks stopped receiving input (removed by Windows?); re-installing");
                reinstall(&mut hooks, "input bypassed them");
                last_reinstall = Instant::now();
                shared.resync(true); // releases lost while the hooks were gone
            }
            WM_TIMER => {
                // A silent hook removal or a lost event can leave keys stuck in `held`, which would
                // otherwise keep the re-install from ever running (the engine then dies permanently).
                // Force-release anything the async key state calls "up", then re-install only when
                // nothing is held, so no key event can fall between the hooks.
                shared.resync(true);
                let idle = shared.machine.lock().held_keys().is_empty()
                    && !shared.capturing.load(Ordering::Acquire)
                    && shared
                        .now_ms()
                        .saturating_sub(shared.last_event_ms.load(Ordering::Relaxed))
                        > 5_000;
                if idle {
                    reinstall(&mut hooks, "periodic");
                    last_reinstall = Instant::now();
                }
            }
            _ => unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            },
        }
    }

    for t in [timer, health_timer] {
        if t != 0 {
            unsafe {
                let _ = KillTimer(None, t);
            }
        }
    }
    remove_hooks(hooks);
    shared.active.store(false, Ordering::Release);
    HOOK_RUNNING.store(false, Ordering::Release);
    {
        let mut cur = CURRENT.write();
        if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &shared)) {
            *cur = None;
        }
    }
    log::info!("hotkey hook thread exited");
}

fn worker_main(shared: Arc<Shared>, rx: Receiver<Msg>, on_action: ActionCallback) {
    let dispatch = |actions: Vec<HotkeyAction>| {
        for a in actions {
            log::debug!("hotkey action: {a:?}");
            if std::panic::catch_unwind(AssertUnwindSafe(|| on_action(a))).is_err() {
                log::error!("panic in hotkey action handler");
            }
        }
    };
    loop {
        let (deadline, holding) = {
            let m = shared.machine.lock();
            (m.next_deadline(), !m.held_keys().is_empty())
        };
        let mut wait = match deadline {
            Some(d) => Duration::from_millis(d.saturating_sub(shared.now_ms())),
            None => Duration::from_secs(3600),
        };
        if holding {
            wait = wait.min(RESYNC_EVERY);
        }
        match rx.recv_timeout(wait) {
            Ok(Msg::Actions(v)) => dispatch(v),
            Ok(Msg::Capture(keys, done)) => {
                let cb = shared.capture_cb.lock().clone();
                if let Some(cb) = cb {
                    if std::panic::catch_unwind(AssertUnwindSafe(|| cb(keys, done))).is_err() {
                        log::error!("panic in shortcut capture callback");
                    }
                }
            }
            Ok(Msg::Trace(t)) => log::debug!("hook: {t}"),
            Ok(Msg::Wake) => {}
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let phase = (shared.phase)();
                let now = shared.now_ms();
                let actions = shared.machine.lock().on_timer(now, phase);
                dispatch(actions);
                if holding {
                    shared.resync(false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_hook_detection() {
        // Hooks saw the latest input: healthy.
        assert!(!hooks_look_dead(10_000, 9_000, 9_000));
        // Input 2 s after the last hook call, and not in flight: dead.
        assert!(hooks_look_dead(12_000, 11_000, 9_000));
        // Same gap, but the input is only 100 ms old: its hook call may still be queued.
        assert!(!hooks_look_dead(11_100, 11_000, 9_000));
        // Small gaps are noise.
        assert!(!hooks_look_dead(12_000, 10_000, 9_000));
        // GetTickCount wraps after 49.7 days.
        assert!(hooks_look_dead(1_000, 500, u32::MAX - 2_000));
        assert!(!hooks_look_dead(1_000, 500, 400));
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::platform::win::{key_input, send_inputs};
    use std::sync::mpsc::Receiver;
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, VK_LWIN};

    /// Like a user's key press: injected without our marker, so the hook treats it as real input.
    fn press(vk: u16, up: bool) {
        let mut i: INPUT = key_input(VIRTUAL_KEY(vk), up);
        i.Anonymous.ki.dwExtraInfo = 0;
        send_inputs(&[i]).unwrap();
    }

    fn engine() -> (Driver, Receiver<HotkeyAction>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = parking_lot::Mutex::new(tx);
        let on_action: ActionCallback = Arc::new(move |a| {
            let _ = tx.lock().send(a);
        });
        let phase: PhaseReader = Arc::new(|| SessionPhase::Idle);
        let d = Driver::start(ShortcutBindings::windows_defaults(), phase, on_action).unwrap();
        (d, rx)
    }

    /// Injects real key events: run with `--ignored` on an interactive desktop.
    #[test]
    #[ignore = "injects global key events"]
    fn ctrl_win_hold_starts_and_finishes() {
        let (d, rx) = engine();
        assert!(d.is_active());
        if let Some(wait) = std::env::var("HOSHIRO_TEST_WAIT_MS").ok().and_then(|v| v.parse().ok()) {
            std::thread::sleep(Duration::from_millis(wait)); // e.g. past a periodic hook re-install
        }
        press(VK_LCONTROL.0, false);
        std::thread::sleep(Duration::from_millis(40));
        press(VK_LWIN.0, false);
        let first = rx.recv_timeout(Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(500));
        press(VK_LWIN.0, true);
        press(VK_LCONTROL.0, true);
        let second = rx.recv_timeout(Duration::from_secs(2));
        assert_eq!(
            first,
            Ok(HotkeyAction::Start {
                mode: crate::types::Mode::Dictation,
                locked: false
            })
        );
        assert_eq!(second, Ok(HotkeyAction::Finish));
        drop(d);
    }
}
