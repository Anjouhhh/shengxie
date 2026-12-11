#[cfg(not(windows))]
fn main() {
    panic!("This regression probe requires a Windows desktop");
}

// The production sources, unchanged: pure state, the snapshot adapter and the
// hook thread (which reaches the other two as `super::`).
#[cfg(windows)]
#[path = "../../../../src-tauri/src/shortcut/escape_snapshot.rs"]
mod escape_snapshot;
#[cfg(windows)]
#[path = "../../../../src-tauri/src/shortcut/escape_state.rs"]
mod escape_state;
#[cfg(windows)]
#[path = "../../../../src-tauri/src/shortcut/windows_escape.rs"]
mod windows_escape;

#[cfg(windows)]
fn main() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::thread;
    use std::time::{Duration, Instant};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, CreateDesktopExW, OpenInputDesktop, SetThreadDesktop, SwitchDesktop,
        DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEWINDOW, DESKTOP_HOOKCONTROL, DESKTOP_JOURNALRECORD,
        DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, HDESK,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
        KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, MOD_SHIFT, VK_ESCAPE, VK_LCONTROL, VK_LSHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, PeekMessageW, SendMessageW, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
        PM_REMOVE, WM_HOTKEY, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK,
        WTS_SESSION_UNLOCK,
    };
    use windows_escape::{WindowsEscape, WATCHER_CLASS};

    static REQUESTED: AtomicBool = AtomicBool::new(false);
    static VETO: AtomicBool = AtomicBool::new(false);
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
            press(VK_LCONTROL.0, false);
            shift(false);
            escape(false);
        }
    }

    unsafe { RegisterHotKey(None, BARE, HOT_KEY_MODIFIERS(0), VK_ESCAPE.0.into()) }
        .expect("register downstream Escape detector");
    unsafe { RegisterHotKey(None, SHIFTED, MOD_SHIFT, VK_ESCAPE.0.into()) }
        .expect("register downstream Shift+Escape detector");
    println!(
        "probe thread source before hook: {:?}",
        escape_snapshot::source()
    );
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
    // thread's own window procedure handles.
    let notify = |message: u32, code: u32| unsafe {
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

    // --- Lifecycle (unchanged contract) ---
    escape(false);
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
    check("first fresh press can cancel C", true, None);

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

    // --- Combinations are passed through, never claimed ---
    shift(true);
    escape(true);
    check(
        "Shift+Escape pressed while armed passes through",
        false,
        Some(SHIFTED),
    );
    escape(false);
    shift(false);
    escape(true);
    check("bare Escape after Shift release cancels", true, None);
    escape(false);

    // QA r2 ②: modifier push-to-talk held from before arming (normal start).
    arm(false);
    shift(true);
    thread::sleep(WAIT);
    arm(true);
    escape(true);
    check(
        "modifier held across arm: Shift+Escape passes through",
        false,
        Some(SHIFTED),
    );
    escape(false);
    // Queued start: disarm/re-arm (or a coalesced restart) with Shift held.
    arm(false);
    arm(true);
    escape(true);
    check(
        "modifier held across restart: still not bare",
        false,
        Some(SHIFTED),
    );
    escape(false);
    shift(false);
    escape(true);
    check("after the modifier release bare Escape cancels", true, None);
    escape(false);

    // --- K2: modifier-only binding configured => never claimed ---
    VETO.store(true, Ordering::SeqCst);
    escape(true);
    check("veto: armed bare Escape passes through", false, Some(BARE));
    escape(false);
    VETO.store(false, Ordering::SeqCst);
    // handy-keys may have swallowed modifiers that are still held: after the
    // veto lifts nothing is known until a verified resync.
    escape(true);
    check(
        "veto lifted: unknown until resync, passes",
        false,
        Some(BARE),
    );
    escape(false);
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    escape(true);
    check("after a verified resync: bare Escape cancels", true, None);
    escape(false);
    thread::sleep(WAIT);

    // --- K1: boundaries through the production watcher window ---
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
    escape(true);
    check(
        "locked: every key unknown, Escape passes through",
        false,
        Some(BARE),
    );
    escape(false);
    thread::sleep(WAIT);
    escape(true);
    check(
        "still locked after a seen release: no claim",
        false,
        Some(BARE),
    );
    escape(false);
    thread::sleep(WAIT);
    let source = escape_snapshot::source();
    println!("probe thread source at unlock: {source:?}");
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    escape(true);
    check(
        "unlock with verified snapshot: bare Escape cancels",
        true,
        None,
    );
    escape(false);

    // L1: Shift held into the lock, released while locked.
    shift(true);
    thread::sleep(WAIT);
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
    shift(false);
    thread::sleep(WAIT);
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    escape(true);
    check(
        "released during lock: snapshot says up, cancels",
        true,
        None,
    );
    escape(false);

    // L1': Shift newly pressed while locked and held across unlock.
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
    shift(true);
    thread::sleep(WAIT);
    notify(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    escape(true);
    check(
        "pressed during lock, held at unlock: passes through",
        false,
        Some(SHIFTED),
    );
    escape(false);
    shift(false);
    escape(true);
    check("after that release: cancels", true, None);
    escape(false);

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
    escape(true);
    check("first press after its release cancels", true, None);
    escape(false);
    thread::sleep(WAIT);

    // --- A real desktop switch: verified source vs a zero that is a failure ---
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

    // A thread attached to a desktop that does not take input: the adapter
    // must refuse to read, and a raw read shows why (Shift held, reads 0).
    shift(true);
    thread::sleep(WAIT);
    let other_handle = other.0 as usize;
    let (source_off, read_off, raw_off, refused) = thread::spawn(move || {
        unsafe { SetThreadDesktop(HDESK(other_handle as _)) }.expect("attach to second desktop");
        let source = escape_snapshot::source();
        let read = escape_snapshot::snapshot(escape_state::snapshot_keys());
        // Test-only raw read (outside the app tree, not under the guard).
        let raw = unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) };
        let refused = source == escape_snapshot::Source::Interrupted && read.is_none();
        (format!("{source:?}"), format!("{read:?}"), raw, refused)
    })
    .join()
    .expect("off-desktop thread");
    let raw_here = unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) };
    println!(
        "off-input-desktop thread: source={source_off:?} snapshot={read_off:?} raw_lshift={raw_off:#06x}; input-desktop thread raw_lshift={raw_here:#06x}"
    );
    assert!(
        refused,
        "a non-input desktop is detected and its read refused"
    );
    shift(false);
    thread::sleep(WAIT);

    // Shift is held across the switch; nothing is injected while away.
    shift(true);
    thread::sleep(WAIT);
    // Never strand the runner on the probe desktop, even if an assert fails.
    struct SwitchBack(usize);
    impl Drop for SwitchBack {
        fn drop(&mut self) {
            unsafe {
                let _ = SwitchDesktop(HDESK(self.0 as _));
            }
        }
    }
    let _switch_back = SwitchBack(original.0 as usize);
    unsafe { SwitchDesktop(other) }.expect("switch to the second desktop");
    thread::sleep(Duration::from_millis(500));
    let away = escape_snapshot::source();
    let read_away = escape_snapshot::snapshot(escape_state::snapshot_keys());
    // Test-only raw read (outside the app tree): the failure mode the adapter
    // must refuse. Shift is held, yet a call from a non-input desktop is zero.
    let raw_shift = unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) };
    println!(
        "other desktop active: source={away:?} snapshot={read_away:?} raw_lshift={raw_shift:#06x}"
    );
    assert_eq!(
        away,
        escape_snapshot::Source::Interrupted,
        "another input desktop is detected"
    );
    assert_eq!(read_away, None, "a read that may have failed is refused");
    unsafe { SwitchDesktop(original) }.expect("switch back");
    thread::sleep(Duration::from_millis(500));
    let raw_back = unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) };
    println!(
        "back on the original desktop: raw_lshift={raw_back:#06x} (injected Shift never released)"
    );
    println!(
        "back on the original desktop: source={:?}",
        escape_snapshot::source()
    );
    // EXPERIMENT: what the OS itself makes of Shift+Esc after the switch.
    arm(false);
    escape(true);
    let edge = rx.recv_timeout(WAIT).is_ok();
    let mut message = MSG::default();
    let mut found = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if unsafe { PeekMessageW(&mut message, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE) }.as_bool() {
            found = Some(message.wParam.0 as i32);
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    println!("EXPERIMENT disarmed Esc after switch back with injected Shift still down: cancel_edge={edge} downstream={found:?} (1=bare, 2=Shift+Esc)");
    escape(false);
    shift(true); // a fresh Shift down edge (like a physical autorepeat)
    thread::sleep(WAIT);
    let raw_again = unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) };
    escape(true);
    let mut found2 = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if unsafe { PeekMessageW(&mut message, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE) }.as_bool() {
            found2 = Some(message.wParam.0 as i32);
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    println!(
        "EXPERIMENT after a repeated Shift down: raw_lshift={raw_again:#06x} downstream={found2:?}"
    );
    escape(false);
    arm(true);
    shift(false);
    escape(true);
    check("after the Shift release: cancels", true, None);
    escape(false);
    unsafe {
        let _ = CloseDesktop(other);
        let _ = CloseDesktop(original);
    }
}
