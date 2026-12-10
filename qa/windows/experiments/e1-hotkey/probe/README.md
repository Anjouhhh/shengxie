# E1(a): extended right Alt measurement

See [interactive operator instructions](../INTERACTIVE.md). The dedicated
`windows-latest` job uses `--inject-right-alt` and records the return from
`SendInput` and the manager events it receives within a bounded interval.
The interactive wrapper also supports `--observe-right-alt`, asking the
operator to press and release right Alt once. Neither mode attributes the
manager edges to a specific hook or synthesized source. Event timestamps
refer to when the process reads the channel, not when Windows delivered a
hook or WTS event. No microphone or desktop transition is exercised here.
