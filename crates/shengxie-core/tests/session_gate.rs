//! `session_gate`: table-driven tests for the commit gate (plan T2, R4-6,
//! R4-19, R4-27, R4-28, R4-44, R4-52). Pure logic; time is injected.

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use shengxie_core::hotkey_guard::{
    CancelStage, Commit, Interrupt, Phase, ReleaseSource, SessionGate, SessionId, COMMIT_GRACE,
    MAX_HOLD,
};

const S41: SessionId = SessionId(41);
const S42: SessionId = SessionId(42);

struct Clock(Instant);
impl Clock {
    fn new() -> Self {
        Clock(Instant::now())
    }
    fn at(&self, ms: u64) -> Instant {
        self.0 + Duration::from_millis(ms)
    }
}

fn ok() -> bool {
    true
}
fn not_ok() -> bool {
    false
}

fn is_proceed(c: &Commit) -> bool {
    matches!(c, Commit::Proceed)
}

/// `Cancelled` with the given reason; returns whether it carried a ticket.
fn cancelled_with(c: Commit, why: Interrupt) -> Option<shengxie_core::hotkey_guard::CancelTicket> {
    match c {
        Commit::Cancelled { why: w, ticket } => {
            assert_eq!(w, why, "cancel reason");
            ticket
        }
        other => panic!("expected Cancelled({why:?}), got {other:?}"),
    }
}

/// Run the real-cancel handoff for a ticket: claim on "main thread", then
/// the coordinator's `complete_cancel`.
fn run_cancel(gate: &SessionGate, ticket: shengxie_core::hotkey_guard::CancelTicket) {
    let id = gate
        .claim_cancel(ticket)
        .expect("ticket claims its own generation");
    gate.complete_cancel(id);
}

/// A full normal dictation for `id` starting at `start_ms`.
fn dictate(gate: &SessionGate, clock: &Clock, id: SessionId, start_ms: u64) {
    assert!(gate.begin(id, clock.at(start_ms)), "begin {id:?}");
    assert!(gate
        .released(id, ReleaseSource::Hook, clock.at(start_ms + 300))
        .is_none());
    assert!(is_proceed(&gate.try_commit(
        id,
        clock.at(start_ms + 600),
        ok
    )));
    gate.finish(id);
}

// ───────────── lock / release ordering ─────────────

#[test]
fn lock_then_release_cancels() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = g
        .interrupt_session(S41, Interrupt::SessionLock)
        .expect("first interrupt");
    // handy-keys' synthesized release arrives after the lock.
    assert!(g
        .released(S41, ReleaseSource::Synthesized, c.at(20))
        .is_none());
    assert!(cancelled_with(g.try_commit(S41, c.at(500), ok), Interrupt::SessionLock).is_none());
    run_cancel(&g, ticket);
    assert!(g.can_begin());
}

#[test]
fn hook_release_then_lock_within_grace_cancels() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    assert!(g.released(S41, ReleaseSource::Hook, c.at(1000)).is_none());
    // Checked 10 ms after the release: still inside the grace window.
    assert!(
        matches!(g.try_commit(S41, c.at(1010), ok), Commit::Wait(d) if d == COMMIT_GRACE - Duration::from_millis(10))
    );
    // Lock arrives 30 ms after the trusted release.
    let ticket = g
        .interrupt_session(S41, Interrupt::SessionLock)
        .expect("ticket");
    assert!(cancelled_with(g.try_commit(S41, c.at(1160), ok), Interrupt::SessionLock).is_none());
    run_cancel(&g, ticket);
}

#[test]
fn hook_release_then_lock_before_check_cancels() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(1000));
    // Lock 400 ms after release, transcription still running.
    let ticket = g
        .interrupt_session(S41, Interrupt::SessionLock)
        .expect("ticket");
    assert!(cancelled_with(g.try_commit(S41, c.at(3000), ok), Interrupt::SessionLock).is_none());
    run_cancel(&g, ticket);
}

#[test]
fn synthesized_release_cancels() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = g
        .released(S41, ReleaseSource::Synthesized, c.at(800))
        .expect("untrusted release cancels");
    assert_eq!(ticket.session(), S41);
    assert!(cancelled_with(
        g.try_commit(S41, c.at(1500), ok),
        Interrupt::UntrustedRelease
    )
    .is_none());
    run_cancel(&g, ticket);
}

