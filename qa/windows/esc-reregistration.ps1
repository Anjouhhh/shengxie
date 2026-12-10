# Hosted Windows input simulation, not physical-key validation. The locked
# global-hotkey Windows backend uses RegisterHotKey(..., MOD_NOREPEAT, ...).
# Use thread hotkeys and a different registration ID for every activation.
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Threading;

public static class EscReregistration {
    const uint NoRepeat = 0x4000;
    const byte Escape = 0x1b;
    const uint HotkeyMessage = 0x0312;
    [StructLayout(LayoutKind.Sequential)]
    struct Message {
        public IntPtr hwnd;
        public uint message;
        public UIntPtr wParam;
        public IntPtr lParam;
        public uint time;
        public int x, y;
        public uint privateValue;
    }
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool RegisterHotKey(IntPtr wnd, int id, uint modifiers, uint key);
    [DllImport("user32.dll", SetLastError = true)]
    static extern bool UnregisterHotKey(IntPtr wnd, int id);
    [DllImport("user32.dll")]
    static extern bool PeekMessageW(out Message msg, IntPtr wnd, uint min, uint max, uint remove);
    [DllImport("user32.dll")]
    static extern void keybd_event(byte virtualKey, byte scan, uint flags, UIntPtr extra);

    static void SetKey(bool down) { keybd_event(Escape, 0x01, down ? 0u : 2u, UIntPtr.Zero); }

    static void Observe(int id, bool expect, string label) {
        var timer = Stopwatch.StartNew();
        int count = 0;
        do {
            Message msg;
            while (PeekMessageW(out msg, IntPtr.Zero, HotkeyMessage, HotkeyMessage, 1)) {
                if (msg.wParam.ToUInt64() != (ulong)id)
                    throw new Exception("unexpected hotkey registration ID: " + msg.wParam);
                count++;
            }
            if (count > 0 && expect) break;
            Thread.Sleep(2);
        } while (timer.ElapsedMilliseconds < (expect ? 1500 : 200));
        Console.WriteLine("{0}: id={1}, WM_HOTKEY count={2}", label, id, count);
        if (count != (expect ? 1 : 0)) throw new Exception(label);
    }

    public static void Run() {
        int active = 0;
        Action<int, uint> register = (id, flags) => {
            if (!RegisterHotKey(IntPtr.Zero, id, flags, Escape)) throw new Win32Exception();
            active = id;
        };
        Action unregister = () => {
            if (!UnregisterHotKey(IntPtr.Zero, active)) throw new Win32Exception();
            active = 0;
        };
        try {
            SetKey(false);
            Observe(0, false, "initial release");
            // Positive control: the second down event really does reach the hotkey
            // subsystem as a repeat if repeat suppression is removed.
            register(1, 0);
            SetKey(true);
            Observe(1, true, "control: first down");
            unregister();
            register(6, 0);
            SetKey(true);
            Observe(6, true, "control: repeated down after registration changes");
            unregister();
            SetKey(false);
            Observe(0, false, "control cleanup");

            register(2, NoRepeat);
            SetKey(true);
            Observe(2, true, "first press, can discard B");
            unregister(); // A drained. The same button is still held down.
            register(3, NoRepeat);
            SetKey(true);
            Observe(3, false, "same hold after C re-registers");
            SetKey(false);
            SetKey(true);
            Observe(3, true, "release then fresh C cancel");
            unregister();

            SetKey(false); // Released during the unregistered gap.
            Observe(0, false, "release in unregistered gap");
            register(4, NoRepeat);
            SetKey(true);
            Observe(4, true, "first fresh press after gap release");
            unregister();
            SetKey(false);
            SetKey(true); // A new idle press belongs to the foreground, not dictation.
            Observe(0, false, "new press before re-registration");
            register(5, NoRepeat);
            SetKey(true);
            Observe(5, false, "idle press is still held after registration");
            SetKey(false);
            SetKey(true);
            Observe(5, true, "first fresh press after an idle hold");
        } finally {
            if (active != 0) UnregisterHotKey(IntPtr.Zero, active);
            SetKey(false);
        }
    }
}
'@
Write-Output "Hosted simulated Escape input; session=$([System.Diagnostics.Process]::GetCurrentProcess().SessionId) commit=$(git rev-parse HEAD)"
[EscReregistration]::Run()
