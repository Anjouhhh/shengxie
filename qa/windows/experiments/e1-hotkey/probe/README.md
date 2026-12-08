# E1(a): extended right Alt measurement

Run on an ordinary interactive Windows desktop. Close Shengxie and Handy,
focus a blank scratch window, and keep physical keys released. Do not run this
while entering credentials or using programs with a global right-Alt binding.

From this directory in PowerShell:

```powershell
cargo run --locked -- --inject-right-alt 2>&1 | Tee-Object -FilePath e1-a.log
```

Record Windows version, whether the host is a CI runner/VM/reference PC, and
whether the test failed or observed exactly `Pressed` then `Released`. Keep
the original log. The printed timestamps are from when this process submits
or reads events, not timestamps from the hook or WTS. This test only records
injected input, never physical edges, desktop transitions, or stream closure.