#[test]
fn unknown_release_cancels() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = g
        .released(S41, ReleaseSource::Unknown, c.at(800))
        .expect("ticket");
    assert!(cancelled_with(
        g.try_commit(S41, c.at(1500), ok),
        Interrupt::UntrustedRelease
    )
    .is_none());
    run_cancel(&g, ticket);
}

#[test]
fn lost_notification_unlocked_before_check_cancels() {
    // No lock notification at all; by the check the user has unlocked, so the
    // desktop looks fine. The release was synthesized → still cancelled.
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = g
        .released(S41, ReleaseSource::Synthesized, c.at(500))
        .expect("ticket");
    assert!(cancelled_with(
        g.try_commit(S41, c.at(60_000), ok),
        Interrupt::UntrustedRelease
    )
    .is_none());
    run_cancel(&g, ticket);
}

#[test]
fn desktop_not_default_cancels_without_event() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(500));
    let ticket = cancelled_with(
        g.try_commit(S41, c.at(1000), not_ok),
        Interrupt::SecureDesktop,
    )
    .expect("the commit call itself made the transition");
    run_cancel(&g, ticket);
}

#[test]
fn desktop_query_failure_cancels() {
    // OpenInputDesktop failing is reported as desktop_ok() == false.
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(500));
    let open_input_desktop_failed = || false;
    let ticket = cancelled_with(
        g.try_commit(S41, c.at(1000), open_input_desktop_failed),
        Interrupt::SecureDesktop,
    )
    .expect("ticket");
    run_cancel(&g, ticket);
}

#[test]
fn repeated_interrupts_idempotent() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let first = g.interrupt_session(S41, Interrupt::SessionLock);
    assert!(first.is_some());
    for why in [
        Interrupt::SessionLock,
        Interrupt::Suspend,
        Interrupt::UserCancel,
        Interrupt::MaxHold,
    ] {
        assert!(
            g.interrupt_session(S41, why).is_none(),
            "{why:?} after cancel"
        );
    }
    assert!(g
        .released(S41, ReleaseSource::Synthesized, c.at(10))
        .is_none());
    // The first reason sticks.
    assert_eq!(
        g.snapshot(),
        Some((
            S41,
            Phase::Cancelled {
                why: Interrupt::SessionLock,
                stage: CancelStage::Pending
            }
        ))
    );
    run_cancel(&g, first.unwrap());
}

#[test]
fn unlock_or_resume_during_session_cancels() {
    for why in [
        Interrupt::SessionUnlock,
        Interrupt::SessionConnect,
        Interrupt::Resume,
        Interrupt::Suspend,
        Interrupt::ForegroundElevated,
    ] {
        let (g, c) = (SessionGate::new(), Clock::new());
        assert!(g.begin(S41, c.at(0)));
        let ticket = g.interrupt_session(S41, why).expect("ticket");
        g.released(S41, ReleaseSource::Hook, c.at(500));
        assert!(cancelled_with(g.try_commit(S41, c.at(1000), ok), why).is_none());
        run_cancel(&g, ticket);
    }
}

// ───────────── commit uniqueness ─────────────

#[test]
fn normal_hold_release_commits_once() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(250));
    assert!(is_proceed(&g.try_commit(S41, c.at(600), ok)));
    assert!(g.is_committed(S41));
    // `is_committed` is a query, not a pass: no second Proceed.
    assert_eq!(g.try_commit(S41, c.at(700), ok), Commit::Stale);
    g.finish(S41);
    assert!(g.is_committed(S41));
    assert_eq!(g.try_commit(S41, c.at(800), ok), Commit::Stale);
    let committed = g
        .events()
        .iter()
        .filter(|e| matches!(e, shengxie_core::hotkey_guard::GateEvent::Committed(_)))
        .count();
    assert_eq!(committed, 1);
}

#[test]
fn second_commit_same_session_rejected() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(300));
    assert!(is_proceed(&g.try_commit(S41, c.at(600), ok)));
    assert_eq!(g.try_commit(S41, c.at(601), ok), Commit::Stale);
    assert_eq!(g.try_commit(S41, c.at(601), not_ok), Commit::Stale);
}

