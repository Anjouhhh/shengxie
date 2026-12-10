//! Session generations and the single commit point for push-to-talk.
//!
//! Pure logic: time is passed in by the caller, the desktop check is a
//! closure, and nothing here touches the OS. One `Mutex` guards the whole
//! state so an interrupt and a commit for the same generation are linearised:
//! exactly one of "cancelled" or "committed" wins.
//!
//! Lifecycle of one generation (`SessionId` = upstream `RECORDING_SESSION`):
//!
//! ```text
//! begin ─▶ Active ─┬─ try_commit = Proceed ─▶ Committed ─ finish ─▶ Finished
//!                  ├─ finish (no commit) ─────────────────────────▶ Finished
//!                  └─ first interrupt ─▶ Cancelled(Pending)
//!                         └─ claim_cancel ─▶ Cancelled(Running)
//!                               └─ complete_cancel ─▶ Finished
//! ```
//!
//! A new generation may only `begin` when there is none or the previous one
//! is `Finished`. Only the first `Active → Cancelled(Pending)` transition
//! hands out a [`CancelTicket`]; only that ticket may drive the real cancel.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A trusted key-up must be this old before the generation can commit, so a
/// lock notification racing the release still wins.
pub const COMMIT_GRACE: Duration = Duration::from_millis(150);
/// Holding the key longer than this cancels the generation.
pub const MAX_HOLD: Duration = Duration::from_secs(120);

/// How many recent gate events are kept for diagnostics.
const EVENT_LOG_CAP: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct SessionId(pub u64);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReleaseSource {
    /// A key-up the low-level hook actually received (physical, or a
    /// `SendInput`-injected `VK_RMENU` in controlled measurements only).
    Hook,
    /// A release handy-keys synthesised itself (lock, reset, …).
    Synthesized,
    /// Source cannot be told apart.
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Interrupt {
    SessionLock,
    SessionUnlock,
    SessionConnect,
    Suspend,
    Resume,
    SecureDesktop,
    ForegroundElevated,
    MaxHold,
    UntrustedRelease,
    UserCancel,
}

/// The one-time right to run the real cancel for one generation. Private
/// constructor; neither `Clone` nor `Copy`.
#[must_use = "a cancel ticket must be claimed on the main thread"]
#[derive(Debug, PartialEq, Eq)]
pub struct CancelTicket {
    id: SessionId,
}

impl CancelTicket {
    pub fn session(&self) -> SessionId {
        self.id
    }
}

#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub enum Commit {
    /// Committed now. Valid for this one call only.
    Proceed,
    /// Trusted release is younger than `COMMIT_GRACE`; retry after this.
    Wait(Duration),
    /// Not committed. `ticket` is `Some` only if this call made the
    /// `Active → Cancelled(Pending)` transition.
    Cancelled {
        why: Interrupt,
        ticket: Option<CancelTicket>,
    },
    /// Not the current generation, or it already committed or finished.
    Stale,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CancelStage {
    /// Ticket handed out, not yet claimed by the main thread.
    Pending,
    /// Main thread is running the real cancel.
    Running,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Active {
        /// When the trusted (hook) key-up arrived.
        trusted_release: Option<Instant>,
        /// `MAX_HOLD` can still fire (revoked by a trusted release).
        max_hold_armed: bool,
    },
    Cancelled {
        why: Interrupt,
        stage: CancelStage,
    },
    Committed,
    Finished {
        committed: bool,
        cancelled: bool,
    },
}

/// What happened to one gate call, for logs and tests.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GateEvent {
    Began(SessionId),
    BeginRefused(SessionId),
    Interrupted(SessionId, Interrupt),
    InterruptIgnored(SessionId, Interrupt),
    TrustedRelease(SessionId),
    Committed(SessionId),
    CommitRefused(SessionId),
    CancelClaimed(SessionId),
    CancelCompleted(SessionId),
    Finished(SessionId),
}

#[derive(Debug, Default)]
struct State {
    current: Option<(SessionId, Phase)>,
    events: Vec<GateEvent>,
}

impl State {
    fn log(&mut self, e: GateEvent) {
        if self.events.len() == EVENT_LOG_CAP {
            self.events.remove(0);
        }
        self.events.push(e);
    }

