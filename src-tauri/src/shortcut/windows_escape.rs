//! Keep the physical Escape edge independent of the dictation lifecycle.
//! A dynamically registered hotkey only knows its current registration; on
//! Windows, even MOD_NOREPEAT can report an injected repeated down after
//! unregister/register. Observe on one hook and only claim Escape while armed.
//!
//! Key state lives in `escape_state` and is tracked from edges across the
//! whole process lifetime; starting or stopping a recording never forgets it.
//! Session, power, desktop and foreground notifications mark observation as
//! interrupted (every key unknown) and, once this thread can observe again, a
//! single verified snapshot from `escape_snapshot` resolves the unknown keys.

use super::escape_snapshot::{self, Source};
use super::escape_state::{snapshot_keys, EscapeState};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PeekMessageW, PostThreadMessageW, RegisterClassW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, HC_ACTION,
    KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_UP, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    PBT_APMSUSPEND, PM_NOREMOVE, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE,
    WINEVENT_OUTOFCONTEXT, WM_POWERBROADCAST, WM_QUIT, WM_WTSSESSION_CHANGE, WNDCLASSW,
    WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT,
    WTS_SESSION_LOCK, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON, WTS_SESSION_UNLOCK,
};

/// Class name of the hidden watcher window; also lets the Windows probe find it.
pub(super) const WATCHER_CLASS: &str = "ShengxieEscapeWatcher";

struct Context {
    armed: Arc<AtomicBool>,
    requested: &'static AtomicBool,
    veto: &'static AtomicBool,
    vetoed: bool,
    state: EscapeState,
    on_press: Box<dyn Fn() + Send>,
}

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
enum Signal {
    /// Observation stops now (lock, logoff, disconnect, suspend).
    Away,
    /// Observation was (or may have been) interrupted and is reported late:
    /// an unlock/resume/connect, any desktop switch, or a foreground window
    /// this process could not observe. Resync if observable now.
    Return,
    /// The foreground changed to an observable window: interrupt on positive
    /// evidence, resync if an interruption is still unresolved.
    Recheck,
}

fn on_signal(signal: Signal) {
    CONTEXT.with(|context| {
        let mut context = context.borrow_mut();
        let Some(context) = context.as_mut() else {
            return;
        };
        let state = &mut context.state;
        if let Signal::Away = signal {
            state.interrupt();
            return;
        }
        match escape_snapshot::source() {
            // Away right now: releases will be lost, nothing seen is evidence.
            Source::Interrupted => state.interrupt(),
            source => {
                if let Signal::Return = signal {
                    state.suspect();
                }
                if matches!(source, Source::Valid(_)) && state.needs_resync() {
                    // A failed read stays unknown until the next notification.
                    if let Some(snapshot) = escape_snapshot::snapshot(snapshot_keys()) {
                        state.resync(snapshot);
                    }
                }
            }
        }
    });
}

unsafe extern "system" fn keyboard_hook(code: i32, message: WPARAM, value: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // Windows only supplies a KBDLLHOOKSTRUCT pointer for HC_ACTION.
        let key = unsafe { &*(value.0 as *const KBDLLHOOKSTRUCT) };
        let suppress = CONTEXT.with(|context| {
            let mut context = context.borrow_mut();
            let Some(context) = context.as_mut() else {
                return false;
            };
            let veto = context.veto.load(Ordering::SeqCst);
            if context.vetoed && !veto {
                // While vetoed, handy-keys may have swallowed modifier edges
                // that are still held, and they read as up in the async
                // state too: nothing is known until the next verified resync.
                context.state.interrupt();
            }
            context.vetoed = veto;
            let decision = context.state.observe(
                key.vkCode,
                key.flags.contains(LLKHF_UP),
                key.flags.contains(LLKHF_ALTDOWN),
                context.armed.load(Ordering::SeqCst) && context.requested.load(Ordering::SeqCst),
                veto,
            );
            if decision.notify {
                // The only production callback sends a coordinator message;
                // never do recording or UI work inside the hook.
                (context.on_press)();
            }
            decision.suppress
        });
        if suppress {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, message, value) }
}