#[test]
fn wait_is_not_a_commit() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(300));
    assert!(matches!(g.try_commit(S41, c.at(310), ok), Commit::Wait(_)));
    assert!(!g.is_committed(S41));
    assert!(is_proceed(&g.try_commit(S41, c.at(450), ok)));
}

#[test]
fn interrupt_after_commit_not_cancelled() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(300));
    assert!(is_proceed(&g.try_commit(S41, c.at(600), ok)));
    assert!(g.interrupt_session(S41, Interrupt::SessionLock).is_none());
    assert_eq!(g.snapshot(), Some((S41, Phase::Committed)));
    g.finish(S41);
    assert!(g.begin(S42, c.at(5000)));
}

#[test]
fn interrupt_after_finish_ignored() {
    let (g, c) = (SessionGate::new(), Clock::new());
    dictate(&g, &c, S41, 0);
    assert!(g.interrupt_session(S41, Interrupt::SessionLock).is_none());
    assert!(g
        .released(S41, ReleaseSource::Synthesized, c.at(2000))
        .is_none());
    assert!(g.can_begin());
}

#[test]
fn stale_release_from_old_session_ignored() {
    let (g, c) = (SessionGate::new(), Clock::new());
    dictate(&g, &c, S41, 0);
    assert!(g.begin(S42, c.at(2000)));
    // 41's late releases must not touch 42.
    assert!(g
        .released(S41, ReleaseSource::Synthesized, c.at(2100))
        .is_none());
    assert!(g.released(S41, ReleaseSource::Hook, c.at(2100)).is_none());
    // 42 has no trusted release yet: it must still be Active, untouched.
    assert!(matches!(
        g.snapshot(),
        Some((id, Phase::Active { trusted_release: None, .. })) if id == S42
    ));
    assert_eq!(g.try_commit(S41, c.at(2200), ok), Commit::Stale);
    g.released(S42, ReleaseSource::Hook, c.at(2400));
    assert!(is_proceed(&g.try_commit(S42, c.at(2600), ok)));
}

#[test]
fn commit_without_trusted_release_cancels_once() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = cancelled_with(
        g.try_commit(S41, c.at(500), ok),
        Interrupt::UntrustedRelease,
    )
    .expect("first transition gets the ticket");
    // Repeated commit attempts and interrupts get no ticket.
    assert!(cancelled_with(
        g.try_commit(S41, c.at(600), ok),
        Interrupt::UntrustedRelease
    )
    .is_none());
    assert!(g.interrupt_session(S41, Interrupt::SessionLock).is_none());
    run_cancel(&g, ticket);
}

// ───────────── MAX_HOLD ─────────────

#[test]
fn max_hold_cancels_not_commits() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    // The caller's 120 s timer fires; no key-up ever came.
    let ticket = g
        .interrupt_session(S41, Interrupt::MaxHold)
        .expect("ticket");
    assert!(cancelled_with(
        g.try_commit(S41, c.at(MAX_HOLD.as_millis() as u64 + 10), ok),
        Interrupt::MaxHold
    )
    .is_none());
    run_cancel(&g, ticket);
}

#[test]
fn lost_keyup_then_new_session_works() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = g
        .interrupt_session(S41, Interrupt::MaxHold)
        .expect("ticket");
    // Next press is refused until the cancel is fully applied.
    assert!(!g.begin(S42, c.at(121_000)));
    run_cancel(&g, ticket);
    dictate(&g, &c, S42, 122_000);
    assert!(g.is_committed(S42));
}

#[test]
fn max_hold_timer_revoked_on_trusted_release() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(5_000));
    // Transcription is slow: the timer fires 120 s after begin anyway.
    assert!(g.interrupt_session(S41, Interrupt::MaxHold).is_none());
    assert!(is_proceed(&g.try_commit(S41, c.at(125_000), ok)));
}

#[test]
fn old_max_hold_timer_ignored() {
    let (g, c) = (SessionGate::new(), Clock::new());
    dictate(&g, &c, S41, 0);
    assert!(g.begin(S42, c.at(100_000)));
    // 41's timer (never revoked by the caller) fires while 42 records.
    assert!(g.interrupt_session(S41, Interrupt::MaxHold).is_none());
    assert!(matches!(g.snapshot(), Some((id, Phase::Active { .. })) if id == S42));
    g.released(S42, ReleaseSource::Hook, c.at(101_000));
    assert!(is_proceed(&g.try_commit(S42, c.at(101_500), ok)));
}

