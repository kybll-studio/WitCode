param([long]$Hwnd)
Add-Type @"
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public class ChildEnum {
  public delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr parent, EnumProc cb, IntPtr lParam);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder sb, int max);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder sb, int max);
  [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr hWnd);
  public static List<string> List(IntPtr parent) {
    var res = new List<string>();
    EnumChildWindows(parent, (h, l) => {
      var sb = new StringBuilder(512); GetWindowText(h, sb, 512);
      var cn = new StringBuilder(256); GetClassName(h, cn, 256);
      res.Add(h.ToInt64() + " | parent=" + GetParent(h).ToInt64() + " | id=" + GetDlgCtrlID(h) + " | vis=" + IsWindowVisible(h) + " | " + cn + " | '" + sb + "'");
      return true;
    }, IntPtr.Zero);
    return res;
  }
}
"@
[ChildEnum]::List([IntPtr]$Hwnd) | ForEach-Object { $_ }
