//! The one place allowed to read the system's asynchronous key state
//! (`async_key_state_not_used` keeps an exception for this file only).
//!
//! It is called from the Escape hook thread when observation resumes after an
//! interruption, never when recording starts, never from an Escape callback
//! and never on a timer. A zero from the async read means "up" only when the
//! call could have succeeded: the documented failure causes (another input
//! desktop, UIPI against the foreground, no hook/journal access to the input
//! desktop) are each checked before and after the read, against the same
//! foreground window. Keys swallowed by another hook also read as up; the
//! caller vetoes Escape whenever the app's own bindings can swallow modifiers.

use super::escape_state::SNAPSHOT_KEYS;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TokenUIAccess, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_HOOKCONTROL, DESKTOP_JOURNALRECORD,
    DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Whether observation from this thread can be trusted right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    /// This thread's desktop takes input, with hook/journal access, and the
    /// foreground process is not above this process's integrity level.
    Valid(HWND),
    /// Positive evidence that observation is cut off: another input desktop,
    /// no access to it, or a foreground this process cannot observe.
    Interrupted,
    /// No foreground window to check (e.g. mid-activation): no evidence
    /// either way, so neither interrupt nor read.
    Undetermined,
}

fn object_name(handle: HANDLE) -> Option<Vec<u16>> {
    let mut buffer = [0u16; 256];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            Some(&mut needed),
        )
    }
    .ok()?;
    let len = buffer.iter().position(|&c| c == 0)?;
    Some(buffer[..len].to_vec())
}

/// The input desktop is this thread's desktop and grants hook/journal access.
fn input_desktop_is_ours() -> bool {
    let Ok(input) = (unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(
                DESKTOP_READOBJECTS.0 | DESKTOP_HOOKCONTROL.0 | DESKTOP_JOURNALRECORD.0,
            ),
        )
    }) else {
        return false;
    };
    let input_name = object_name(HANDLE(input.0));
    unsafe {
        let _ = CloseDesktop(input);
    }
    // GetThreadDesktop's handle is not owned and must not be closed.
    let ours: Option<HDESK> = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok();
    match (
        input_name,
        ours.and_then(|desk| object_name(HANDLE(desk.0))),
    ) {
        (Some(input), Some(ours)) => input == ours,
        _ => false,
    }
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

/// Whether UIPI lets this process observe input while `window` is in the
/// foreground: its process is at most our integrity level and, unless we
/// have UIAccess ourselves, does not have UIAccess.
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
    // A token we cannot open (elevated, protected, system) is treated as
    // unobservable: no evidence that UIPI lets us see it.
    let theirs = rank_of(process);
    unsafe {
        let _ = CloseHandle(process);
    }
    theirs.is_some_and(|(theirs, their_ui_access)| {
        theirs <= ours && (our_ui_access || !their_ui_access)
    })
}

pub(super) fn source() -> Source {
    if !input_desktop_is_ours() {
        return Source::Interrupted;
    }
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_invalid() {
        return Source::Undetermined;
    }
    if observable(foreground) {
        Source::Valid(foreground)
    } else {
        Source::Interrupted
    }
}

/// One boundary snapshot of `keys` (`true` = down), or `None` when the read
/// cannot be told apart from a failed call. The source is checked before and
/// after, and must name the same foreground window both times.
pub(super) fn snapshot(keys: [u32; SNAPSHOT_KEYS]) -> Option<[bool; SNAPSHOT_KEYS]> {
    let Source::Valid(before) = source() else {
        return None;
    };
    let mut down = [false; SNAPSHOT_KEYS];
    for (slot, vk) in down.iter_mut().zip(keys) {
        *slot = unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0;
    }
    match source() {
        Source::Valid(after) if after == before => Some(down),
        _ => None,
    }
}