// ───────────── generation handoff ─────────────

#[test]
fn cancel_then_next_session_proceeds() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = g
        .interrupt_session(S41, Interrupt::UserCancel)
        .expect("ticket");
    run_cancel(&g, ticket);
    dictate(&g, &c, S42, 1000);
}

#[test]
fn begin_refused_until_cancel_completes() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = g
        .interrupt_session(S41, Interrupt::SessionLock)
        .expect("ticket");
    assert!(!g.begin(S42, c.at(10)), "pending");
    let id = g.claim_cancel(ticket).unwrap();
    assert!(!g.begin(S42, c.at(20)), "running");
    // A normal finish (e.g. FinishGuard) must not release a cancelled one.
    g.finish(id);
    assert!(
        !g.begin(S42, c.at(30)),
        "finish does not replace complete_cancel"
    );
    g.complete_cancel(id);
    assert!(g.begin(S42, c.at(40)));
}

#[test]
fn begin_refused_while_committed_until_finish() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(300));
    assert!(is_proceed(&g.try_commit(S41, c.at(600), ok)));
    // Paste thread still running: a new recording must wait.
    assert!(!g.begin(S42, c.at(700)));
    g.finish(S41);
    assert!(g.begin(S42, c.at(800)));
}

#[test]
fn begin_refuses_old_or_same_id() {
    let (g, c) = (SessionGate::new(), Clock::new());
    dictate(&g, &c, S42, 0);
    assert!(!g.begin(S42, c.at(1000)));
    assert!(!g.begin(S41, c.at(1000)));
    assert!(g.begin(SessionId(43), c.at(1000)));
}

#[test]
fn claim_cancel_only_once_and_only_for_own_generation() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert!(g.begin(S41, c.at(0)));
    let ticket = g
        .interrupt_session(S41, Interrupt::SessionLock)
        .expect("ticket");
    let id = g.claim_cancel(ticket).expect("claimed");
    assert_eq!(id, S41);
    // complete_cancel for the wrong generation does nothing.
    g.complete_cancel(S42);
    assert!(!g.can_begin());
    g.complete_cancel(S41);
    assert!(g.can_begin());
}

#[test]
fn live_session_is_published_without_the_lock() {
    let (g, c) = (SessionGate::new(), Clock::new());
    assert_eq!(g.live_session(), None);
    assert!(g.begin(S41, c.at(0)));
    assert_eq!(g.live_session(), Some(S41));
    let t = g.interrupt_session(S41, Interrupt::SessionLock).unwrap();
    // Still live until the cancel completes: events keep binding to 41.
    assert_eq!(g.live_session(), Some(S41));
    run_cancel(&g, t);
    assert_eq!(g.live_session(), None);
    dictate(&g, &c, S42, 1000);
    assert_eq!(g.live_session(), None);
}

// ───────────── concurrency ─────────────

#[test]
fn interrupt_vs_commit_serialized() {
    let c = Clock::new();
    for round in 0..10_000u64 {
        let g = Arc::new(SessionGate::new());
        let id = SessionId(round);
        assert!(g.begin(id, c.at(0)));
        g.released(id, ReleaseSource::Hook, c.at(0));
        let start = Arc::new(Barrier::new(2));

        let (g1, b1) = (Arc::clone(&g), Arc::clone(&start));
        let interrupter = thread::spawn(move || {
            b1.wait();
            g1.interrupt_session(id, Interrupt::SessionLock)
        });
        let (g2, b2) = (Arc::clone(&g), Arc::clone(&start));
        let now = c.at(1000);
        let committer = thread::spawn(move || {
            b2.wait();
            g2.try_commit(id, now, || true)
        });
        let ticket = interrupter.join().unwrap();
        let commit = committer.join().unwrap();

        match (ticket, commit) {
            (None, Commit::Proceed) => {
                assert_eq!(g.snapshot(), Some((id, Phase::Committed)), "round {round}");
            }
            (Some(t), Commit::Cancelled { ticket: None, why }) => {
                assert_eq!(why, Interrupt::SessionLock);
                assert!(!g.is_committed(id));
                run_cancel(&g, t);
            }
            (t, c) => panic!("round {round}: both or neither won: {t:?} / {c:?}"),
        }
    }
}

