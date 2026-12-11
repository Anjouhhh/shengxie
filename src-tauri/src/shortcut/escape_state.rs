//! Platform-independent decision for one physical Escape edge on Windows.
//!
//! Key state is three-valued. A key is only `Up` or `Down` while it is
//! *known*: from an edge this hook saw, or from a verified boundary snapshot.
//! An interruption (lock, sleep, another input desktop, an elevated
//! foreground) only proves that observation may have stopped, not that any key
//! was released, so it makes every key `Unknown`. Bare Escape is claimed only
//! when every tracked modifier and Escape itself are known to be up; anything
//! else is passed through, never cancelled and never swallowed.

#![cfg_attr(not(windows), allow(dead_code))]

pub(super) const VK_ESCAPE: u32 = 0x1b;

/// Modifier keys that make Escape a combination rather than bare Escape:
/// left/right Windows and left/right Shift/Ctrl/Alt. A snapshot reads exactly
/// these; generic VK_SHIFT/VK_CONTROL/VK_MENU are never read, because their
/// async state follows either side and no edge would ever clear them.
pub(super) const MODIFIER_KEYS: [u32; 8] = [0x5b, 0x5c, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5];

/// Number of keys a boundary snapshot reports: the modifiers, then Escape.
pub(super) const SNAPSHOT_KEYS: usize = MODIFIER_KEYS.len() + 1;

/// Virtual keys of a snapshot, in the order `resync` expects.
pub(super) fn snapshot_keys() -> [u32; SNAPSHOT_KEYS] {
    let mut keys = [VK_ESCAPE; SNAPSHOT_KEYS];
    keys[..MODIFIER_KEYS.len()].copy_from_slice(&MODIFIER_KEYS);
    keys
}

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

#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    state: Option<bool>,
    /// The last edge seen while observation was interrupted, if any.
    edge_while_interrupted: Option<bool>,
}

impl Slot {
    fn state(self) -> KeyState {
        match self.state {
            Some(true) => KeyState::Down,
            Some(false) => KeyState::Up,
            None => KeyState::Unknown,
        }
    }
}

pub(super) struct EscapeState {
    keys: [Slot; SNAPSHOT_KEYS],
    /// Set by an interruption, cleared only by a verified snapshot.
    interrupted: bool,
    /// Whether the current Escape press was claimed (its repeats and release
    /// are then swallowed too while armed).
    claimed: bool,
}

impl Default for EscapeState {
    /// Observation starts unknown: nothing has been seen yet.
    fn default() -> Self {
        Self {
            keys: [Slot::default(); SNAPSHOT_KEYS],
            interrupted: true,
            claimed: false,
        }
    }
}

const ESCAPE_SLOT: usize = SNAPSHOT_KEYS - 1;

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

impl EscapeState {
    #[cfg(test)]
    pub(super) fn key(&self, vk: u32) -> KeyState {
        slot_of(vk).map_or(KeyState::Unknown, |slot| self.keys[slot].state())
    }

    /// Whether a verified snapshot is still owed after an interruption.
    pub(super) fn needs_resync(&self) -> bool {
        self.interrupted
    }

    /// Observation stops now (lock, suspend, disconnect, another input
    /// desktop, an unobservable foreground): every key becomes unknown and
    /// releases are expected to be lost, so earlier state is not evidence.
    pub(super) fn interrupt(&mut self) {
        self.interrupted = true;
        self.claimed = false;
        for slot in &mut self.keys {
            *slot = Slot::default();
        }
    }

    /// An interruption is reported only after observation is back (a late
    /// desktop-switch event, an unlock without a seen lock). Keys become
    /// unknown, but what this hook last saw stays evidence: a snapshot that
    /// disagrees with it cannot be ordered against it and leaves the key
    /// unknown. Already interrupted: keep the evidence gathered so far.
    pub(super) fn suspect(&mut self) {
        if self.interrupted {
            return;
        }
        self.interrupted = true;
        self.claimed = false;
        for slot in &mut self.keys {
            slot.edge_while_interrupted = slot.state.take();
        }
    }

