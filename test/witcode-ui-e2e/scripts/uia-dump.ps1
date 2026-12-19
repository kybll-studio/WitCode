param([long]$Hwnd)
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]$Hwnd)
$cond = [System.Windows.Automation.Condition]::TrueCondition
$all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)
$i = 0
foreach ($el in $all) {
  $c = $el.Current
  $ct = $c.ControlType.ProgrammaticName
  if ($ct -match "Edit|Button|ComboBox|Window") {
    Write-Output ("{0} | {1} | name='{2}' | aid='{3}' | auto='{4}'" -f $i, $ct, $c.Name, $c.AutomationId, $c.ClassName)
  }
  $i++
}
