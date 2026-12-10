#[cfg(not(windows))]
fn main() {
    panic!("This regression probe requires a Windows desktop");
}

#[cfg(windows)]
#[path = "../../../../src-tauri/src/shortcut/windows_escape.rs"]
mod windows_escape;

#[cfg(windows)]
fn main() {
    use std::sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    };
    use std::thread;
    use std::time::{Duration, Instant};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, KEYBD_EVENT_FLAGS,
        KEYEVENTF_KEYUP, VK_ESCAPE, VK_LCONTROL, VK_LSHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY};
    use windows_escape::WindowsEscape;

    static REQUESTED: AtomicBool = AtomicBool::new(false);
    static EPOCH: AtomicU64 = AtomicU64::new(0);
    const DOWNSTREAM: i32 = 1;
    const WAIT: Duration = Duration::from_millis(150);

    fn press(vk: u16, down: bool) {
        let flags = if down {
            KEYBD_EVENT_FLAGS(0)
        } else {
            KEYEVENTF_KEYUP
        };
        unsafe { keybd_event(vk as u8, 0, flags, 0) };
    }
    fn escape(down: bool) {
        press(VK_ESCAPE.0, down);
    }
    fn observe_downstream(expect: bool, label: &str) {
        let deadline = Instant::now() + if expect { Duration::from_secs(2) } else { WAIT };
        let mut message = MSG::default();
        let mut found = false;
        while Instant::now() < deadline {
            if unsafe { PeekMessageW(&mut message, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE) }
                .as_bool()
            {
                assert_eq!(message.wParam.0, DOWNSTREAM as usize);
                found = true;
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        println!("{label}: downstream={found}");
        assert_eq!(found, expect, "{label}");
    }

    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            REQUESTED.store(false, Ordering::SeqCst);
            unsafe {
                let _ = UnregisterHotKey(None, DOWNSTREAM);
            }
            press(VK_LCONTROL.0, false);
            press(VK_LSHIFT.0, false);
            escape(false);
        }
    }

    // A downstream system hotkey sees any bare Esc passed through by our hook.
    // Using no modifiers and no repeat suppression is an intentional control.
    unsafe { RegisterHotKey(None, DOWNSTREAM, HOT_KEY_MODIFIERS(0), VK_ESCAPE.0.into()) }
        .expect("register downstream Escape detector");
    let (tx, rx) = mpsc::channel();
    let hook = WindowsEscape::start(&REQUESTED, &EPOCH, move || {
        let _ = tx.send(());
    })
    .expect("install production Escape hook");
    let _cleanup = Cleanup;
    let check = |label: &str, received: bool, downstream: bool| {
        let observed = if received {
            rx.recv_timeout(Duration::from_secs(2)).is_ok()
        } else {
            rx.recv_timeout(WAIT).is_ok()
        };
        println!("{label}: cancel_edges={}", u8::from(observed));
        assert_eq!(observed, received, "{label}");
        observe_downstream(downstream, label);
    };
    escape(false);
    escape(true);
    check("idle Escape goes downstream", false, true);
    escape(false);
    hook.set_armed(true);
    REQUESTED.store(true, Ordering::SeqCst);
    escape(true);
    check("one edge discards B", true, false);
    escape(true);
    check("repeated down cannot cancel A", false, false);

    REQUESTED.store(false, Ordering::SeqCst);
    hook.set_armed(false); // A drains and app unregisters cancellation.
    escape(true);
    check("held across unregister: idle goes downstream", false, true);
    hook.set_armed(true); // C starts; app registers cancellation again.
    REQUESTED.store(true, Ordering::SeqCst);
    escape(true);
    check("held across re-register: C survives", false, false);
    escape(false);
    escape(true);
    check("first fresh press can cancel C", true, false);

    REQUESTED.store(false, Ordering::SeqCst);
    hook.set_armed(false);
    escape(false); // Release in the unregistered gap.
                   // Fence the release with another idle down/up; both are observed on the same hook.
    escape(true);
    check("fresh press during the gap is not a cancel", false, true);
    hook.set_armed(true);
    REQUESTED.store(true, Ordering::SeqCst);
    escape(true);
    check(
        "a press begun in the gap cannot become a cancel by repeating",
        false,
        true,
    );
    escape(false);
    escape(true);
    check("first new press after gap hold cancels", true, false);

    REQUESTED.store(false, Ordering::SeqCst);
    hook.set_armed(false);
    escape(false);
    // The next fresh press must work even when the release was entirely idle.
    // Wait for OS input delivery as no message is expected for the idle release.
    thread::sleep(WAIT);
    hook.set_armed(true);
    REQUESTED.store(true, Ordering::SeqCst);
    press(VK_LCONTROL.0, true);
    escape(true);
    check("Ctrl+Escape is not bare Escape", false, false);
    escape(false);
    press(VK_LCONTROL.0, false);
    escape(true);
    check(
        "first bare Escape works without a prior active release",
        true,
        false,
    );
    escape(false);
    // Shift edges are tracked too. The downstream detector only matches bare
    // Esc; it cannot prove that a modified Esc reached the foreground.
    press(VK_LSHIFT.0, true);
    escape(true);
    check("Shift+Escape is not bare Escape", false, false);
    escape(false);
    press(VK_LSHIFT.0, false);
    escape(true);
    check("bare Escape after Shift release cancels", true, false);
    escape(false);

    // Stand-in for a modifier release lost to the secure desktop or an
    // elevated window: a modifier seen down before arming is forgotten, so it
    // cannot block bare Esc in a later recording. (Trade-off: a modifier that
    // is genuinely held across arming is also forgotten; Alt excepted, since
    // Windows reports a held Alt through LLKHF_ALTDOWN.)
    REQUESTED.store(false, Ordering::SeqCst);
    hook.set_armed(false);
    press(VK_LSHIFT.0, true);
    thread::sleep(WAIT);
    hook.set_armed(true);
    REQUESTED.store(true, Ordering::SeqCst);
    escape(true);
    check(
        "modifier state from before arming is forgotten",
        true,
        false,
    );
    escape(false);
    press(VK_LSHIFT.0, false);
    thread::sleep(WAIT);

    // A modifier release lost while armed, then disarm/rearm with no keystroke
    // in between (recording stopped and restarted by mouse): still forgotten.
    press(VK_LSHIFT.0, true);
    thread::sleep(WAIT); // Shift down is observed while armed.

    // Production order: stop request, its reconcile, start request, its reconcile.
    REQUESTED.store(false, Ordering::SeqCst);
    hook.set_armed(false);
    EPOCH.fetch_add(1, Ordering::SeqCst);
    REQUESTED.store(true, Ordering::SeqCst);
    hook.set_armed(true);
    escape(true);
    check(
        "modifier held while armed is forgotten after keyless rearm",
        true,
        false,
    );
    escape(false);
    press(VK_LSHIFT.0, false);
    thread::sleep(WAIT);

    // Same, but both reconcile passes coalesce (both see the start request),
    // so the backend is never disarmed or re-armed: the lifecycle epoch still
    // forgets the modifier.
    press(VK_LSHIFT.0, true);
    thread::sleep(WAIT);
    REQUESTED.store(false, Ordering::SeqCst);
    EPOCH.fetch_add(1, Ordering::SeqCst);
    REQUESTED.store(true, Ordering::SeqCst);
    escape(true);
    check(
        "modifier held while armed is forgotten after coalesced restart",
        true,
        false,
    );
    escape(false);
    press(VK_LSHIFT.0, false);
}