    /// Adopt one verified boundary snapshot (`true` = down), ordered like
    /// `snapshot_keys`. Only fills keys that are unknown; an edge seen during
    /// the interruption that disagrees with the snapshot leaves the key
    /// unknown, because the two cannot be ordered (the async state is updated
    /// only after the whole hook chain has run).
    pub(super) fn resync(&mut self, snapshot: [bool; SNAPSHOT_KEYS]) {
        for (slot, down) in self.keys.iter_mut().zip(snapshot) {
            if slot.state.is_none() {
                match slot.edge_while_interrupted {
                    Some(edge) if edge != down => {}
                    _ => slot.state = Some(down),
                }
            }
            slot.edge_while_interrupted = None;
        }
        self.interrupted = false;
    }

    /// One keyboard edge seen by the hook. `alt_down` is LLKHF_ALTDOWN;
    /// `armed` says cancellation is wanted now; `veto` says a configured
    /// binding can hide its modifiers from this hook, so Escape is never
    /// claimed (D2/K2: modifier-only bindings).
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
        let before = self.keys[slot].state();
        let down = !up;
        if self.interrupted {
            self.keys[slot].edge_while_interrupted = Some(down);
        } else {
            self.keys[slot].state = Some(down);
        }
        if slot != ESCAPE_SLOT {
            return Decision::default();
        }
        if up {
            let claimed = std::mem::take(&mut self.claimed);
            let suppress = armed && claimed;
            return Decision {
                notify: false,
                suppress,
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
                    .all(|slot| slot.state() == KeyState::Up);
                self.claimed = armed && !veto && !self.interrupted && modifiers_up && !alt_down;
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

    fn all_up() -> [bool; SNAPSHOT_KEYS] {
        [false; SNAPSHOT_KEYS]
    }

    fn with_down(vks: &[u32]) -> [bool; SNAPSHOT_KEYS] {
        let mut snapshot = all_up();
        for (index, vk) in snapshot_keys().iter().enumerate() {
            if vks.contains(vk) {
                snapshot[index] = true;
            }
        }
        snapshot
    }

    /// Observation started with a verified all-up snapshot.
    fn synced() -> EscapeState {
        let mut state = EscapeState::default();
        state.resync(all_up());
        state
    }

    fn key(state: &mut EscapeState, vk: u32, down: bool, armed: bool) -> Decision {
        state.observe(vk, !down, false, armed, false)
    }

    fn esc(state: &mut EscapeState, down: bool, armed: bool) -> Decision {
        key(state, VK_ESCAPE, down, armed)
    }

    #[test]
    fn nothing_is_claimed_before_the_first_verified_snapshot() {
        let mut state = EscapeState::default();
        assert_eq!(esc(&mut state, true, true), PASS);
        assert_eq!(esc(&mut state, false, true), PASS);
        assert_eq!(esc(&mut state, true, true), PASS, "modifiers still unknown");
    }

    #[test]
    fn bare_escape_is_claimed_once_and_its_repeats_and_release_are_swallowed() {
        let mut state = synced();
        assert_eq!(esc(&mut state, true, true), CLAIM);
        assert_eq!(esc(&mut state, true, true), SWALLOW_ONLY);
        assert_eq!(esc(&mut state, false, true), SWALLOW_ONLY);
        assert_eq!(esc(&mut state, true, true), CLAIM, "next fresh press");
    }

    #[test]
    fn idle_escape_is_never_claimed() {
        let mut state = synced();
        assert_eq!(esc(&mut state, true, false), PASS);
        assert_eq!(esc(&mut state, false, false), PASS);
    }

    /// QA r2 ②: Ctrl/Shift/Win+F9 push-to-talk held from before the
    /// recording armed cancellation (normal start), and pressed while an
    /// earlier sentence kept cancellation armed (queued start). Re-arming no
    /// longer forgets the held modifier, so Escape is a combination.
    #[test]
    fn modifier_push_to_talk_held_across_arm_is_not_bare_escape() {
        for modifier in [LCTRL, LSHIFT, LWIN] {
            // Normal: modifier+F9 pressed while idle, the press arms.
            let mut state = synced();
            assert_eq!(key(&mut state, modifier, true, false), PASS);
            assert_eq!(key(&mut state, F9, true, false), PASS);
            assert_eq!(esc(&mut state, true, true), PASS, "normal {modifier:#x}");
            assert_eq!(esc(&mut state, false, true), PASS);
            // Queued: A in flight keeps cancellation armed while B starts.
            let mut state = synced();
            assert_eq!(key(&mut state, modifier, true, true), PASS);
            assert_eq!(key(&mut state, F9, true, true), PASS);
            assert_eq!(esc(&mut state, true, true), PASS, "queued {modifier:#x}");
            assert_eq!(esc(&mut state, false, true), PASS);
            // Releasing the modifier makes the next fresh Escape bare again.
            assert_eq!(key(&mut state, F9, false, true), PASS);
            assert_eq!(key(&mut state, modifier, false, true), PASS);
            assert_eq!(esc(&mut state, true, true), CLAIM);
        }
    }

    #[test]
    fn alt_down_flag_blocks_bare_escape() {
        let mut state = synced();
        assert_eq!(state.observe(VK_ESCAPE, false, true, true, false), PASS);
    }

    #[test]
    fn veto_passes_escape_in_every_armed_phase_but_keeps_tracking_edges() {
        let mut state = synced();
        assert_eq!(state.observe(VK_ESCAPE, false, false, true, true), PASS);
        assert_eq!(state.observe(VK_ESCAPE, true, false, true, true), PASS);
        // A swallowed Right Alt is invisible here; the veto alone decides.
        assert_eq!(state.observe(VK_ESCAPE, false, false, true, true), PASS);
        assert_eq!(state.observe(VK_ESCAPE, true, false, true, true), PASS);
        // Without the veto the same tracked state claims again.
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// Escape held across a disarm/re-arm (A drains, C starts) never yields a
    /// fresh press; the first press after its release does.
    #[test]
    fn escape_held_across_rearm_cannot_cancel_the_next_recording() {
        let mut state = synced();
        assert_eq!(esc(&mut state, true, true), CLAIM); // discards B
        assert_eq!(esc(&mut state, true, false), PASS); // disarmed gap

        // C armed, still held: repeats of the claimed press stay swallowed,
        // as before, but never notify again.
        assert_eq!(esc(&mut state, true, true), SWALLOW_ONLY);
        assert_eq!(esc(&mut state, false, true), SWALLOW_ONLY);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    #[test]
    fn press_begun_in_disarmed_gap_cannot_become_a_cancel_by_repeating() {
        let mut state = synced();
        assert_eq!(esc(&mut state, true, false), PASS);
        assert_eq!(esc(&mut state, true, true), PASS);
        assert_eq!(esc(&mut state, false, true), PASS);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// L1 (Win+L): Shift held and Win pressed before the lock; both releases
    /// happen on the secure desktop. A valid unlock snapshot says up.
    #[test]
    fn lost_releases_resolve_from_a_verified_snapshot() {
        let mut state = synced();
        key(&mut state, LSHIFT, true, true);
        key(&mut state, LWIN, true, true);
        state.interrupt();
        assert_eq!(state.key(LSHIFT), KeyState::Unknown);
        assert_eq!(esc(&mut state, true, true), PASS, "interrupted");
        esc(&mut state, false, true);
        state.resync(all_up());
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// L1 without a verifiable snapshot: unknown keys pass Escape through;
    /// only seen releases restore claims. No promise about the first Escape.
    #[test]
    fn without_a_snapshot_unknown_keys_pass_escape() {
        let mut state = synced();
        key(&mut state, LSHIFT, true, true);
        state.interrupt();
        assert_eq!(esc(&mut state, true, true), PASS);
        assert_eq!(esc(&mut state, false, true), PASS);
        assert_eq!(esc(&mut state, true, true), PASS, "still interrupted");
    }

    /// L1': Ctrl pressed during the interruption and still held at unlock.
    #[test]
    fn modifier_pressed_during_interruption_is_down_after_snapshot() {
        let mut state = synced();
        state.interrupt();
        state.resync(with_down(&[LCTRL]));
        assert_eq!(state.key(LCTRL), KeyState::Down);
        assert_eq!(esc(&mut state, true, true), PASS);
        assert_eq!(esc(&mut state, false, true), PASS);
        key(&mut state, LCTRL, false, true);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// L4: Escape held across the boundary. The snapshot says down, so its
    /// repeats are not fresh presses; after a seen release the next one is.
    #[test]
    fn escape_held_across_boundary_is_not_a_fresh_press() {
        let mut state = synced();
        assert_eq!(esc(&mut state, true, true), CLAIM);
        state.interrupt();
        state.resync(with_down(&[VK_ESCAPE]));
        assert_eq!(esc(&mut state, true, true), PASS);
        assert_eq!(
            esc(&mut state, false, true),
            PASS,
            "claim forgotten at boundary"
        );
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    #[test]
    fn escape_held_across_boundary_without_snapshot_is_never_claimed() {
        let mut state = synced();
        esc(&mut state, true, true);
        state.interrupt();
        assert_eq!(esc(&mut state, true, true), PASS);
        state.resync(with_down(&[VK_ESCAPE]));
        assert_eq!(esc(&mut state, true, true), PASS);
    }

    /// Edges seen while interrupted never establish knowledge by themselves,
    /// and an edge that disagrees with the snapshot keeps the key unknown.
    #[test]
    fn snapshot_and_interrupted_edges_do_not_overwrite_each_other() {
        let mut state = synced();
        state.interrupt();
        key(&mut state, LSHIFT, true, true);
        assert_eq!(state.key(LSHIFT), KeyState::Unknown);
        // Shift down seen, async state not updated yet: snapshot says up.
        state.resync(all_up());
        assert_eq!(state.key(LSHIFT), KeyState::Unknown);
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        // An agreeing edge is adopted.
        state.interrupt();
        key(&mut state, LSHIFT, false, true);
        state.resync(all_up());
        assert_eq!(state.key(LSHIFT), KeyState::Up);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// Edges after the snapshot always win over it.
    #[test]
    fn edges_after_snapshot_override_it() {
        let mut state = synced();
        state.interrupt();
        state.resync(with_down(&[LSHIFT]));
        key(&mut state, LSHIFT, false, true);
        assert_eq!(state.key(LSHIFT), KeyState::Up);
        key(&mut state, LCTRL, true, true);
        assert_eq!(state.key(LCTRL), KeyState::Down);
        assert_eq!(esc(&mut state, true, true), PASS);
    }

    /// A lost release with no boundary (UIPI, D1=A): Escape stays passed
    /// through, never cancelled, until the release is seen or a boundary
    /// snapshot resolves it.
    #[test]
    fn lost_release_without_boundary_blocks_but_never_discards() {
        let mut state = synced();
        key(&mut state, LCTRL, true, true);
        for _ in 0..3 {
            assert_eq!(esc(&mut state, true, true), PASS);
            assert_eq!(esc(&mut state, false, true), PASS);
        }
        state.interrupt();
        state.resync(all_up());
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// Windows CI 7fe1337: a generic VK_SHIFT slot filled from the snapshot
    /// could never be cleared by the side-specific edges the hook receives.
    #[test]
    fn snapshot_does_not_create_slots_no_edge_can_clear() {
        assert!(!snapshot_keys().contains(&0x10));
        let mut state = synced();
        state.interrupt();
        state.resync(with_down(&[LSHIFT]));
        key(&mut state, LSHIFT, false, true);
        assert_eq!(esc(&mut state, true, true), CLAIM);
        // A generic injected Shift is the left Shift.
        esc(&mut state, false, true);
        key(&mut state, 0x10, true, true);
        assert_eq!(state.key(LSHIFT), KeyState::Down);
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        key(&mut state, 0x10, false, true);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// agy 7fe1337 #3: a late return report must not turn the last seen
    /// edge into a blind snapshot (async state lags the hook chain).
    #[test]
    fn late_return_report_keeps_seen_edges_as_evidence() {
        let mut state = synced();
        key(&mut state, LSHIFT, true, true);
        state.suspect();
        state.resync(all_up()); // stale: Shift's down not yet in async state
        assert_eq!(state.key(LSHIFT), KeyState::Unknown);
        assert_eq!(esc(&mut state, true, true), PASS);
        esc(&mut state, false, true);
        key(&mut state, LSHIFT, false, true);
        assert_eq!(esc(&mut state, true, true), CLAIM);
        // Agreeing evidence resolves normally.
        esc(&mut state, false, true);
        state.suspect();
        state.resync(all_up());
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }

    /// Evidence gathered during an interruption survives a later report.
    #[test]
    fn suspect_while_interrupted_keeps_evidence() {
        let mut state = synced();
        state.interrupt();
        key(&mut state, LSHIFT, true, true);
        state.suspect();
        state.resync(all_up());
        assert_eq!(state.key(LSHIFT), KeyState::Unknown);
    }

    #[test]
    fn unrelated_keys_are_ignored() {
        let mut state = synced();
        assert_eq!(key(&mut state, F9, true, true), PASS);
        assert_eq!(esc(&mut state, true, true), CLAIM);
    }
}
