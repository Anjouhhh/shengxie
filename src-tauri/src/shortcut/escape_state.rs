//! Platform-independent decision for one physical Escape edge on Windows.
//!
//! Key state is three-valued. A key is `Up` or `Down` only while it is
//! *known*: from an edge this hook saw while observation was not cut off.
//! Nothing else counts as evidence — not the start of a recording, not a
//! boundary notification, not the system's key state (never read; see
//! `async_key_state_not_used`). A boundary (lock, sleep, disconnect, desktop
//! switch, an elevated foreground, a modifier-only binding going away) only
//! proves that edges may have been missed, so it makes every key `Unknown`,
//! and a key stays unknown until this hook sees it go down or up again.
//!
//! Bare Escape is claimed only for a fresh press (Escape known up before it)
//! while every tracked modifier is known up, cancellation is wanted and no
//! veto applies. Everything else is passed through: never cancelled, never
//! swallowed. So after startup or a boundary Escape may pass through until
//! the modifiers have been seen again; the overlay's button and the tray's
//! "cancel all" stay available.

#![cfg_attr(not(windows), allow(dead_code))]

pub(super) const VK_ESCAPE: u32 = 0x1b;

/// Modifier keys that make Escape a combination rather than bare Escape:
/// left/right Windows and left/right Shift/Ctrl/Alt.
pub(super) const MODIFIER_KEYS: [u32; 8] = [0x5b, 0x5c, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5];

