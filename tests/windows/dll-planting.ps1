# DLL planting: a DLL put beside a downloaded farsight.exe must not load in place of the
# System32 one. For every DLL a running farsight.exe loads from System32, this plants a
# DLL of that name that has none of the expected exports beside the exe. If the loader
# took it, the process could not start. The same exe with its load configuration entry
# cleared must fail, or the test proves nothing.
$ErrorActionPreference = 'Stop'
Add-Type -Namespace Plant -Name Native -MemberDefinition '[DllImport("kernel32.dll")] public static extern uint SetErrorMode(uint mode);'
# No error box for a process that cannot load a DLL; child processes inherit this.
[void][Plant.Native]::SetErrorMode(0x8003)

$exe = (Resolve-Path "$PSScriptRoot\..\..\dist\farsight.exe").Path
$work = Join-Path $env:RUNNER_TEMP 'dll-planting'
Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work | Out-Null
$sys = [Environment]::SystemDirectory

function Run($file, $arguments) {
    $psi = [Diagnostics.ProcessStartInfo]::new($file, $arguments)
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $p = [Diagnostics.Process]::Start($psi)
    $out = $p.StandardOutput.ReadToEndAsync()
    $err = $p.StandardError.ReadToEndAsync()
    if (-not $p.WaitForExit(60000)) { $p.Kill(); throw "$file $arguments did not finish" }
    [pscustomobject]@{ Code = $p.ExitCode; Out = $out.Result + $err.Result }
}

# What a capturing farsight.exe loads from System32.
$psi = [Diagnostics.ProcessStartInfo]::new($exe, 'selftest-capture')
$psi.UseShellExecute = $false
$psi.RedirectStandardOutput = $true
$p = [Diagnostics.Process]::Start($psi)
Start-Sleep -Milliseconds 2000
$loaded = $p.Modules | Where-Object { (Split-Path $_.FileName) -eq $sys } | ForEach-Object { $_.ModuleName.ToLower() } | Sort-Object -Unique
$p.WaitForExit()
$known = (Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\KnownDLLs').GetValueNames() |
    ForEach-Object { (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\KnownDLLs').$_.ToLower() }
$names = $loaded | Where-Object { $_ -notin $known }
"farsight.exe loads $($loaded.Count) DLLs from System32; $($names.Count) are not listed as KnownDLLs:"
"  $($names -join ' ')"

# A real x64 DLL that farsight.exe does not load, so its exports match nothing it needs.
$bait = @('wer.dll', 'cabinet.dll', 'resutils.dll') | Where-Object { $_ -notin $loaded -and (Test-Path "$sys\$_") } | Select-Object -First 1
"Planted DLLs are copies of $bait."

# The same exe without the load configuration entry (data directory 10).
$unfixed = Join-Path $work 'unfixed.exe'
$b = [IO.File]::ReadAllBytes($exe)
$entry = [BitConverter]::ToInt32($b, 0x3c) + 24 + 112 + 10 * 8
if ([BitConverter]::ToUInt32($b, $entry) -eq 0) { throw 'dist\farsight.exe has no load configuration entry' }
[Array]::Clear($b, $entry, 8)
[IO.File]::WriteAllBytes($unfixed, $b)

$failed = @{ fixed = @(); unfixed = @() }
foreach ($name in $names) {
    foreach ($kind in 'fixed', 'unfixed') {
        $dir = Join-Path $work "$kind-$name"
        New-Item -ItemType Directory $dir | Out-Null
        Copy-Item (@{ fixed = $exe; unfixed = $unfixed }[$kind]) "$dir\farsight.exe"
        Copy-Item "$sys\$bait" "$dir\$name"
        $r = Run "$dir\farsight.exe" '--version'
        if ($r.Code -ne 0 -or $r.Out -notmatch '^farsight ') {
            $failed[$kind] += '{0} (exit {1:x8})' -f $name, $r.Code
        }
        Remove-Item -Recurse -Force $dir
    }
}
"Without the fix, these planted DLLs loaded: $($failed.unfixed -join ', ')"
"With the fix, these planted DLLs loaded: $($failed.fixed -join ', ')"

# Everything planted at once, while capturing, which loads more at run time.
$dir = Join-Path $work 'all'
New-Item -ItemType Directory $dir | Out-Null
Copy-Item $exe "$dir\farsight.exe"
$names | ForEach-Object { Copy-Item "$sys\$bait" "$dir\$_" }
$r = Run "$dir\farsight.exe" 'selftest-capture'
"All planted, capturing: exit $($r.Code): $($r.Out.Trim())"
Remove-Item -Recurse -Force $work

if ($failed.unfixed.Count -eq 0) { throw 'no planted DLL loaded even without the fix, so this test detects nothing' }
if ($failed.fixed.Count -ne 0) { throw "planted DLLs loaded: $($failed.fixed -join ', ')" }
if ($r.Code -ne 0 -or $r.Out -notmatch 'frames [1-9]') { throw 'capture failed with planted DLLs' }
