//! Which shortcut bindings Shengxie warns about or refuses.
//!
//! Binding strings use handy-keys' format (`"ctrl+space"`, `"alt_right"`,
//! `"ctrl+shift+d"`), case-insensitive, `+`-separated.

use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingWarning {
    /// Ctrl+Space toggles the Chinese IME on Windows; pressing it to dictate
    /// also flips the input method.
    ImeToggleConflict,
}

/// One part of a binding, with handy-keys' side-specific aliases folded into
/// a group name for the parts this policy cares about.
fn canonical_part(part: &str) -> String {
    let p = part.trim().to_ascii_lowercase();
    match p.as_str() {
        "ctrl" | "control" | "ctrlleft" | "ctrl_left" | "lctrl" | "controlleft"
        | "control_left" | "lcontrol" | "ctrlright" | "ctrl_right" | "rctrl" | "controlright"
        | "control_right" | "rcontrol" => "ctrl".into(),
        "shift" | "shiftleft" | "shift_left" | "lshift" | "shiftright" | "shift_right"
        | "rshift" => "shift".into(),
        " " => "space".into(),
        _ => p,
    }
}

fn parts(binding: &str) -> BTreeSet<String> {
    binding
        .split('+')
        .filter(|p| !p.trim().is_empty() || *p == " ")
        .map(canonical_part)
        .collect()
}

pub fn binding_warning(binding: &str) -> Option<BindingWarning> {
    let parts = parts(binding);
    let ctrl_space: BTreeSet<String> = ["ctrl", "space"].iter().map(|s| s.to_string()).collect();
    (parts == ctrl_space).then_some(BindingWarning::ImeToggleConflict)
}

/// A lone Shift (either side) is refused: it fires on every capital letter.
pub fn binding_allowed(binding: &str) -> bool {
    let raw: Vec<&str> = binding
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if raw.is_empty() {
        return false;
    }
    !(raw.len() == 1 && canonical_part(raw[0]) == "shift")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_space_warns() {
        assert_eq!(
            binding_warning("ctrl+space"),
            Some(BindingWarning::ImeToggleConflict)
        );
        assert_eq!(
            binding_warning("Control+Space"),
            Some(BindingWarning::ImeToggleConflict)
        );
        assert_eq!(
            binding_warning("space+ctrl_left"),
            Some(BindingWarning::ImeToggleConflict)
        );
        assert_eq!(binding_warning("alt_right"), None);
        assert_eq!(binding_warning("ctrl+shift+space"), None);
        assert_eq!(binding_warning("f9"), None);
    }

    #[test]
    fn shift_alone_rejected() {
        for b in ["shift", "shift_left", "shift_right", "Shift_Left", "rshift"] {
            assert!(!binding_allowed(b), "{b} must be refused");
        }
        assert!(binding_allowed("ctrl+shift+d"));
        assert!(binding_allowed("shift+f9"));
        assert!(binding_allowed("alt_right"));
        assert!(binding_allowed("f9"));
        assert!(!binding_allowed(""));
    }
}