const KEYS: usize = MODIFIER_KEYS.len() + 1;
const ESCAPE_SLOT: usize = KEYS - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyState {
    Up,
    Down,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Decision {
    /// Tell the coordinator about one fresh bare-Escape press.
    pub notify: bool,
    /// Keep this event from the rest of the hook chain.
    pub suppress: bool,
}

pub(super) struct EscapeState {
    /// `None` = unknown; `Some(true)` = down.
    keys: [Option<bool>; KEYS],
    /// Observation is known to be cut off right now (session away, an
    /// unobservable foreground): edges seen meanwhile are not evidence,
    /// because the ones around them may be lost.
    blind: bool,
    /// Whether the current Escape press was claimed (its repeats and release
    /// are then swallowed too while armed).
    claimed: bool,
}

impl Default for EscapeState {
    /// Nothing has been seen yet: every key starts unknown.
    fn default() -> Self {
        Self {
            keys: [None; KEYS],
            blind: false,
            claimed: false,
        }
    }
}

fn slot_of(vk: u32) -> Option<usize> {
    let vk = match vk {
        VK_ESCAPE => return Some(ESCAPE_SLOT),
        // Injected input may use the generic codes; count them as the left key.
        0x10 => 0xa0,
        0x11 => 0xa2,
        0x12 => 0xa4,
        vk => vk,
    };
    MODIFIER_KEYS.iter().position(|&key| key == vk)
}

fn state_of(key: Option<bool>) -> KeyState {
    match key {
        Some(true) => KeyState::Down,
        Some(false) => KeyState::Up,
        None => KeyState::Unknown,
    }
}

impl EscapeState {
    #[cfg(test)]
    pub(super) fn key(&self, vk: u32) -> KeyState {
        slot_of(vk).map_or(KeyState::Unknown, |slot| state_of(self.keys[slot]))
    }

    /// Edges may have been missed (a boundary, possibly reported late): every
    /// key becomes unknown and the current press is no longer claimed.
    pub(super) fn forget(&mut self) {
        self.keys = [None; KEYS];
        self.claimed = false;
    }

    /// Observation is cut off (`true`) or back (`false`). Both directions
    /// forget: edges may be lost while blind, and a key pressed or released
    /// while blind is unknown until it is seen again.
    pub(super) fn set_blind(&mut self, blind: bool) {
        self.blind = blind;
        self.forget();
    }

    /// One keyboard edge seen by the hook. `alt_down` is LLKHF_ALTDOWN;
    /// `armed` says cancellation is wanted now; `veto` says a configured
    /// binding can hide its modifiers from this hook (modifier-only, such as
    /// the default Right Alt), so Escape is never claimed.
    pub(super) fn observe(
        &mut self,
        vk: u32,
        up: bool,
        alt_down: bool,
        armed: bool,
        veto: bool,
    ) -> Decision {
        let Some(slot) = slot_of(vk) else {
            return Decision::default();
        };
        let before = state_of(self.keys[slot]);
        self.keys[slot] = (!self.blind).then_some(!up);
        if slot != ESCAPE_SLOT {
            return Decision::default();
        }
        if up {
            let claimed = std::mem::take(&mut self.claimed);
            return Decision {
                notify: false,
                suppress: armed && claimed,
            };
        }
        match before {
            // A repeat of a press already decided: same decision, no new edge.
            KeyState::Down => Decision {
                notify: false,
                suppress: armed && self.claimed,
            },
            // Cannot tell a fresh press from the repeat of a held key.
            KeyState::Unknown => {
                self.claimed = false;
                Decision::default()
            }
            KeyState::Up => {
                let modifiers_up = self.keys[..ESCAPE_SLOT]
                    .iter()
                    .all(|&key| key == Some(false));
                self.claimed = armed && !veto && !self.blind && modifiers_up && !alt_down;
                Decision {
                    notify: self.claimed,
                    suppress: self.claimed,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LSHIFT: u32 = 0xa0;
    const LCTRL: u32 = 0xa2;
    const LWIN: u32 = 0x5b;
    const F9: u32 = 0x78;

    const CLAIM: Decision = Decision {
        notify: true,
        suppress: true,
    };
    const PASS: Decision = Decision {
        notify: false,
        suppress: false,
    };
    const SWALLOW_ONLY: Decision = Decision {
        notify: false,
        suppress: true,
    };

    fn key(state: &mut EscapeState, vk: u32, down: bool, armed: bool) -> Decision {
        state.observe(vk, !down, false, armed, false)
    }

    fn esc(state: &mut EscapeState, down: bool, armed: bool) -> Decision {
        key(state, VK_ESCAPE, down, armed)
    }

    /// Every tracked key seen released once (what a probe injects to start
    /// from a known state).
    fn seen_up(state: &mut EscapeState) {
        for vk in MODIFIER_KEYS.into_iter().chain([VK_ESCAPE]) {
            key(state, vk, false, false);
        }
    }

    fn known() -> EscapeState {
        let mut state = EscapeState::default();
        seen_up(&mut state);
        state
    }

    #[test]
    fn nothing_is_claimed_before_the_keys_are_seen() {
        let mut state = EscapeState::default();
        assert_eq!(esc(&mut state, true, true), PASS);
        assert_eq!(esc(&mut state, false, true), PASS);
        assert_eq!(esc(&mut state, true, true), PASS, "modifiers still unknown");
        // One unseen modifier is enough to pass through.
        let mut state = EscapeState::default();
        for vk in MODIFIER_KEYS.into_iter().filter(|&vk| vk != LWIN) {
            key(&mut state, vk, false, false);
        }
        esc(&mut state, false, true);
        assert_eq!(state.key(LWIN), KeyState::Unknown);
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        key(&mut state, LWIN, false, false);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    #[test]
    fn bare_escape_is_claimed_once_and_its_repeats_and_release_are_swallowed() {
        let mut state = known();
        assert_eq!(esc(&mut state, true, true), CLAIM);
        assert_eq!(esc(&mut state, true, true), SWALLOW_ONLY);
        assert_eq!(esc(&mut state, false, true), SWALLOW_ONLY);
        assert_eq!(esc(&mut state, true, true), CLAIM, "next fresh press");
    }

    #[test]
    fn idle_escape_is_never_claimed() {
        let mut state = known();
        assert_eq!(esc(&mut state, true, false), PASS);
        assert_eq!(esc(&mut state, false, false), PASS);
    }

    /// QA r2 ②, the six paths: Ctrl/Shift/Win+F9 push-to-talk held from
    /// before cancellation armed (normal start) and pressed while an earlier
    /// sentence kept it armed (queued start). Arming never forgets the held
    /// modifier, so Escape is a combination: passed through, nothing dropped.
    #[test]
    fn modifier_push_to_talk_held_across_arm_is_not_bare_escape() {
        for modifier in [LCTRL, LSHIFT, LWIN] {
            // Normal: modifier+F9 pressed while idle, the press arms.
            let mut state = known();
            assert_eq!(key(&mut state, modifier, true, false), PASS);
            assert_eq!(key(&mut state, F9, true, false), PASS);
            assert_eq!(esc(&mut state, true, true), PASS, "normal {modifier:#x}");
            assert_eq!(esc(&mut state, false, true), PASS);
            // Queued: A in flight keeps cancellation armed while B starts.
            let mut state = known();
            assert_eq!(key(&mut state, modifier, true, true), PASS);
            assert_eq!(key(&mut state, F9, true, true), PASS);
            assert_eq!(esc(&mut state, true, true), PASS, "queued {modifier:#x}");
            assert_eq!(esc(&mut state, false, true), PASS);
            // F9 released first, modifier still held: still a combination.
            assert_eq!(key(&mut state, F9, false, true), PASS);
            assert_eq!(esc(&mut state, true, true), PASS);
            assert_eq!(esc(&mut state, false, true), PASS);
            // Releasing the modifier makes the next fresh Escape bare again.
            assert_eq!(key(&mut state, modifier, false, true), PASS);
            assert_eq!(esc(&mut state, true, true), CLAIM);
        }
    }

    #[test]
    fn alt_down_flag_blocks_bare_escape() {
        let mut state = known();
        assert_eq!(state.observe(VK_ESCAPE, false, true, true, false), PASS);
    }

    /// D2/K2-b: a modifier-only binding (Right Alt, Ctrl+Win) can be
    /// swallowed before this hook; the veto passes Escape in every armed
    /// phase, whatever the tracked state says.
    #[test]
    fn veto_passes_escape_in_every_armed_phase_but_keeps_tracking_edges() {
        let mut state = known();
        assert_eq!(state.observe(VK_ESCAPE, false, false, true, true), PASS);
        assert_eq!(state.observe(VK_ESCAPE, true, false, true, true), PASS);
        assert_eq!(state.observe(VK_ESCAPE, false, false, true, true), PASS);
        assert_eq!(state.observe(VK_ESCAPE, true, false, true, true), PASS);
        // Without the veto the same tracked state claims again.
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// Escape held across a disarm/re-arm (A drains, C starts) never yields a
    /// fresh press; the first press after its release does.
    #[test]
    fn escape_held_across_rearm_is_not_a_fresh_press() {
        let mut state = known();
        assert_eq!(esc(&mut state, true, true), CLAIM, "discards B");
        assert_eq!(esc(&mut state, true, false), PASS, "disarmed: downstream");
        assert_eq!(
            esc(&mut state, true, true),
            SWALLOW_ONLY,
            "re-armed for C: the claimed press's repeat, no new cancel"
        );
        assert_eq!(esc(&mut state, false, true), SWALLOW_ONLY);
        assert_eq!(esc(&mut state, true, true), CLAIM, "first fresh press");
    }

    /// Released and pressed again while disarmed: that press goes downstream
    /// and is not replayed as a cancel once armed again.
    #[test]
    fn press_in_the_disarmed_gap_is_not_a_later_cancel() {
        let mut state = known();
        esc(&mut state, true, true);
        assert_eq!(esc(&mut state, false, false), PASS);
        assert_eq!(
            esc(&mut state, true, false),
            PASS,
            "gap press goes downstream"
        );
        assert_eq!(esc(&mut state, true, true), PASS, "its repeat, armed");
        assert_eq!(esc(&mut state, false, true), PASS);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// A boundary never proves a release: modifier or Escape held across it
    /// stays unknown until seen again; nothing is claimed meanwhile.
    #[test]
    fn keys_held_across_a_boundary_stay_unknown_until_seen() {
        // Shift held across lock/unlock (L1): passes until its release is seen.
        let mut state = known();
        key(&mut state, LSHIFT, true, true);
        state.set_blind(true);
        state.set_blind(false);
        assert_eq!(state.key(LSHIFT), KeyState::Unknown);
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        key(&mut state, LSHIFT, false, true);
        assert_eq!(state.key(LSHIFT), KeyState::Up);
        // The other keys were forgotten too and are still unknown.
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        seen_up(&mut state);
        assert_eq!(esc(&mut state, true, true), CLAIM);

        // Escape held across a desktop switch (L4): its repeat is not fresh.
        let mut state = known();
        assert_eq!(esc(&mut state, true, true), CLAIM);
        state.forget();
        assert_eq!(esc(&mut state, true, true), PASS);
        assert_eq!(esc(&mut state, true, true), PASS);
        assert_eq!(esc(&mut state, false, true), PASS, "claim forgotten");
        assert_eq!(state.key(VK_ESCAPE), KeyState::Up);
        seen_up(&mut state);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// L1': a modifier newly pressed while observation was cut off is
    /// unknown afterwards, even though it was known up before.
    #[test]
    fn modifier_pressed_while_blind_is_unknown_afterwards() {
        let mut state = known();
        state.set_blind(true);
        // Seen while blind: not evidence.
        key(&mut state, LCTRL, true, true);
        assert_eq!(state.key(LCTRL), KeyState::Unknown);
        state.set_blind(false);
        assert_eq!(state.key(LCTRL), KeyState::Unknown);
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        // A key-repeat of the held Ctrl is seen: now known down.
        key(&mut state, LCTRL, true, true);
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        key(&mut state, LCTRL, false, true);
        // Everything else was forgotten at the boundary too.
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        seen_up(&mut state);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// Nothing is claimed while blind, even with every key seen.
    #[test]
    fn blind_never_claims() {
        let mut state = known();
        state.set_blind(true);
        seen_up(&mut state);
        assert_eq!(esc(&mut state, true, true), PASS);
    }

    /// A lost release with no boundary (UIPI, D1=A): Escape stays passed
    /// through, never cancelled, until the release is seen.
    #[test]
    fn lost_release_without_boundary_blocks_but_never_discards() {
        let mut state = known();
        key(&mut state, LCTRL, true, true);
        for _ in 0..3 {
            assert_eq!(esc(&mut state, true, true), PASS);
            assert_eq!(esc(&mut state, false, true), PASS);
        }
        key(&mut state, LCTRL, false, true);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    #[test]
    fn generic_modifier_codes_count_as_the_left_key() {
        let mut state = known();
        key(&mut state, 0x10, true, true);
        assert_eq!(state.key(LSHIFT), KeyState::Down);
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        key(&mut state, 0x10, false, true);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    #[test]
    fn unrelated_keys_are_ignored() {
        let mut state = known();
        assert_eq!(key(&mut state, F9, true, true), PASS);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }
}