unsafe extern "system" fn watcher_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_WTSSESSION_CHANGE => match wparam.0 as u32 {
            WTS_SESSION_LOCK
            | WTS_SESSION_LOGOFF
            | WTS_CONSOLE_DISCONNECT
            | WTS_REMOTE_DISCONNECT => on_signal(Signal::Away),
            WTS_SESSION_UNLOCK | WTS_SESSION_LOGON | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => {
                on_signal(Signal::Return)
            }
            _ => {}
        },
        WM_POWERBROADCAST => match wparam.0 as u32 {
            PBT_APMSUSPEND => on_signal(Signal::Away),
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => on_signal(Signal::Return),
            _ => {}
        },
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    // Events are queued: by now the desktop or foreground may have changed
    // back, so judge the event itself, not only the current state.
    let signal = if event == EVENT_SYSTEM_DESKTOPSWITCH
        || (!hwnd.is_invalid() && !escape_snapshot::observable(hwnd))
    {
        Signal::Return
    } else {
        Signal::Recheck
    };
    on_signal(signal);
}

/// Hidden top-level window: receives session changes and, unlike a
/// message-only window, the WM_POWERBROADCAST broadcast.
unsafe fn create_watcher(module: HINSTANCE) -> Option<HWND> {
    let class: Vec<u16> = WATCHER_CLASS.encode_utf16().chain([0]).collect();
    let class_info = WNDCLASSW {
        lpfnWndProc: Some(watcher_proc),
        hInstance: module,
        lpszClassName: PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&class_info);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module),
            None,
        )
        .ok()?;
        if WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION).is_err() {
            let _ = DestroyWindow(hwnd);
            return None;
        }
        Some(hwnd)
    }
}

/// Process-lifetime Windows observer. No idle keystroke is consumed and no
/// keystrokes are recorded. Arming changes capture behavior, not hook identity.
pub(super) struct WindowsEscape {
    armed: Arc<AtomicBool>,
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl WindowsEscape {
    /// `veto` is true while a configured binding can hide its modifiers from
    /// this hook (a modifier-only handy-keys binding); Escape is then never
    /// claimed and the visible cancel actions remain the only cancel.
    pub(super) fn start(
        requested: &'static AtomicBool,
        veto: &'static AtomicBool,
        on_press: impl Fn() + Send + 'static,
    ) -> Result<Self, String> {
        let armed = Arc::new(AtomicBool::new(false));
        let worker_armed = Arc::clone(&armed);
        let (ready, result) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("dictation-escape".into())
            .spawn(move || {
                CONTEXT.with(|context| {
                    *context.borrow_mut() = Some(Context {
                        armed: worker_armed,
                        requested,
                        veto,
                        vetoed: false,
                        state: EscapeState::default(),
                        on_press: Box::new(on_press),
                    });
                });
                let mut message = MSG::default();
                unsafe {
                    // Create the thread message queue before reporting readiness.
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                    let module = match GetModuleHandleW(None) {
                        Ok(module) => HINSTANCE(module.0),
                        Err(error) => {
                            let _ = ready.send(Err(error.to_string()));
                            return;
                        }
                    };
                    let hook =
                        SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(module), 0);
                    let hook = match hook {
                        Ok(hook) => hook,
                        Err(error) => {
                            let _ = ready.send(Err(error.to_string()));
                            return;
                        }
                    };
                    let watcher = create_watcher(module);
                    let events =
                        [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_DESKTOPSWITCH].map(|event| {
                            SetWinEventHook(
                                event,
                                event,
                                None,
                                Some(win_event),
                                0,
                                0,
                                WINEVENT_OUTOFCONTEXT,
                            )
                        });
                    // Without every boundary monitor an interruption could go
                    // unseen: refuse to start, so Escape is never claimed and
                    // the visible cancel actions remain.
                    let monitored =
                        watcher.is_some() && events.iter().all(|event| !event.is_invalid());
                    if monitored {
                        // Observation begins here: resolve the initial unknown
                        // state once, like a return from an interruption.
                        on_signal(Signal::Return);
                    }
                    let started = if monitored {
                        ready.send(Ok(GetCurrentThreadId())).is_ok()
                    } else {
                        let _ = ready.send(Err("Escape boundary monitors unavailable".into()));
                        false
                    };
                    if started {
                        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                            let _ = TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                    for event in events {
                        if !event.is_invalid() {
                            let _ = UnhookWinEvent(event);
                        }
                    }
                    if let Some(hwnd) = watcher {
                        let _ = WTSUnRegisterSessionNotification(hwnd);
                        let _ = DestroyWindow(hwnd);
                    }
                    let _ = UnhookWindowsHookEx(hook);
                }
            })
            .map_err(|error| error.to_string())?;
        let thread_id = result.recv().map_err(|error| error.to_string())??;
        Ok(Self {
            armed,
            thread_id,
            worker: Some(worker),
        })
    }

    pub(super) fn set_armed(&self, armed: bool) {
        self.armed.store(armed, Ordering::SeqCst);
    }
}

impl Drop for WindowsEscape {
    fn drop(&mut self) {
        self.set_armed(false);
        if unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok() {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}
