Add-Type @"
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public class WinEnum {
  public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc cb, IntPtr lParam);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder sb, int max);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder sb, int max);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  public static List<string> List() {
    var res = new List<string>();
    var fg = GetForegroundWindow();
    EnumWindows((h, l) => {
      var sb = new StringBuilder(256); GetWindowText(h, sb, 256);
      var cn = new StringBuilder(256); GetClassName(h, cn, 256);
      uint pid; GetWindowThreadProcessId(h, out pid);
      if (IsWindowVisible(h) || h == fg) {
        string title = sb.ToString();
        if (title.Length > 0 || h == fg) res.Add((h==fg?"[FG] ":"") + pid + " | " + h.ToInt64() + " | " + cn + " | " + title);
      }
      return true;
    }, IntPtr.Zero);
    return res;
  }
}
"@
[WinEnum]::List() | ForEach-Object { $_ }
