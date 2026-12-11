#[cfg(not(windows))]
fn main() {
    panic!("This regression probe requires a Windows desktop");
}

// The production sources, unchanged: the pure key state and the hook thread
// (which reaches it as `super::escape_state`).
#[cfg(windows)]
#[path = "../../../../src-tauri/src/shortcut/escape_state.rs"]
mod escape_state;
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
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, CreateDesktopExW, OpenInputDesktop, SwitchDesktop, DESKTOP_CONTROL_FLAGS,
        DESKTOP_CREATEWINDOW, DESKTOP_HOOKCONTROL, DESKTOP_JOURNALRECORD, DESKTOP_READOBJECTS,
        DESKTOP_SWITCHDESKTOP, HDESK,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, KEYBD_EVENT_FLAGS,
        KEYEVENTF_KEYUP, MOD_SHIFT, VK_ESCAPE, VK_F9, VK_LSHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, PeekMessageW, SendMessageW, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
        PM_REMOVE, WM_HOTKEY, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK,
        WTS_SESSION_UNLOCK,
    };
    use windows_escape::{WindowsEscape, WATCHER_CLASS};

    static REQUESTED: AtomicBool = AtomicBool::new(false);
    static VETO: AtomicU64 = AtomicU64::new(0);
    // Downstream system hotkeys see what our hook passes through: bare Esc
    // and Shift+Esc (RegisterHotKey matches modifiers exactly).
    const BARE: i32 = 1;
    const SHIFTED: i32 = 2;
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
    fn shift(down: bool) {
        press(VK_LSHIFT.0, down);
    }
    /// Lets the hook see every tracked key go up once (the hook knows no key
    /// state it has not seen). Stands in for a user who has typed a while.
    fn see_all_up() {
        for vk in escape_state::MODIFIER_KEYS
            .into_iter()
            .chain([escape_state::VK_ESCAPE])
        {
            press(vk as u16, false);
        }
        thread::sleep(WAIT);
    }
    fn observe_downstream(expect: Option<i32>, label: &str) {
        let deadline = Instant::now()
            + if expect.is_some() {
                Duration::from_secs(2)
            } else {
                WAIT
            };
        let mut message = MSG::default();
        let mut found = None;
        while Instant::now() < deadline {
            if unsafe { PeekMessageW(&mut message, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE) }
                .as_bool()
            {
                found = Some(message.wParam.0 as i32);
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        println!("{label}: downstream={found:?}");
        assert_eq!(found, expect, "{label}");
    }

    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            REQUESTED.store(false, Ordering::SeqCst);
            unsafe {
                let _ = UnregisterHotKey(None, BARE);
                let _ = UnregisterHotKey(None, SHIFTED);
            }
            press(VK_F9.0, false);
            shift(false);
            escape(false);
        }
    }

    unsafe { RegisterHotKey(None, BARE, HOT_KEY_MODIFIERS(0), VK_ESCAPE.0.into()) }
        .expect("register downstream Escape detector");
    unsafe { RegisterHotKey(None, SHIFTED, MOD_SHIFT, VK_ESCAPE.0.into()) }
        .expect("register downstream Shift+Escape detector");
    let (tx, rx) = mpsc::channel();
    let hook = WindowsEscape::start(&REQUESTED, &VETO, move || {
        let _ = tx.send(());
    })
    .expect("install production Escape hook");
    let _cleanup = Cleanup;
    let watcher = unsafe {
        let class: Vec<u16> = WATCHER_CLASS.encode_utf16().chain([0]).collect();
        FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null())
    }
    .expect("find the production watcher window");
    // Delivered exactly like a real notification: a message the hook
    // thread's own window procedure handles. Earlier injected keys are
    // given time to reach the hook first.
    let notify = |message: u32, code: u32| unsafe {
        thread::sleep(WAIT);
        SendMessageW(
            watcher,
            message,
            Some(WPARAM(code as usize)),
            Some(LPARAM(0)),
        );
    };
    let arm = |armed: bool| {
        REQUESTED.store(armed, Ordering::SeqCst);
        hook.set_armed(armed);
    };
    let check = |label: &str, received: bool, downstream: Option<i32>| {
        let observed = if received {
            rx.recv_timeout(Duration::from_secs(2)).is_ok()
        } else {
            rx.recv_timeout(WAIT).is_ok()
        };
        println!("{label}: cancel_edges={}", u8::from(observed));
        assert_eq!(observed, received, "{label}");
        observe_downstream(downstream, label);
    };

    // --- Nothing seen yet: never claimed ---
    arm(true);
    escape(true);
    check(
        "startup, keys never seen: armed Escape passes through",
        false,
        Some(BARE),
    );
    escape(false);
    arm(false);
    see_all_up();

    // --- Lifecycle: one edge per press across disarm/re-arm ---
    escape(true);
    check("idle Escape goes downstream", false, Some(BARE));
    escape(false);
    arm(true);
    escape(true);
    check("one edge discards B", true, None);
    escape(true);
    check("repeated down cannot cancel A", false, None);

    arm(false); // A drains and app disarms cancellation.
    escape(true);
    check(
        "held across disarm: idle goes downstream",
        false,
        Some(BARE),
    );
    arm(true); // C starts.
    escape(true);
    check("held across re-arm: C survives", false, None);
    escape(false);
    escape(true);
    check("first fresh press after release can cancel C", true, None);

    arm(false);
    escape(false); // Release in the disarmed gap.
    escape(true);
    check(
        "fresh press during the gap is not a cancel",
        false,
        Some(BARE),
    );
    arm(true);
    escape(true);
    check(
        "a press begun in the gap cannot become a cancel by repeating",
        false,
        Some(BARE),
    );
    escape(false);
    escape(true);
    check("first new press after gap hold cancels", true, None);
    escape(false);
    thread::sleep(WAIT);

    // --- QA r2 ②: modifier push-to-talk (Shift+F9 here; Ctrl+Esc would open
    // the Start menu on the runner) held from before arming ---
    arm(false);
    shift(true);
    press(VK_F9.0, true);
    thread::sleep(WAIT);
    arm(true); // normal start: the press armed cancellation
    escape(true);
    check(
        "normal: modifier held across arm, Shift+Escape passes through",
        false,
        Some(SHIFTED),
    );
    escape(false);
    // Queued start: disarm/re-arm with the modifier still held.
    arm(false);
    arm(true);
    escape(true);
    check(
        "queued: modifier held across restart, still not bare",
        false,
        Some(SHIFTED),
    );
    escape(false);
    // F9 released first, Shift still held.
    press(VK_F9.0, false);
    escape(true);
    check(
        "F9 released first, Shift held: still not bare",
        false,
        Some(SHIFTED),
    );
    escape(false);
    shift(false);
    escape(true);
    check("after the modifier release bare Escape cancels", true, None);
    escape(false);

    // --- K2-b: a modifier-only binding is configured => never claimed ---
    VETO.fetch_add(1, Ordering::SeqCst); // odd: vetoed
    escape(true);
    check("veto: armed bare Escape passes through", false, Some(BARE));
    escape(false);
    VETO.fetch_add(1, Ordering::SeqCst); // even: lifted
                                         // handy-keys may have swallowed modifiers that are still held: after the
                                         // veto lifts nothing is known until the keys are seen again.
    escape(true);
    check(
        "veto lifted: keys unknown, Escape passes through",
        false,
        Some(BARE),
    );
    escape(false);
    see_all_up();
    escape(true);
    check(
        "veto lifted, keys seen again: bare Escape cancels",
        true,
        None,
    );
    escape(false);
    // A veto that comes and goes with no key seen in between (handy-keys
    // swallowed every edge meanwhile) still forgets.
    VETO.fetch_add(2, Ordering::SeqCst);
    escape(true);
    check(
        "veto pulse between keys: keys unknown, passes through",
        false,
        Some(BARE),
    );
    escape(false);
    see_all_up();
    escape(true);
    check("after the pulse, keys seen again: cancels", true, None);
    escape(false);

    // --- Boundaries through the production watcher window ---
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
    escape(true);
    check("locked: Escape passes through", false, Some(BARE));
    escape(false);
    see_all_up();
    escape(true);
    check(
        "locked: edges seen while away are not evidence",
        false,
        Some(BARE),
    );
    escape(false);
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    escape(true);
    check(
        "unlocked: still unknown, Escape passes through",
        false,
        Some(BARE),
    );
    escape(false);
    see_all_up();
    escape(true);
    check("unlocked, keys seen again: bare Escape cancels", true, None);
    escape(false);

    // L1: Shift held into the lock, its release not seen in time.
    shift(true);
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
    shift(false);
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    escape(true);
    check(
        "Shift released while locked: unknown, passes through",
        false,
        Some(BARE),
    );
    escape(false);
    see_all_up();

    // L1': Shift newly pressed while locked and held across unlock.
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
    shift(true);
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    escape(true);
    check(
        "Shift pressed while locked, held at unlock: passes through",
        false,
        Some(SHIFTED),
    );
    escape(false);
    shift(false);
    see_all_up();
    escape(true);
    check("after that release, keys seen: cancels", true, None);
    escape(false);

    // An unlock reported without a lock: forgets as well.
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    escape(true);
    check("late unlock alone: passes through", false, Some(BARE));
    escape(false);
    see_all_up();

    // L4: Escape held across suspend/resume.
    arm(false);
    escape(true);
    check("idle Escape before suspend", false, Some(BARE));
    notify(WM_POWERBROADCAST, PBT_APMSUSPEND);
    notify(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC);
    arm(true);
    escape(true);
    check(
        "Escape held across resume: repeat is not a fresh press",
        false,
        Some(BARE),
    );
    escape(false);
    see_all_up();
    escape(true);
    check(
        "first press after its release, keys seen: cancels",
        true,
        None,
    );
    escape(false);
    thread::sleep(WAIT);

    // --- A real desktop switch reaches the hook as EVENT_SYSTEM_DESKTOPSWITCH ---
    let original =
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_SWITCHDESKTOP) }
            .expect("open the current input desktop");
    // A small heap: hosted runners refuse a default-sized second desktop
    // (CreateDesktopW: 0x80070008, run 48688879608).
    let other = unsafe {
        CreateDesktopExW(
            w!("ShengxieEscapeProbe"),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            DESKTOP_READOBJECTS.0
                | DESKTOP_CREATEWINDOW.0
                | DESKTOP_HOOKCONTROL.0
                | DESKTOP_JOURNALRECORD.0
                | DESKTOP_SWITCHDESKTOP.0,
            None,
            256,
            None,
        )
    }
    .expect("create a second desktop");
    struct SwitchBack(usize);
    impl Drop for SwitchBack {
        fn drop(&mut self) {
            unsafe {
                let _ = SwitchDesktop(HDESK(self.0 as _));
            }
        }
    }
    // Every key known up, nothing held: only the switch event itself can
    // make the next Escape pass through.
    see_all_up();
    let _switch_back = SwitchBack(original.0 as usize);
    unsafe { SwitchDesktop(other) }.expect("switch to the second desktop");
    thread::sleep(Duration::from_millis(500));
    unsafe { SwitchDesktop(original) }.expect("switch back");
    thread::sleep(Duration::from_millis(500));
    escape(true);
    check(
        "after a desktop switch: keys unknown, Escape passes through",
        false,
        Some(BARE),
    );
    escape(false);
    see_all_up();
    escape(true);
    check("after the switch, keys seen again: cancels", true, None);
    escape(false);
    unsafe {
        let _ = CloseDesktop(other);
        let _ = CloseDesktop(original);
    }
}
