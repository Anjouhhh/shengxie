#[cfg(not(windows))]
fn main() {
    eprintln!("E1 probe requires an interactive Windows desktop. No experiment was run.");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use handy_keys::{Hotkey, HotkeyManager, HotkeyState};
    use std::{
        mem::size_of,
        thread,
        time::{Duration, Instant},
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, VK_RMENU,
    };

    let mode = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [flag] if flag == "--inject-right-alt" => "injected",
        [flag] if flag == "--observe-right-alt" => "operator",
        _ => return Err("Choose --inject-right-alt or --observe-right-alt. Close Shengxie/Handy, and focus a blank, non-sensitive window.".into()),
    };
    let manager = HotkeyManager::new()?;
    let id = manager.register("alt_right".parse::<Hotkey>()?)?;
    let started = Instant::now();
    if mode == "injected" {
        // 0.3.5 spawns the hook thread without a readiness acknowledgement.
        // This is an experiment-only settling delay, not a readiness check.
        thread::sleep(Duration::from_millis(500));
        let send_right_alt = |key_up: bool| -> u32 {
            let flags = if key_up {
                KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
            } else {
                KEYEVENTF_EXTENDEDKEY
            };
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_RMENU,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            };
            unsafe { SendInput(&[input], size_of::<INPUT>() as i32) }
        };

        // If key-down is accepted, this guard sends key-up on any early exit
        // or unwind (for example a panic while printing) so the probe does not
        // leave right Alt logically held. It does not cover the process being
        // killed (Ctrl+C, console close) between the two injections.
        struct HeldRightAlt<F: Fn(bool) -> u32> {
            send: F,
            armed: bool,
        }
        impl<F: Fn(bool) -> u32> Drop for HeldRightAlt<F> {
            fn drop(&mut self) {
                if self.armed {
                    let accepted = (self.send)(true);
                    let error = std::io::Error::last_os_error();
                    if accepted == 1 {
                        eprintln!("cleanup SendInput key_up=true accepted={accepted}");
                    } else {
                        // GetLastError is meaningful only when SendInput failed.
                        eprintln!(
                            "cleanup SendInput key_up=true accepted={accepted} last_error={error}"
                        );
                        eprintln!("WARNING: right Alt may still be logically held; press and release right Alt once before continuing.");
                    }
                }
            }
        }

        let down = send_right_alt(false);
        let down_error = std::io::Error::last_os_error();
        if down != 1 {
            // No key-down was accepted, so there is nothing to release.
            println!(
                "{}us SendInput key_up=false accepted={down}",
                started.elapsed().as_micros()
            );
            return Err(format!("key-down injection failed ({down_error})").into());
        }
        let mut held = HeldRightAlt {
            send: send_right_alt,
            armed: true,
        };
        println!(
            "{}us SendInput key_up=false accepted={down}",
            started.elapsed().as_micros()
        );
        thread::sleep(Duration::from_millis(80));
        let up = (held.send)(true);
        let up_error = std::io::Error::last_os_error();
        if up == 1 {
            // Disarm before printing: a panic in println! must not trigger a
            // second, unpaired key-up from the guard.
            held.armed = false;
        }
        println!(
            "{}us SendInput key_up=true accepted={up}",
            started.elapsed().as_micros()
        );
        if up != 1 {
            // Leave the guard armed: dropping it retries key-up once and logs it.
            drop(held);
            return Err(format!(
                "key-up injection failed ({up_error}); cleanup attempted, see stderr"
            )
            .into());
        }
    } else {
        println!("Ready: press and release right Alt once within 15 seconds.");
    }

    let deadline = Instant::now() + Duration::from_secs(if mode == "injected" { 2 } else { 15 });
    let mut observed = Vec::new();
    while Instant::now() < deadline {
        while let Some(event) = manager.try_recv() {
            println!(
                "{}us manager event: {event:?}",
                started.elapsed().as_micros()
            );
            if event.id == id {
                observed.push(event.state);
            }
        }
        if mode == "operator" && observed.len() >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    manager.unregister(id)?;
    if observed != [HotkeyState::Pressed, HotkeyState::Released] {
        return Err(format!("Expected exactly Pressed then Released, got {observed:?}").into());
    }
    println!("E1(a): manager reported Pressed then Released in {mode} mode. Producer provenance not established; no notification-order or microphone evidence.");
    Ok(())
}
