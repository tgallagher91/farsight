// A small helper for the Windows tests, built on the runner with the .NET Framework's csc.
//   testwin window LOG       A borderless window over the primary monitor in four known
//                            colours. Logs every key and mouse event on the desktop (low
//                            level hooks) and the characters it receives, as JSON lines.
//                            With "moving", a block crosses it and the time is drawn in it.
//   testwin find CLASS       Prints the top-level windows of that class as JSON.
//   testwin click X Y        Clicks there with the local mouse.
//   testwin desktop          Prints the name of the input desktop, or the error.
//   testwin send HWND MSG WP [LP]  Sends a window message and prints the result.
//   testwin post HWND MSG WP LP    Posts one and prints whether it was posted.
//   testwin readconsole FILE Writes the text of the console it runs in to FILE.
//   testwin clipowner        Prints the process that has the clipboard open, if any.
//   testwin hit X Y          Prints the window at that point: class, id, text, process.
//   testwin imagename PID    Prints the image path Windows reports for that process.
//   testwin release          Lets go of left Shift and the left mouse button locally.
//   testwin syscolor N       Prints GetSysColor(N) as R,G,B.
//   testwin launch ARGS...   As SYSTEM in session 0, as from a scheduled task: runs this
//                            program with ARGS as SYSTEM in the console session.
//   testwin foreground LOG   As SYSTEM in the console session: logs the input desktop and
//                            its foreground window, on every change, as JSON lines. Only
//                            SYSTEM can see the secure desktop.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Windows.Forms;

