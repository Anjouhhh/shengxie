//! Keep the physical Escape edge independent of the dictation lifecycle.
//! A dynamically registered hotkey only knows its current registration; on
//! Windows, even MOD_NOREPEAT can report an injected repeated down after
//! unregister/register. Observe on one hook and only claim Escape while armed.
//!
//! Key state lives in `escape_state` and is tracked from edges across the
//! whole process lifetime; starting or stopping a recording never forgets it.
//! Session, power, desktop and foreground notifications only tell the state
//! that edges may have been missed (every key unknown until seen again). The
//! system's key state is never read.

use super::escape_state::EscapeState;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TokenUIAccess, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, PeekMessageW, PostThreadMessageW,
    RegisterClassW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN,
    LLKHF_UP, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PM_NOREMOVE,
    WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WINEVENT_OUTOFCONTEXT, WM_POWERBROADCAST,
    WM_QUIT, WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT,
    WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF,
    WTS_SESSION_LOGON, WTS_SESSION_UNLOCK,
};

/// Class name of the hidden watcher window; also lets the Windows probe find it.
pub(super) const WATCHER_CLASS: &str = "ShengxieEscapeWatcher";

struct Context {
    armed: Arc<AtomicBool>,
    requested: &'static AtomicBool,
    veto: &'static AtomicU64,
    /// The last `veto` value seen.
    veto_seen: u64,
    /// The session is locked, logged off, disconnected or suspended.
    away: bool,
    /// The foreground window belongs to a process UIPI hides input from.
    foreground_hidden: bool,
    state: EscapeState,
    on_press: Box<dyn Fn() + Send>,
}

impl Context {
    fn update_blind(&mut self, away: bool, foreground_hidden: bool) {
        if (away, foreground_hidden) != (self.away, self.foreground_hidden) {
            self.away = away;
            self.foreground_hidden = foreground_hidden;
            self.state.set_blind(away || foreground_hidden);
        }
    }
}

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
enum Signal {
    /// Observation stops (lock, logoff, disconnect, suspend).
    Away,
    /// The session is back (unlock, logon, connect, resume). Also forgets
    /// when no `Away` was seen: the report may be the first sign of it.
    Back,
    /// The input desktop changed (either direction; secure desktop, UAC).
    DesktopSwitch,
    /// The foreground changed to this window.
    Foreground(HWND),
}

fn on_signal(signal: Signal) {
    CONTEXT.with(|context| {
        let mut context = context.borrow_mut();
        let Some(context) = context.as_mut() else {
            return;
        };
        match signal {
            Signal::Away => context.update_blind(true, context.foreground_hidden),
            Signal::Back => {
                context.update_blind(false, context.foreground_hidden);
                context.state.forget();
            }
            Signal::DesktopSwitch => context.state.forget(),
            // Events are queued: judge the window the event names. No
            // window is no evidence either way.
            Signal::Foreground(hwnd) if !hwnd.is_invalid() => {
                context.update_blind(context.away, !observable(hwnd));
            }
            Signal::Foreground(_) => {}
        }
    });
}

/// UIPI rank of a process: (integrity RID, UIAccess). `None` when the token
/// cannot be read, which callers treat as unobservable.
fn rank_of(process: HANDLE) -> Option<(u32, bool)> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
    let read = |class: TOKEN_INFORMATION_CLASS, buffer: &mut [u64; 16]| {
        let mut needed = 0u32;
        unsafe {
            GetTokenInformation(
                token,
                class,
                Some(buffer.as_mut_ptr().cast()),
                std::mem::size_of_val(buffer) as u32,
                &mut needed,
            )
        }
        .is_ok()
    };
    let mut buffer = [0u64; 16];
    let integrity = read(TokenIntegrityLevel, &mut buffer)
        .then(|| unsafe {
            let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            let sid = label.Label.Sid;
            let count = *GetSidSubAuthorityCount(sid);
            (count > 0).then(|| *GetSidSubAuthority(sid, u32::from(count) - 1))
        })
        .flatten();
    let mut buffer = [0u64; 16];
    let ui_access = read(TokenUIAccess, &mut buffer).then(|| buffer[0] as u32 != 0);
    unsafe {
        let _ = CloseHandle(token);
    }
    Some((integrity?, ui_access?))
}

/// Whether UIPI lets this process's hook see input while `window` is in the
/// foreground: its process is at most our integrity level and, unless we
/// have UIAccess ourselves, does not have UIAccess. A process whose token
/// cannot be read (elevated, protected) counts as unobservable.
pub(super) fn observable(window: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == 0 {
        return false;
    }
    let Some((ours, our_ui_access)) = rank_of(unsafe { GetCurrentProcess() }) else {
        return false;
    };
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return false;
    };
    let theirs = rank_of(process);
    unsafe {
        let _ = CloseHandle(process);
    }
    theirs.is_some_and(|(theirs, their_ui_access)| {
        theirs <= ours && (our_ui_access || !their_ui_access)
    })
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
            let veto_now = context.veto.load(Ordering::SeqCst);
            if veto_now != context.veto_seen {
                // A veto came or went since the last key: while it held,
                // handy-keys may have swallowed modifier edges of a
                // modifier-only binding, so forget what was seen.
                context.state.forget();
                context.veto_seen = veto_now;
            }
            let veto = veto_now % 2 == 1;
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
                on_signal(Signal::Back)
            }
            _ => {}
        },
        WM_POWERBROADCAST => match wparam.0 as u32 {
            PBT_APMSUSPEND => on_signal(Signal::Away),
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => on_signal(Signal::Back),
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
    on_signal(if event == EVENT_SYSTEM_DESKTOPSWITCH {
        Signal::DesktopSwitch
    } else {
        Signal::Foreground(hwnd)
    });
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
    /// `veto` is odd while a configured binding can hide its modifiers from
    /// this hook (a modifier-only handy-keys binding); Escape is then never
    /// claimed and the overlay and tray remain the way to cancel.
    pub(super) fn start(
        requested: &'static AtomicBool,
        veto: &'static AtomicU64,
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
                        veto_seen: veto.load(Ordering::SeqCst),
                        away: false,
                        foreground_hidden: false,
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
                    // Without every boundary monitor a missed edge could go
                    // unnoticed: refuse to start, so Escape is never claimed
                    // and the overlay and tray remain the way to cancel.
                    let monitored =
                        watcher.is_some() && events.iter().all(|event| !event.is_invalid());
                    if monitored {
                        on_signal(Signal::Foreground(GetForegroundWindow()));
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