    fn phase_of(&self, id: SessionId) -> Option<Phase> {
        match self.current {
            Some((cur, phase)) if cur == id => Some(phase),
            _ => None,
        }
    }

    fn set(&mut self, id: SessionId, phase: Phase) {
        self.current = Some((id, phase));
    }

    /// The single `Active → Cancelled(Pending)` transition.
    fn cancel_if_active(&mut self, id: SessionId, why: Interrupt) -> Option<CancelTicket> {
        match self.phase_of(id) {
            Some(Phase::Active { max_hold_armed, .. }) => {
                if why == Interrupt::MaxHold && !max_hold_armed {
                    self.log(GateEvent::InterruptIgnored(id, why));
                    return None;
                }
                self.set(
                    id,
                    Phase::Cancelled {
                        why,
                        stage: CancelStage::Pending,
                    },
                );
                self.log(GateEvent::Interrupted(id, why));
                Some(CancelTicket { id })
            }
            _ => {
                self.log(GateEvent::InterruptIgnored(id, why));
                None
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct SessionGate {
    state: Mutex<State>,
    /// Lock-free copy of the live generation (`id + 1`; 0 = none), so the
    /// system-event thread can bind an event without waiting on the commit
    /// lock (which may be held across the desktop query).
    published: AtomicU64,
}

impl SessionGate {
    pub fn new() -> Self {
        Self::default()
    }

    fn publish(&self, s: &State) {
        let v = match s.current {
            Some((id, phase)) if !matches!(phase, Phase::Finished { .. }) => id.0 + 1,
            _ => 0,
        };
        self.published.store(v, Ordering::SeqCst);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding the lock must not open the gate: keep the
        // state as it was and carry on.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Open generation `id`. Only when there is none or the previous one is
    /// `Finished`, and `id` is newer than it. On `false` the caller must not
    /// start capture or the `MAX_HOLD` timer.
    pub fn begin(&self, id: SessionId, _now: Instant) -> bool {
        let mut s = self.lock();
        let allowed = id.0 != u64::MAX
            && match s.current {
                None => true,
                Some((prev, Phase::Finished { .. })) => id > prev,
                Some(_) => false,
            };
        if allowed {
            s.set(
                id,
                Phase::Active {
                    trusted_release: None,
                    max_hold_armed: true,
                },
            );
            s.log(GateEvent::Began(id));
            self.publish(&s);
        } else {
            s.log(GateEvent::BeginRefused(id));
        }
        allowed
    }

    /// An interrupt for generation `id` (bound when the event was queued).
    /// Only the first one for an `Active` generation returns a ticket.
    pub fn interrupt_session(&self, id: SessionId, why: Interrupt) -> Option<CancelTicket> {
        self.lock().cancel_if_active(id, why)
    }

    /// Key-up for generation `id`. A hook release is recorded as trusted and
    /// revokes `MAX_HOLD`; any other source cancels.
    pub fn released(
        &self,
        id: SessionId,
        src: ReleaseSource,
        now: Instant,
    ) -> Option<CancelTicket> {
        let mut s = self.lock();
        match src {
            ReleaseSource::Hook => {
                if let Some(Phase::Active {
                    trusted_release, ..
                }) = s.phase_of(id)
                {
                    s.set(
                        id,
                        Phase::Active {
                            trusted_release: trusted_release.or(Some(now)),
                            max_hold_armed: false,
                        },
                    );
                    s.log(GateEvent::TrustedRelease(id));
                }
                None
            }
            ReleaseSource::Synthesized | ReleaseSource::Unknown => {
                s.cancel_if_active(id, Interrupt::UntrustedRelease)
            }
        }
    }

    /// The only commit point. Called before the first irreversible step
    /// (writing history). The desktop query runs inside the lock.
    pub fn try_commit(
        &self,
        id: SessionId,
        now: Instant,
        query_desktop_ok: impl FnOnce() -> bool,
    ) -> Commit {
        let mut s = self.lock();
        let phase = match s.phase_of(id) {
            None => {
                s.log(GateEvent::CommitRefused(id));
                return Commit::Stale;
            }
            Some(p) => p,
        };
        match phase {
            Phase::Cancelled { why, .. } => {
                s.log(GateEvent::CommitRefused(id));
                Commit::Cancelled { why, ticket: None }
            }
            Phase::Committed | Phase::Finished { .. } => {
                s.log(GateEvent::CommitRefused(id));
                Commit::Stale
            }
            Phase::Active {
                trusted_release, ..
            } => {
                let Some(released_at) = trusted_release else {
                    let ticket = s.cancel_if_active(id, Interrupt::UntrustedRelease);
                    return Commit::Cancelled {
                        why: Interrupt::UntrustedRelease,
                        ticket,
                    };
                };
                if !query_desktop_ok() {
                    let ticket = s.cancel_if_active(id, Interrupt::SecureDesktop);
                    return Commit::Cancelled {
                        why: Interrupt::SecureDesktop,
                        ticket,
                    };
                }
                let age = now.saturating_duration_since(released_at);
                if age < COMMIT_GRACE {
                    return Commit::Wait(COMMIT_GRACE - age);
                }
                s.set(id, Phase::Committed);
                s.log(GateEvent::Committed(id));
                Commit::Proceed
            }
        }
    }

    /// Main thread: `Cancelled(Pending) → Cancelled(Running)` for the ticket's
    /// own generation. `None` means the ticket is moot (log only).
    pub fn claim_cancel(&self, ticket: CancelTicket) -> Option<SessionId> {
        let mut s = self.lock();
        let id = ticket.id;
        match s.phase_of(id) {
            Some(Phase::Cancelled {
                why,
                stage: CancelStage::Pending,
            }) => {
                s.set(
                    id,
                    Phase::Cancelled {
                        why,
                        stage: CancelStage::Running,
                    },
                );
                s.log(GateEvent::CancelClaimed(id));
                Some(id)
            }
            _ => None,
        }
    }

    /// Coordinator: the cancel was applied, the old generation's state is
    /// cleared and its pipeline has wound down. `Running → Finished`.
    pub fn complete_cancel(&self, id: SessionId) {
        let mut s = self.lock();
        if let Some(Phase::Cancelled {
            stage: CancelStage::Running,
            ..
        }) = s.phase_of(id)
        {
            s.set(
                id,
                Phase::Finished {
                    committed: false,
                    cancelled: true,
                },
            );
            s.log(GateEvent::CancelCompleted(id));
            self.publish(&s);
        }
    }

    pub fn is_committed(&self, id: SessionId) -> bool {
        matches!(
            self.lock().phase_of(id),
            Some(Phase::Committed)
                | Some(Phase::Finished {
                    committed: true,
                    ..
                })
        )
    }

    /// Normal or non-committed, non-cancel wind-down (paste thread ended,
    /// blank transcript, error). Does nothing for a cancelled generation:
    /// that one only ends through `complete_cancel`.
    pub fn finish(&self, id: SessionId) {
        let mut s = self.lock();
        let committed = match s.phase_of(id) {
            Some(Phase::Active { .. }) => false,
            Some(Phase::Committed) => true,
            _ => return,
        };
        s.set(
            id,
            Phase::Finished {
                committed,
                cancelled: false,
            },
        );
        s.log(GateEvent::Finished(id));
        self.publish(&s);
    }

    /// The current generation and its phase (diagnostics, tests).
    pub fn snapshot(&self) -> Option<(SessionId, Phase)> {
        self.lock().current
    }

    /// The generation an event arriving now belongs to, if one is live (not
    /// finished). Lock-free: producers on the system-event thread bind an
    /// event with this when queuing it and never wait for the commit lock.
    pub fn live_session(&self) -> Option<SessionId> {
        match self.published.load(Ordering::SeqCst) {
            0 => None,
            v => Some(SessionId(v.wrapping_sub(1))),
        }
    }

    /// Whether a new generation could begin right now.
    pub fn can_begin(&self) -> bool {
        matches!(
            self.lock().current,
            None | Some((_, Phase::Finished { .. }))
        )
    }

    pub fn events(&self) -> Vec<GateEvent> {
        self.lock().events.clone()
    }
}