static class TestWin {
    delegate IntPtr HookProc(int code, IntPtr wp, IntPtr lp);
    delegate bool EnumProc(IntPtr h, IntPtr lp);
    [DllImport("user32.dll")] static extern IntPtr SetWindowsHookEx(int id, HookProc proc, IntPtr mod, uint thread);
    [DllImport("user32.dll")] static extern IntPtr CallNextHookEx(IntPtr h, int code, IntPtr wp, IntPtr lp);
    [DllImport("kernel32.dll")] static extern IntPtr GetModuleHandle(string name);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc proc, IntPtr lp);
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr h, EnumProc proc, IntPtr lp);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern int GetWindowLong(IntPtr h, int i);
    [DllImport("user32.dll")] static extern int GetDlgCtrlID(IntPtr h);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] static extern void mouse_event(uint f, int x, int y, int d, IntPtr e);
    [DllImport("user32.dll", SetLastError = true)] static extern IntPtr OpenInputDesktop(uint f, bool inherit, uint access);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern bool GetUserObjectInformation(IntPtr h, int i, StringBuilder s, int n, out int need);
    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern bool IsWindowEnabled(IntPtr h);
    [DllImport("user32.dll")] static extern IntPtr GetOpenClipboardWindow();
    [DllImport("user32.dll")] static extern IntPtr SendMessage(IntPtr h, uint msg, IntPtr wp, IntPtr lp);
    [DllImport("user32.dll", SetLastError = true)] static extern bool PostMessage(IntPtr h, uint msg, IntPtr wp, IntPtr lp);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern IntPtr CreateFile(string name, uint access, uint share, IntPtr sa, uint disposition, uint flags, IntPtr template);
    [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(POINT p);
    [DllImport("user32.dll")] static extern IntPtr GetAncestor(IntPtr h, uint flags);
    [DllImport("user32.dll")] static extern uint GetSysColor(int i);
    [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, IntPtr extra);
    [DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool QueryFullProcessImageName(IntPtr h, uint flags, StringBuilder s, ref uint n);
    [StructLayout(LayoutKind.Sequential)] struct POINT { public int X, Y; }
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool OpenProcessToken(IntPtr p, uint access, out IntPtr t);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool DuplicateTokenEx(IntPtr t, uint access, IntPtr sa, int level, int type, out IntPtr dup);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool SetTokenInformation(IntPtr t, int cls, ref uint v, int len);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool CreateProcessAsUser(IntPtr t, string app, string cmd, IntPtr pa, IntPtr ta, bool inherit, uint flags, IntPtr env, string dir, ref STARTUP si, out PROCINFO pi);
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct STARTUP {
        public int cb; public string reserved, desktop, title; public int x, y, w, h, cx, cy, fill, flags; public short show, r2; public IntPtr r3, stdin, stdout, stderr;
    }
    [StructLayout(LayoutKind.Sequential)] struct PROCINFO { public IntPtr process, thread; public int pid, tid; }
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool LookupPrivilegeValue(string sys, string name, out long luid);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool AdjustTokenPrivileges(IntPtr t, bool all, ref PRIV p, int len, IntPtr prev, IntPtr ret);
    [StructLayout(LayoutKind.Sequential, Pack = 4)] struct PRIV { public int count; public long luid; public int attr; }
    [DllImport("kernel32.dll")] static extern uint WTSGetActiveConsoleSessionId();
    [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
    [DllImport("user32.dll", SetLastError = true)] static extern bool SetThreadDesktop(IntPtr d);
    [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr d);
    [DllImport("kernel32.dll")] static extern bool GetConsoleScreenBufferInfo(IntPtr h, out CSBI info);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern bool ReadConsoleOutputCharacter(IntPtr h, StringBuilder s, uint len, uint coord, out uint read);
    [StructLayout(LayoutKind.Sequential)] struct CSBI { public short w, h, cx, cy, attr, l, t, r, b, mx, my; }

    [StructLayout(LayoutKind.Sequential)] struct RECT { public int L, T, R, B; }
    [StructLayout(LayoutKind.Sequential)] struct KBD { public uint vk, sc, flags, time; public IntPtr extra; }
    [StructLayout(LayoutKind.Sequential)] struct MSE { public int x, y; public uint data, flags, time; public IntPtr extra; }

    static StreamWriter log;
    static HookProc keyHook, mouseHook;

    static void Log(string json) {
        lock (log) { log.WriteLine(json); log.Flush(); }
    }

    [STAThread]
    static int Main(string[] a) {
        SetProcessDPIAware();
        switch (a.Length > 0 ? a[0] : "") {
            case "window": return Window(a[1], a.Length > 2 && a[2] == "moving");
            case "find": Console.WriteLine(Find(a[1])); return 0;
            case "click": return Click(int.Parse(a[1]), int.Parse(a[2]));
            case "desktop": Console.WriteLine(InputDesktop()); return 0;
            case "send":
                Console.WriteLine(SendMessage(new IntPtr(long.Parse(a[1])), uint.Parse(a[2]), new IntPtr(long.Parse(a[3])), new IntPtr(a.Length > 4 ? long.Parse(a[4]) : 0)).ToInt64());
                return 0;
            case "post": {
                bool ok = PostMessage(new IntPtr(long.Parse(a[1])), uint.Parse(a[2]), new IntPtr(long.Parse(a[3])), new IntPtr(long.Parse(a[4])));
                Console.WriteLine(ok ? "posted" : "error " + Marshal.GetLastWin32Error());
                return 0;
            }
            case "readconsole": return ReadConsole(a[1]);
            case "clipowner": {
                IntPtr h = GetOpenClipboardWindow();
                uint pid = 0;
                if (h != IntPtr.Zero) GetWindowThreadProcessId(h, out pid);
                Console.WriteLine(h == IntPtr.Zero ? "none" : pid + " " + Process.GetProcessById((int)pid).ProcessName);
                return 0;
            }
            case "hit": Console.WriteLine(Hit(int.Parse(a[1]), int.Parse(a[2]))); return 0;
            case "imagename": {
                // PROCESS_QUERY_LIMITED_INFORMATION
                IntPtr p = OpenProcess(0x1000, false, uint.Parse(a[1]));
                var s = new StringBuilder(1024);
                uint n = (uint)s.Capacity;
                Console.WriteLine(p != IntPtr.Zero && QueryFullProcessImageName(p, 0, s, ref n) ? s.ToString() : "error " + Marshal.GetLastWin32Error());
                return 0;
            }
            case "release":
                // Left Shift up (VK_LSHIFT, scan 0x2A, KEYEVENTF_KEYUP), left button up.
                keybd_event(0xA0, 0x2A, 2, IntPtr.Zero);
                mouse_event(4, 0, 0, 0, IntPtr.Zero);
                return 0;
            case "launch": return Launch(a);
            case "foreground": {
                // Off this STA thread: its COM window would keep SetThreadDesktop from working.
                var t = new System.Threading.Thread(() => Foreground(a[1]));
                t.SetApartmentState(System.Threading.ApartmentState.MTA);
                t.Start();
                t.Join();
                return 0;
            }
            case "syscolor": {
                uint c = GetSysColor(int.Parse(a[1]));
                Console.WriteLine("{0},{1},{2}", c & 0xff, (c >> 8) & 0xff, (c >> 16) & 0xff);
                return 0;
            }
            default: Console.Error.WriteLine("usage: testwin window LOG [moving] | find CLASS | click X Y | desktop | send HWND MSG WP [LP] | post HWND MSG WP LP | readconsole FILE | clipowner | hit X Y | imagename PID | release | syscolor N | launch ARGS | foreground LOG"); return 2;
        }
    }

    static int Window(string path, bool moving) {
        log = new StreamWriter(path, true, new UTF8Encoding(false));
        keyHook = (code, wp, lp) => {
            if (code >= 0) {
                var k = (KBD)Marshal.PtrToStructure(lp, typeof(KBD));
                Log(string.Format("{{\"t\":\"key\",\"vk\":{0},\"sc\":{1},\"ext\":{2},\"up\":{3},\"injected\":{4},\"ms\":{5}}}",
                    k.vk, k.sc, (k.flags & 1) != 0 ? "true" : "false", (k.flags & 0x80) != 0 ? "true" : "false",
                    (k.flags & 0x10) != 0 ? "true" : "false", Environment.TickCount));
            }
            return CallNextHookEx(IntPtr.Zero, code, wp, lp);
        };
        mouseHook = (code, wp, lp) => {
            if (code >= 0) {
                var m = (MSE)Marshal.PtrToStructure(lp, typeof(MSE));
                int msg = wp.ToInt32();
                string what;
                switch (msg) {
                    case 0x200: what = "move"; break;
                    case 0x201: what = "down 0"; break; case 0x202: what = "up 0"; break;
                    case 0x204: what = "down 2"; break; case 0x205: what = "up 2"; break;
                    case 0x207: what = "down 1"; break; case 0x208: what = "up 1"; break;
                    case 0x20B: what = "down " + ((m.data >> 16) == 1 ? 3 : 4); break;
                    case 0x20C: what = "up " + ((m.data >> 16) == 1 ? 3 : 4); break;
                    case 0x20A: what = "wheel " + (short)(m.data >> 16); break;
                    case 0x20E: what = "hwheel " + (short)(m.data >> 16); break;
                    default: what = "msg " + msg; break;
                }
                Log(string.Format("{{\"t\":\"mouse\",\"what\":\"{0}\",\"x\":{1},\"y\":{2},\"injected\":{3}}}",
                    what, m.x, m.y, (m.flags & 1) != 0 ? "true" : "false"));
            }
            return CallNextHookEx(IntPtr.Zero, code, wp, lp);
        };
        IntPtr mod = GetModuleHandle(null);
        if (SetWindowsHookEx(13, keyHook, mod, 0) == IntPtr.Zero || SetWindowsHookEx(14, mouseHook, mod, 0) == IntPtr.Zero)
            throw new Exception("SetWindowsHookEx failed");
        var f = new Canvas(moving);
        Log(string.Format("{{\"t\":\"ready\",\"pid\":{0}}}", Process.GetCurrentProcess().Id));
        Application.Run(f);
        return 0;
    }

    class Canvas : Form {
        readonly bool moving;
        int step;
        public Canvas(bool moving) {
            this.moving = moving;
            Text = "Farsight test window";
            FormBorderStyle = FormBorderStyle.None;
            StartPosition = FormStartPosition.Manual;
            Bounds = Screen.PrimaryScreen.Bounds;
            DoubleBuffered = true;
            if (moving) {
                var t = new Timer { Interval = 15 };
                t.Tick += (s, e) => { step++; Invalidate(); };
                t.Start();
            }
        }
        protected override void OnShown(EventArgs e) { Activate(); }
        protected override void OnPaint(PaintEventArgs e) {
            var g = e.Graphics;
            int w = ClientSize.Width, h = ClientSize.Height;
            g.FillRectangle(Brushes.Red, 0, 0, w / 2, h / 2);
            g.FillRectangle(new SolidBrush(Color.FromArgb(0, 255, 0)), w / 2, 0, w - w / 2, h / 2);
            g.FillRectangle(Brushes.Blue, 0, h / 2, w / 2, h - h / 2);
            g.FillRectangle(Brushes.White, w / 2, h / 2, w - w / 2, h - h / 2);
            if (!moving) return;
            // A block crossing the screen, and the low 24 bits of the time in ms at row
            // y 300: 48 cells of 16 px from x 96, each bit then its inverse.
            g.FillRectangle(Brushes.Black, (step * 8) % w, h / 2 - 100, 200, 200);
            uint t = (uint)(DateTime.UtcNow - new DateTime(1970, 1, 1)).TotalMilliseconds & 0xffffff;
            for (int i = 0; i < 48; i++) {
                bool bit = ((t >> (i % 24)) & 1) != 0;
                if (i >= 24) bit = !bit;
                g.FillRectangle(bit ? Brushes.White : Brushes.Black, 96 + i * 16, 296, 16, 16);
            }
        }
        protected override void WndProc(ref Message m) {
            // WM_CHAR, WM_SYSCHAR.
            if (log != null && (m.Msg == 0x102 || m.Msg == 0x106))
                // Key repeats that arrive faster than they are handled come as one message with a count.
                for (long i = 0; i < (m.LParam.ToInt64() & 0xffff); i++)
                    Log(string.Format("{{\"t\":\"char\",\"c\":{0}}}", m.WParam.ToInt64() & 0xffff));
            // WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP, with the repeat and previous state bits.
            if (log != null && m.Msg >= 0x100 && m.Msg <= 0x105 && m.Msg != 0x102)
                Log(string.Format("{{\"t\":\"wm\",\"msg\":{0},\"vk\":{1},\"lp\":{2}}}", m.Msg, m.WParam.ToInt64(), m.LParam.ToInt64() & 0xffffffff));
            base.WndProc(ref m);
        }
    }

    static string Text(IntPtr h) {
        var s = new StringBuilder(1024);
        GetWindowText(h, s, s.Capacity);
        return s.ToString().Replace("\\", "\\\\").Replace("\"", "\\\"").Replace("\r", "\\r").Replace("\n", "\\n");
    }

    static string Find(string cls) {
        var found = new List<string>();
        IntPtr fg = GetForegroundWindow();
        EnumWindows((h, _) => {
            var c = new StringBuilder(256);
            GetClassName(h, c, c.Capacity);
            if (c.ToString() != cls) return true;
            RECT r;
            GetWindowRect(h, out r);
            uint pid;
            GetWindowThreadProcessId(h, out pid);
            var kids = new List<string>();
            EnumChildWindows(h, (k, __) => {
                RECT kr;
                GetWindowRect(k, out kr);
                kids.Add(string.Format("{{\"id\":{0},\"text\":\"{1}\",\"rect\":[{2},{3},{4},{5}],\"visible\":{6},\"enabled\":{7}}}",
                    GetDlgCtrlID(k), Text(k), kr.L, kr.T, kr.R, kr.B, IsWindowVisible(k) ? "true" : "false", IsWindowEnabled(k) ? "true" : "false"));
                return true;
            }, IntPtr.Zero);
            found.Add(string.Format("{{\"hwnd\":{0},\"pid\":{1},\"text\":\"{2}\",\"rect\":[{3},{4},{5},{6}],\"visible\":{7},\"topmost\":{8},\"foreground\":{9},\"children\":[{10}]}}",
                h.ToInt64(), pid, Text(h), r.L, r.T, r.R, r.B, IsWindowVisible(h) ? "true" : "false",
                (GetWindowLong(h, -20) & 8) != 0 ? "true" : "false", h == fg ? "true" : "false", string.Join(",", kids)));
            return true;
        }, IntPtr.Zero);
        return "[" + string.Join(",", found) + "]";
    }

    static string Hit(int x, int y) {
        IntPtr h = WindowFromPoint(new POINT { X = x, Y = y });
        if (h == IntPtr.Zero) return "nothing";
        IntPtr root = GetAncestor(h, 2);
        var c = new StringBuilder(256);
        var rc = new StringBuilder(256);
        GetClassName(h, c, c.Capacity);
        GetClassName(root, rc, rc.Capacity);
        uint pid;
        GetWindowThreadProcessId(h, out pid);
        return string.Format("class {0} id {1} text \"{2}\" enabled {3} in {4} of pid {5} {6}", c, GetDlgCtrlID(h), Text(h),
            IsWindowEnabled(h), rc, pid, Process.GetProcessById((int)pid).ProcessName);
    }

    static int Click(int x, int y) {
        SetCursorPos(x, y);
        mouse_event(2, 0, 0, 0, IntPtr.Zero);
        mouse_event(4, 0, 0, 0, IntPtr.Zero);
        return 0;
    }

    static int ReadConsole(string file) {
        // GENERIC_READ | GENERIC_WRITE, shared, OPEN_EXISTING.
        IntPtr h = CreateFile("CONOUT$", 0xC0000000, 3, IntPtr.Zero, 3, 0, IntPtr.Zero);
        CSBI info;
        if (!GetConsoleScreenBufferInfo(h, out info)) return 1;
        var lines = new List<string>();
        for (short y = 0; y <= info.cy; y++) {
            var row = new StringBuilder(info.w);
            uint read;
            ReadConsoleOutputCharacter(h, row, (uint)info.w, (uint)(y << 16), out read);
            lines.Add(row.ToString(0, (int)read).TrimEnd());
        }
        File.WriteAllLines(file, lines.ToArray());
        return 0;
    }

    static string InputDesktop() {
        IntPtr d = OpenInputDesktop(0, false, 0x0100);
        if (d == IntPtr.Zero) return "error " + Marshal.GetLastWin32Error();
        var s = new StringBuilder(256);
        int need;
        GetUserObjectInformation(d, 2, s, 512, out need);
        return s.ToString();
    }

    // Needs SYSTEM's SeTcbPrivilege to move the token to another session.
    static int Launch(string[] a) {
        IntPtr own, dup;
        // TOKEN_ALL_ACCESS, SecurityImpersonation, TokenPrimary, TokenSessionId.
        uint session = WTSGetActiveConsoleSessionId();
        var si = new STARTUP { cb = Marshal.SizeOf(typeof(STARTUP)), desktop = "winsta0\\default" };
        PROCINFO pi;
        var args = new StringBuilder("\"" + Process.GetCurrentProcess().MainModule.FileName + "\"");
        for (int i = 1; i < a.Length; i++) args.Append(" \"" + a[i] + "\"");
        // CREATE_NO_WINDOW below.
        if (!OpenProcessToken(GetCurrentProcess(), 0xF01FF, out own)) { Console.Error.WriteLine("error " + Marshal.GetLastWin32Error()); return 1; }
        foreach (var p in new[] { "SeTcbPrivilege", "SeAssignPrimaryTokenPrivilege", "SeIncreaseQuotaPrivilege" }) {
            // SE_PRIVILEGE_ENABLED
            var tp = new PRIV { count = 1, attr = 2 };
            LookupPrivilegeValue(null, p, out tp.luid);
            AdjustTokenPrivileges(own, false, ref tp, Marshal.SizeOf(typeof(PRIV)), IntPtr.Zero, IntPtr.Zero);
        }
        if (!DuplicateTokenEx(own, 0xF01FF, IntPtr.Zero, 2, 1, out dup)
            || !SetTokenInformation(dup, 12, ref session, 4)
            || !CreateProcessAsUser(dup, null, args.ToString(), IntPtr.Zero, IntPtr.Zero, false, 0x08000000, IntPtr.Zero, null, ref si, out pi)) {
            Console.Error.WriteLine("error " + Marshal.GetLastWin32Error());
            return 1;
        }
        return 0;
    }

    static void Foreground(string path) {
        var w = new StreamWriter(path, true, new UTF8Encoding(false));
        string last = "";
        IntPtr cur = IntPtr.Zero;
        for (;; System.Threading.Thread.Sleep(20)) {
            // GENERIC_ALL
            IntPtr d = OpenInputDesktop(0, false, 0x10000000);
            if (d == IntPtr.Zero) continue;
            if (!SetThreadDesktop(d)) { CloseDesktop(d); continue; }
            if (cur != IntPtr.Zero) CloseDesktop(cur);
            cur = d;
            var name = new StringBuilder(256);
            int need;
            GetUserObjectInformation(d, 2, name, 512, out need);
            IntPtr h = GetForegroundWindow();
            var cls = new StringBuilder(256);
            GetClassName(h, cls, cls.Capacity);
            uint pid = 0;
            GetWindowThreadProcessId(h, out pid);
            string proc = "";
            try { proc = h == IntPtr.Zero ? "" : Process.GetProcessById((int)pid).ProcessName; } catch { }
            string line = string.Format("{{\"desktop\":\"{0}\",\"class\":\"{1}\",\"process\":\"{2}\"}}", name, cls.ToString().Replace("\\", "\\\\").Replace("\"", "\\\""), proc);
            if (line == last) continue;
            w.WriteLine(line);
            w.Flush();
            last = line;
        }
    }
}
