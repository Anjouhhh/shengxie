//! Keep the physical Escape edge independent of the dictation lifecycle.
//! A dynamically registered hotkey only knows its current registration; on
//! Windows, even MOD_NOREPEAT can report an injected repeated down after
//! unregister/register. Observe on one hook and only claim Escape while armed.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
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
}

impl EscapeEdge {
    // Returns (notify coordinator, suppress delivery to the next hook).
    // `modified` is read from the system key state at the event, not tracked
    // from edges: a modifier released on the secure desktop (Win+L, UAC) or in
    // an elevated window never reaches this hook and would otherwise stick.
    fn observe(
        &mut self,
        vk: u32,
        up: bool,
        modified: impl FnOnce() -> bool,
        armed: bool,
    ) -> (bool, bool) {
        if vk != VK_ESCAPE {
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
        self.claimed = armed && !modified();
        (self.claimed, self.claimed)
    }
}

struct Context {
    armed: Arc<AtomicBool>,
    requested: &'static AtomicBool,
    edge: EscapeEdge,
    on_press: Box<dyn Fn() + Send>,
}

/// One read of the asynchronous key state for a fresh Escape down. Earlier
/// modifier downs have already been processed by the time this hook runs.
fn modifier_down() -> bool {
    [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(vk.0.into()) } as u16 & 0x8000 != 0)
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
                || key.flags.contains(LLKHF_ALTDOWN) || modifier_down(),
                context.armed.load(Ordering::SeqCst) && context.requested.load(Ordering::SeqCst),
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
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl WindowsEscape {
    pub(super) fn start(
        requested: &'static AtomicBool,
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
