# E1 — Windows hotkey release provenance

Baseline: Shengxie `b7cd0d539b4e3783a4c013dae177dbb748764aca`, `handy-keys` 0.3.5 as pinned in `src-tauri/Cargo.lock`. Evidence combines source inspection, a Linux-to-Windows compile check, and hosted Windows injection runs. No microphone capture or physical-machine run was performed.
Hosted runs on `windows-latest` (`win25-vs2026`), injected extended `VK_RMENU` down/up only:

- Before the cleanup change: run [48122574603](https://github.com/Anjouhhh/shengxie/actions/runs/48122574603), PR #3 head `8aef282d9408f28663b5a40d9ae44c589baa9292`, checkout `8d3d568b2b7e1c4948b6106f858966b1bc76f70d` (PR merge ref; same tree `21ec39e6900f8e7eb72f6df52189e95392f26f5c`). Both `SendInput` calls returned `1`; the manager read `Pressed` then `Released`; `probe_exit=0`. First run with the 500 ms settling delay. Raw log: artifact `e1-a-hosted` of that run (a copy with SHA-256 is kept outside the repo in the team's T2 delivery folder).
- Cleanup revision: [48182900513](https://github.com/Anjouhhh/shengxie/actions/runs/48182900513) (`f1e4be1`, checkout `18d3a93`; the checkout has the same tree as `f1e4be1`, `447a9f35`, which differs from `8aef282`'s tree above) read both edges with the same probe output shape.
- Earlier, without the settling delay: [48121902099](https://github.com/Anjouhhh/shengxie/actions/runs/48121902099) (`4abb508`, checkout `47b284f`) and [48122481601](https://github.com/Anjouhhh/shengxie/actions/runs/48122481601) (`4f1163d`, checkout `0948e1e5`) also read both edges.
- Failure kept on record: [48122322508](https://github.com/Anjouhhh/shengxie/actions/runs/48122322508) (`a39c5d3`, without the settling delay) accepted both injections but the manager read no events.

`handy-keys` starts its hook thread asynchronously with no readiness signal. The probe waits 500 ms before injecting; this is a settling delay, not a readiness check, and it has not been shown to fix the race or to explain the failed run. Four passes in five runs, across different probe revisions, do not establish stability. These runs test only E1(a) (injected edges reach the manager); they do not establish release provenance or equivalence with a physical key. After an accepted key-down, the probe now sends key-up once more on any early exit or panic and logs the result; it cannot clean up if the process is killed. Hosted runs of this revision exercise only the normal path; the cleanup path itself has not been triggered on Windows. See
[operator handoff](INTERACTIVE.md) for interactive steps and remaining rows.

## (f) Provenance — upstream public event cannot distinguish sources

- `handy-keys/src/types/hotkey.rs`: `HotkeyEvent` has only `id` and `state`; `KeyEvent` has modifier/key/down/changed-modifier, but no provenance.
- `platform/windows/listener.rs`: the low-level hook emits `KeyEvent` with `is_key_down == false` on the physical release path. Session/power transitions and modifier reconciliation can also emit that shape via `platform/state.rs::release_events`. `manager.rs::ManagerState::process_event` emits the same `HotkeyState::Released` from both paths.
- Consequently, assigning `Hook` merely because the application's hotkey manager reports `Released` is unsafe. With the original ABI those releases must be `Unknown`, which cancels rather than submitting text. No claim that the original ABI provides a usable normal Windows dictation path.
- Candidate narrow vendor patch: stamp provenance at the low-level hook and at each synthetic producer; propagate it through `KeyEvent` to `HotkeyEvent`. Separate injected edges from physical edges (only allow equivalence in the dedicated experiment). Validate both real and synthetic producers before using this mapping in the app. No patch or ordered Windows evidence yet.

## Measurement matrix

| Case                                | Status                                                                | Evidence needed                                                                                                                  |
| ----------------------------------- | --------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| a — extended right Alt injection    | Hosted: both edges in four of five listed runs; one run received none | See [probe instructions](probe/README.md); Windows manager must observe pressed/released. This cannot establish edge provenance. |
| b — lock vs synthetic release order | Pending interactive Windows                                           | Timestamp both original producers; test both event orderings using a controlled event source                                     |
| c — power broadcasts                | Pending Windows                                                       | Timestamp suspend/resume messages and record power model                                                                         |
| d — elevated foreground             | Pending interactive Windows                                           | Observe right Alt down/up, no inference from Linux                                                                               |
| e — desktop status                  | Pending interactive Windows                                           | Record failure/non-Default/locked for lock and consent desktop                                                                   |
| f — source fields                   | Source inspection only                                                | See above; validate patched provenance separately                                                                                |
| g — notification delayed or lost    | Core logic tested, pending app pipeline/Windows                       | No history, no paste, next session works                                                                                         |
| h — interrupt after commit          | Pending app pipeline/Windows                                          | Prevent insertion into unsafe/changed target, retain committed history, report not inserted                                      |
| i — stream close after cancel       | Pending app pipeline/Windows                                          | Observe actual closure before next session; include reconnect/unlock/resume                                                      |
| j — desktop query vs interrupt      | Core lock ordering tested, pending app pipeline/Windows               | Observe history count and emitted keys, not just pure gate result                                                                |
