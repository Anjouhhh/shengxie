//! Keep the physical Escape edge independent of the dictation lifecycle.
//! A dynamically registered hotkey only knows its current registration; on
//! Windows, even MOD_NOREPEAT can report an injected repeated down after
//! unregister/register. Observe on one hook and only claim Escape while armed.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_UP, MSG, PM_NOREMOVE,
    WH_KEYBOARD_LL, WM_QUIT,
};

const VK_ESCAPE: u32 = 0x1b;

#[derive(Default)]
struct EscapeEdge {
    down: bool,
    claimed: bool,
    modifiers: u16,
    was_armed: bool,
    seen_arm: u64,
}

impl EscapeEdge {
    // Returns (notify coordinator, suppress delivery to the next hook).
    fn observe(
        &mut self,
        vk: u32,
        up: bool,
        alt_down: bool,
        armed: bool,
        arm: u64,
    ) -> (bool, bool) {
        // Modifier state is tracked from edges, never polled (handy-keys keeps
        // swallowed keys out of the async key state). A release on the secure
        // desktop (Win+L, UAC) or in an elevated window never reaches this
        // hook, so forget modifiers whenever cancellation becomes armed: a lost
        // release can then block bare Esc for at most the current arm. `arm`
        // counts set_armed(true) calls, so a disarm/rearm with no keystroke in
        // between (e.g. a recording started by mouse) still resets. Alt is
        // also gated by LLKHF_ALTDOWN, which Windows keeps for a held Alt.
        if armed && (!self.was_armed || arm != self.seen_arm) {
            self.modifiers = 0;
            self.seen_arm = arm;
        }
        self.was_armed = armed;
        if vk != VK_ESCAPE {
            // VK_SHIFT..VK_MENU, left/right Windows and left/right Shift/Ctrl/Alt.
            let bit = match vk {
                0x10..=0x12 => 1 << (vk - 0x10),
                0x5b..=0x5c => 1 << (vk - 0x5b + 3),
                0xa0..=0xa5 => 1 << (vk - 0xa0 + 5),
                _ => 0,
            };
            if up {
                self.modifiers &= !bit;
            } else {
                self.modifiers |= bit;
            }
            return (false, false);
        }
        if up {
            self.down = false;
            let claimed = std::mem::take(&mut self.claimed);
            return (false, armed && claimed);
        }
        if self.down {
            return (false, armed && self.claimed);
        }
        self.down = true;
        self.claimed = armed && self.modifiers == 0 && !alt_down;
        (self.claimed, self.claimed)
    }
}

struct Context {
    armed: Arc<AtomicBool>,
    arm: Arc<AtomicU64>,
    requested: &'static AtomicBool,
    epoch: &'static AtomicU64,
    edge: EscapeEdge,
    on_press: Box<dyn Fn() + Send>,
}

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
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
            let (press, suppress) = context.edge.observe(
                key.vkCode,
                key.flags.contains(LLKHF_UP),
                key.flags.contains(LLKHF_ALTDOWN),
                context.armed.load(Ordering::SeqCst) && context.requested.load(Ordering::SeqCst),
                // Both counters only grow, so the sum changes whenever either
                // a backend arm or a lifecycle request (even a coalesced one) happens.
                context
                    .arm
                    .load(Ordering::SeqCst)
                    .wrapping_add(context.epoch.load(Ordering::SeqCst)),
            );
            if press {
                // The only production callback sends a coordinator message;
                // never do recording or UI work inside the hook.
                (context.on_press)();
            }
            suppress
        });
        if suppress {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, message, value) }
}

/// Process-lifetime Windows observer. No idle keystroke is consumed and no
/// keystrokes are recorded. Arming changes capture behavior, not hook identity.
pub(super) struct WindowsEscape {
    armed: Arc<AtomicBool>,
    arm: Arc<AtomicU64>,
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl WindowsEscape {
    pub(super) fn start(
        requested: &'static AtomicBool,
        epoch: &'static AtomicU64,
        on_press: impl Fn() + Send + 'static,
    ) -> Result<Self, String> {
        let armed = Arc::new(AtomicBool::new(false));
        let worker_armed = Arc::clone(&armed);
        let arm = Arc::new(AtomicU64::new(0));
        let worker_arm = Arc::clone(&arm);
        let (ready, result) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("dictation-escape".into())
            .spawn(move || {
                CONTEXT.with(|context| {
                    *context.borrow_mut() = Some(Context {
                        armed: worker_armed,
                        arm: worker_arm,
                        requested,
                        epoch,
                        edge: EscapeEdge::default(),
                        on_press: Box::new(on_press),
                    });
                });
                let mut message = MSG::default();
                unsafe {
                    // Create the thread message queue before reporting readiness.
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                    let hook = GetModuleHandleW(None).and_then(|module| {
                        SetWindowsHookExW(
                            WH_KEYBOARD_LL,
                            Some(keyboard_hook),
                            Some(HINSTANCE(module.0)),
                            0,
                        )
                    });
                    match hook {
                        Ok(hook) => {
                            if ready.send(Ok(GetCurrentThreadId())).is_ok() {
                                while GetMessageW(&mut message, None, 0, 0).0 > 0 {}
                            }
                            let _ = UnhookWindowsHookEx(hook);
                        }
                        Err(error) => {
                            let _ = ready.send(Err(error.to_string()));
                        }
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        let thread_id = result.recv().map_err(|error| error.to_string())??;
        Ok(Self {
            armed,
            arm,
            thread_id,
            worker: Some(worker),
        })
    }

    pub(super) fn set_armed(&self, armed: bool) {
        if armed {
            // Bump before arming so any key seen armed also sees the new arm.
            self.arm.fetch_add(1, Ordering::SeqCst);
        }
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
