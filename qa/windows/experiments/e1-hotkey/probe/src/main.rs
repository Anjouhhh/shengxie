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
        for key_up in [false, true] {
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
            let accepted = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
            println!(
                "{}us SendInput key_up={key_up} accepted={accepted}",
                started.elapsed().as_micros()
            );
            if accepted != 1 {
                return Err(std::io::Error::last_os_error().into());
            }
            if !key_up {
                thread::sleep(Duration::from_millis(80));
            }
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
