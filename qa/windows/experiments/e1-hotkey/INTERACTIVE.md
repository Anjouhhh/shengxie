# E1 interactive Windows handoff (operator only)

Use the agreed Windows test machine, a blank local text file, and no sensitive
windows or input. Record the exact app and probe revisions, Windows build,
keyboard layout, power model (`powercfg /a`), and local vs remote session.
Do not change UAC settings, disable protection, or run on the user's machine
without Chief arranging the session.

For the current E1(a) probe, close Shengxie and Handy and open a blank scratch window.
From the repository root in non-elevated PowerShell 7 (`pwsh`):

```powershell
./qa/windows/experiments/e1-hotkey/record-right-alt.ps1 -Mode Injected
./qa/windows/experiments/e1-hotkey/record-right-alt.ps1 -Mode Operator
```

After the script prompts, focus the blank window.

The hosted workflow `.github/workflows/e1-hotkey.yml` runs only for pull requests
from the `t2-e1-hosted` branch; after merge it no longer triggers, so later
runs use the script above on an arranged machine.
Only the `Operator` run asks you to press and release the right Alt key once.
Logs print manager events for the registered binding, not typed text.
The timing is consumer timing, not proof of which producer fired first.

## Remaining cases (require instrumented app/probe, not yet executable)

Run each separately from a known idle state, with no private speech. Collect
actual source/event timestamps and generations, desktop result, recorder state,
history row delta and test-target edit delta, plus one subsequent positive run.
A missing event/log is an observation to report, never a pass by inference.

| Case | Operator action                                                                                                                | Capture / expected observation                                                                                       |
| ---- | ------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------- |
| b    | Hold right Alt, lock, then release; repeat with release just before lock                                                       | Source on key-up, timestamp of WTS lock, generation, actual ordering; no unsafe insertion                            |
| c    | During an active session suspend, then wake normally                                                                           | Suspend/resume and power model; record missing broadcasts separately                                                 |
| d    | Compare an ordinary and an already-elevated test window in foreground                                                          | Does the normal app see both edges? Record limitation if neither is received                                         |
| e    | Compare Default desktop with lock and the standard Windows consent prompt for a known local application; dismiss consent       | Query result/non-Default/failure; never approve an unknown prompt                                                    |
| f    | Compare ordinary physical release, test-injected release, lock-generated release and reconciliation after release while locked | Actual producer provenance must distinguish hook from synthesized; upstream manager `Released` alone is insufficient |
| g    | Use the test event source to delay/omit lock notification, then restore Default before the commit check                        | Synthetic or unknown release still cancels; no history or pasted text; next run succeeds                             |
| h    | Use the test barrier after commit, lock or change target, then release barrier                                                 | No insertion, already-written history retained when enabled, no false “cancelled” report                             |
| i    | Cancel while holding the hotkey (repeat unlock/reconnect/resume with a controlled source)                                      | Stream closes, original generation confirmed, no new capture starts early; cue is closure, not just an Idle label    |
| j    | Pause at the test barrier in the desktop query and race an event from the same generation                                      | Record ordering and whether history/keys were actually produced; no duplicate commit/cancel                          |

Hosted E1(a) is a simulated input measurement only and cannot substitute for
these rows. If a case cannot be run, leave it **pending interactive Windows**.
