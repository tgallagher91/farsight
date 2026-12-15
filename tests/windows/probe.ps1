# Prints what kind of Windows machine the job runs on. Changes nothing.
$ErrorActionPreference = 'Continue'
Add-Type -Namespace Probe -Name Native -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
[DllImport("user32.dll", SetLastError = true)] public static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern bool GetUserObjectInformationW(IntPtr obj, int index, System.Text.StringBuilder info, int len, out int needed);
[DllImport("user32.dll")] public static extern IntPtr GetProcessWindowStation();
[DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
'@

function Show($name, $value) { '{0,-28} {1}' -f $name, ($value -join ' | ') }
function ObjName($h) {
    $sb = New-Object System.Text.StringBuilder 256; $n = 0
    if ([Probe.Native]::GetUserObjectInformationW($h, 2, $sb, 512, [ref]$n)) { $sb.ToString() } else { "error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }
}

$os = Get-CimInstance Win32_OperatingSystem
Show 'Windows' "$($os.Caption) $($os.Version) build $($os.BuildNumber), UBR $((Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion').UBR)"
Show 'Processors' "$((Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors) logical, $([math]::Round($os.TotalVisibleMemorySize / 1MB, 1)) GiB"
Show 'Job session' (Get-Process -Id $PID).SessionId
Show 'Console session' ([Probe.Native]::WTSGetActiveConsoleSessionId())
Show 'Window station' (ObjName ([Probe.Native]::GetProcessWindowStation()))
$d = [Probe.Native]::OpenInputDesktop(0, $false, 0x0100)
Show 'Input desktop' $(if ($d -ne [IntPtr]::Zero) { ObjName $d } else { "cannot open: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" })
Show 'Screen (metrics)' "$([Probe.Native]::GetSystemMetrics(0))x$([Probe.Native]::GetSystemMetrics(1)), monitors $([Probe.Native]::GetSystemMetrics(80))"
Show 'User' "$(whoami)"
Show 'Integrity' ((whoami /groups | Select-String 'Mandatory Label') -replace '\s{2,}.*', '')
Show 'Account' "SID $([Security.Principal.WindowsIdentity]::GetCurrent().User), FilterAdministratorToken=$((Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System').FilterAdministratorToken), ConsentPromptBehaviorUser=$((Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System').ConsentPromptBehaviorUser)"
Show 'Admin token' ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$uac = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
Show 'UAC' "EnableLUA=$($uac.EnableLUA) ConsentPromptBehaviorAdmin=$($uac.ConsentPromptBehaviorAdmin) PromptOnSecureDesktop=$($uac.PromptOnSecureDesktop) SoftwareSASGeneration=$($uac.SoftwareSASGeneration)"
$wl = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
Show 'Autologon' "AutoAdminLogon=$($wl.AutoAdminLogon) DefaultUserName=$($wl.DefaultUserName)"
Show 'Video' ((Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) $($_.CurrentHorizontalResolution)x$($_.CurrentVerticalResolution)" }))
Show 'Edge' ((Get-Item 'C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe' -ErrorAction SilentlyContinue).VersionInfo.ProductVersion)
Show 'Chrome' ((Get-Item 'C:\Program Files\Google\Chrome\Application\chrome.exe' -ErrorAction SilentlyContinue).VersionInfo.ProductVersion)
Show 'Node' (node --version)
''
'Sessions (qwinsta):'
qwinsta 2>&1
''
'Logged-on users (quser):'
quser 2>&1
''
'Interactive processes:'
Get-Process explorer, winlogon, LogonUI, dwm, Runner.Listener, Runner.Worker, provisioner -ErrorAction SilentlyContinue |
    Format-Table Name, Id, SessionId -AutoSize | Out-String
'Job process ancestry:'
$p = Get-CimInstance Win32_Process -Filter "ProcessId=$PID"
# A parent id can be reused by a later process, so stop at a repeat.
$seen = @{}
while ($p -and -not $seen[$p.ProcessId]) {
    $seen[$p.ProcessId] = 1
    $owner = Invoke-CimMethod -InputObject $p -MethodName GetOwner -ErrorAction SilentlyContinue
    '  {0} ({1}) session {2} as {3}\{4}' -f $p.Name, $p.ProcessId, $p.SessionId, $owner.Domain, $owner.User
    $p = Get-CimInstance Win32_Process -Filter "ProcessId=$($p.ParentProcessId)" -ErrorAction SilentlyContinue
}
''
'Runner services:'
Get-CimInstance Win32_Service | Where-Object { $_.Name -match 'runner|actions' } | Format-Table Name, State, StartName -AutoSize | Out-String
