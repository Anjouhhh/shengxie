# E1 — Windows hotkey release provenance

Baseline: Shengxie `b7cd0d539b4e3783a4c013dae177dbb748764aca`, `handy-keys` 0.3.5 as pinned in `src-tauri/Cargo.lock`. Evidence combines source inspection, a Linux-to-Windows compile check, and a hosted Windows injection measurement. No microphone capture or physical-machine run was performed.
Hosted run [48121902099](https://github.com/Anjouhhh/shengxie/actions/runs/48121902099), source `4abb508`, checkout `47b284f`: `windows-latest` (`win25-vs2026`), both `SendInput` calls returned `1`; manager read `Pressed` and then `Released`; `probe_exit=0`. The artifact `e1-a-hosted` contains original output. A subsequent run [48122322508](https://github.com/Anjouhhh/shengxie/actions/runs/48122322508) (`a39c5d3`) accepted both injections but read no manager events. Source confirms the hook thread starts asynchronously with no readiness signal; the probe now allows a 500 ms settling period, which does not prove readiness or diagnose the miss. This tests only E1(a), not provenance. See
[operator handoff](INTERACTIVE.md) for interactive steps and remaining rows.

## (f) Provenance — upstream public event cannot distinguish sources

- `handy-keys/src/types/hotkey.rs`: `HotkeyEvent` has only `id` and `state`; `KeyEvent` has modifier/key/down/changed-modifier, but no provenance.
- `platform/windows/listener.rs`: the low-level hook emits `KeyEvent` with `is_key_down == false` on the physical release path. Session/power transitions and modifier reconciliation can also emit that shape via `platform/state.rs::release_events`. `manager.rs::ManagerState::process_event` emits the same `HotkeyState::Released` from both paths.
- Consequently, assigning `Hook` merely because the application's hotkey manager reports `Released` is unsafe. With the original ABI those releases must be `Unknown`, which cancels rather than submitting text. No claim that the original ABI provides a usable normal Windows dictation path.
- Candidate narrow vendor patch: stamp provenance at the low-level hook and at each synthetic producer; propagate it through `KeyEvent` to `HotkeyEvent`. Separate injected edges from physical edges (only allow equivalence in the dedicated experiment). Validate both real and synthetic producers before using this mapping in the app. No patch or ordered Windows evidence yet.

## Measurement matrix

| Case                                | Status                                                     | Evidence needed                                                                                                                  |
| ----------------------------------- | ---------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| a — extended right Alt injection    | Hosted observed both edges once; another run received none | See [probe instructions](probe/README.md); Windows manager must observe pressed/released. This cannot establish edge provenance. |
| b — lock vs synthetic release order | Pending interactive Windows                                | Timestamp both original producers; test both event orderings using a controlled event source                                     |
| c — power broadcasts                | Pending Windows                                            | Timestamp suspend/resume messages and record power model                                                                         |
| d — elevated foreground             | Pending interactive Windows                                | Observe right Alt down/up, no inference from Linux                                                                               |
| e — desktop status                  | Pending interactive Windows                                | Record failure/non-Default/locked for lock and consent desktop                                                                   |
| f — source fields                   | Source inspection only                                     | See above; validate patched provenance separately                                                                                |
| g — notification delayed or lost    | Core logic tested, pending app pipeline/Windows            | No history, no paste, next session works                                                                                         |
| h — interrupt after commit          | Pending app pipeline/Windows                               | Prevent insertion into unsafe/changed target, retain committed history, report not inserted                                      |
| i — stream close after cancel       | Pending app pipeline/Windows                               | Observe actual closure before next session; include reconnect/unlock/resume                                                      |
| j — desktop query vs interrupt      | Core lock ordering tested, pending app pipeline/Windows    | Observe history count and emitted keys, not just pure gate result                                                                |
