param([long]$Hwnd, [string]$Path)
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$AE = [System.Windows.Automation.AutomationElement]
$TS = [System.Windows.Automation.TreeScope]
$root = $AE::FromHandle([IntPtr]$Hwnd)
function FindById($parent, $id) {
  $cond = New-Object System.Windows.Automation.PropertyCondition($AE::AutomationIdProperty, $id)
  return $parent.FindFirst($TS::Descendants, $cond)
}
$folderPane = FindById $root "1090"
if (-not $folderPane) { Write-Output "NO_FOLDER_PANE"; exit 1 }
$editCond = New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, [System.Windows.Automation.ControlType]::Edit)
$edit = $folderPane.FindFirst($TS::Descendants, $editCond)
if (-not $edit) {
  Write-Output "NO_EDIT_IN_FOLDER_PANE; children:"
  $folderPane.FindAll($TS::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | ForEach-Object { $_.Current.ControlType.ProgrammaticName + " | " + $_.Current.Name + " | " + $_.Current.AutomationId }
  exit 1
}
$vp = $edit.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
$vp.SetValue($Path)
Start-Sleep -Milliseconds 300
# Click the select button (AutomationId 1)
$btn = FindById $root "1"
if (-not $btn) { Write-Output "NO_SELECT_BUTTON"; exit 1 }
$ip = $btn.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
$ip.Invoke()
Write-Output "PICKED $Path"
