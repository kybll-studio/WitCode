param([long]$Hwnd, [string]$Path)
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public class WinPick {
  public delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr parent, EnumProc cb, IntPtr lParam);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder sb, int max);
  [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr hWnd, uint msg, IntPtr wParam, string lParam);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);
  public static long EditHwnd = 0;
  public static long ButtonHwnd = 0;
  public static void Find(IntPtr parent) {
    EnumChildWindows(parent, (h, l) => {
      var cn = new StringBuilder(128); GetClassName(h, cn, 128);
      int id = GetDlgCtrlID(h);
      if (IsWindowVisible(h) && cn.ToString() == "Edit" && id == 1152) EditHwnd = h.ToInt64();
      if (IsWindowVisible(h) && cn.ToString() == "Button" && id == 1) ButtonHwnd = h.ToInt64();
      return true;
    }, IntPtr.Zero);
  }
  public static void SetAndClick(string path) {
    Dispatch(path);
  }
  public static void Dispatch(string path) {
    SendMessage(new IntPtr(EditHwnd), 0x000C, IntPtr.Zero, path);
    System.Threading.Thread.Sleep(200);
    SendMessage(new IntPtr(ButtonHwnd), 0x00F5, IntPtr.Zero, IntPtr.Zero);
  }
}
"@
[WinPick]::Find([IntPtr]$Hwnd)
Write-Output "edit=$([WinPick]::EditHwnd) button=$([WinPick]::ButtonHwnd)"
if ([WinPick]::EditHwnd -ne 0 -and [WinPick]::ButtonHwnd -ne 0) {
  [WinPick]::Dispatch($Path)
  Write-Output "PICKED"
}