#[test]
fn interrupt_during_desktop_query_serialized() {
    // Hang the desktop query on a barrier; meanwhile another thread sends an
    // interrupt. It must wait for the commit lock.
    for desktop_ok in [true, false] {
        let c = Clock::new();
        let g = Arc::new(SessionGate::new());
        assert!(g.begin(S41, c.at(0)));
        g.released(S41, ReleaseSource::Hook, c.at(0));

        let in_query = Arc::new(Barrier::new(2));
        let release_query = Arc::new(Barrier::new(2));

        let (gc, iq, rq) = (
            Arc::clone(&g),
            Arc::clone(&in_query),
            Arc::clone(&release_query),
        );
        let now = c.at(1000);
        let committer = thread::spawn(move || {
            gc.try_commit(S41, now, move || {
                iq.wait();
                rq.wait();
                desktop_ok
            })
        });

        in_query.wait(); // committer holds the lock, inside the query
        let gi = Arc::clone(&g);
        let interrupter = thread::spawn(move || gi.interrupt_session(S41, Interrupt::SessionLock));
        // Give the interrupter a moment to block on the lock.
        thread::sleep(Duration::from_millis(20));
        assert!(
            !interrupter.is_finished(),
            "interrupt must wait for the commit lock"
        );
        release_query.wait();

        let commit = committer.join().unwrap();
        let late = interrupter.join().unwrap();
        assert!(late.is_none(), "late interrupt gets no ticket");
        if desktop_ok {
            assert!(is_proceed(&commit));
            assert_eq!(g.snapshot(), Some((S41, Phase::Committed)));
        } else {
            let t =
                cancelled_with(commit, Interrupt::SecureDesktop).expect("commit owns the ticket");
            run_cancel(&g, t);
        }
        // Either way, no second Proceed for 41.
        assert!(!is_proceed(&g.try_commit(S41, c.at(2000), ok)));
    }
}

#[test]
fn live_session_does_not_wait_for_commit_lock() {
    let c = Clock::new();
    let g = Arc::new(SessionGate::new());
    assert!(g.begin(S41, c.at(0)));
    g.released(S41, ReleaseSource::Hook, c.at(0));
    let in_query = Arc::new(Barrier::new(2));
    let release_query = Arc::new(Barrier::new(2));
    let (gc, iq, rq) = (
        Arc::clone(&g),
        Arc::clone(&in_query),
        Arc::clone(&release_query),
    );
    let now = c.at(1000);
    let committer = thread::spawn(move || {
        gc.try_commit(S41, now, move || {
            iq.wait();
            rq.wait();
            true
        })
    });
    in_query.wait();
    // Lock is held; the event thread can still read the generation.
    assert_eq!(g.live_session(), Some(S41));
    release_query.wait();
    assert!(is_proceed(&committer.join().unwrap()));
}

#[test]
fn pending_cancel_cannot_skip_claim() {
    let (gate, clock) = (SessionGate::new(), Clock::new());
    assert!(gate.begin(S41, clock.at(0)));
    let ticket = gate.interrupt_session(S41, Interrupt::UserCancel).unwrap();
    gate.complete_cancel(S41);
    gate.finish(S41);
    assert!(!gate.begin(S42, clock.at(1)));
    assert_eq!(gate.live_session(), Some(S41));
    run_cancel(&gate, ticket);
    assert!(gate.begin(S42, clock.at(2)));
}

#[test]
fn published_generation_reserves_only_the_overflow_value() {
    let (gate, clock) = (SessionGate::new(), Clock::new());
    let first = SessionId(0);
    assert!(gate.begin(first, clock.at(0)));
    assert_eq!(gate.live_session(), Some(first));
    gate.finish(first);
    assert_eq!(gate.live_session(), None);
    assert!(!gate.begin(SessionId(u64::MAX), clock.at(1)));
    let last = SessionId(u64::MAX - 1);
    assert!(gate.begin(last, clock.at(2)));
    assert_eq!(gate.live_session(), Some(last));
}
