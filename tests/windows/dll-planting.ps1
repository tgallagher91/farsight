# DLL planting: a DLL put beside a downloaded farsight.exe must not load in place of the
# System32 one. Four commands load what the agent needs: --version, a screen capture, an
# install that starts a TLS handshake with a listener that never answers it, and assist
# mode as a downloaded exe starts, which waits in its window for a server address. For
# each DLL that either build loads from System32 and that is not listed as a KnownDLL,
# and for each delay loaded one, the test plants a DLL of that name, with none of the
# expected exports, beside the exe. If the loader
# took it, the command could not run as it does without it. The agent built without
# its hardening (dist\unhardened) must fail this, or the test proves nothing.
$ErrorActionPreference = 'Stop'
Add-Type -Namespace Plant -Name Native -MemberDefinition '[DllImport("kernel32.dll")] public static extern uint SetErrorMode(uint mode);'
# No error box for a process that cannot load a DLL; child processes inherit this.
[void][Plant.Native]::SetErrorMode(0x8003)
# Accepts connections, waits 1.5 s and closes them: the TLS client gets no answer.
Add-Type -TypeDefinition @'
public static class Silent {
    public static int Listen() {
        var l = new System.Net.Sockets.TcpListener(System.Net.IPAddress.Loopback, 0);
        l.Start();
        new System.Threading.Thread(() => {
            for (;;) {
                var c = l.AcceptTcpClient();
                new System.Threading.Thread(() => { System.Threading.Thread.Sleep(1500); c.Close(); }).Start();
            }
        }) { IsBackground = true }.Start();
        return ((System.Net.IPEndPoint)l.LocalEndpoint).Port;
    }
}
'@

$root = (Resolve-Path "$PSScriptRoot\..\..").Path
$exes = @{ fixed = "$root\dist\farsight.exe"; unfixed = "$root\dist\unhardened\farsight.exe" }
$work = Join-Path $env:RUNNER_TEMP 'dll-planting'
Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work | Out-Null
$sys = [Environment]::SystemDirectory
$port = [Silent]::Listen()
$commands = [ordered]@{
    version = '--version'
    capture = 'selftest-capture'
    tls     = "install --server https://127.0.0.1:$port --token 0123456789abcdef0123456789abcdef"
    assist  = ''
}
if (Test-Path "$env:ProgramFiles\Farsight") { throw 'Farsight is already installed' }

# Runs a command; with $modules, also returns what it has loaded from System32 after 1 s.
function Run($file, $arguments, [switch]$modules) {
    $psi = [Diagnostics.ProcessStartInfo]::new($file, $arguments)
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $p = [Diagnostics.Process]::Start($psi)
    $out = $p.StandardOutput.ReadToEndAsync()
    $err = $p.StandardError.ReadToEndAsync()
    $loaded = @()
    if ($modules) {
        Start-Sleep -Milliseconds 1000
        # A command that has already finished, like --version, loads less than capture.
        if (-not $p.HasExited) {
            $loaded = $p.Modules | Where-Object { $_.FileName -and (Split-Path $_.FileName) -eq $sys } | ForEach-Object { $_.ModuleName.ToLower() }
        }
    }
    # Assist mode does not finish: still running after 3 s is its success.
    if (-not $arguments -and -not $p.WaitForExit(3000)) {
        $p.Kill()
        [void]$p.WaitForExit(10000)
        return [pscustomobject]@{ Code = 'running'; Out = ''; Loaded = $loaded }
    }
    if (-not $p.WaitForExit(60000)) { $p.Kill(); throw "$file $arguments did not finish" }
    [pscustomobject]@{ Code = "$($p.ExitCode)"; Out = ($out.Result + $err.Result).Trim(); Loaded = $loaded }
}

$known = $(
    $k = Get-Item 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\KnownDLLs'
    $k.GetValueNames() | ForEach-Object { $k.GetValue($_).ToLower() }
)
$base = @{}
$loaded = @()
foreach ($kind in 'fixed', 'unfixed') {
    $base[$kind] = @{}
    foreach ($c in $commands.Keys) {
        $r = Run $exes[$kind] $commands[$c] -modules
        $base[$kind][$c] = $r
        $loaded += $r.Loaded
        "$kind, $c, nothing planted: exit $($r.Code): $($r.Out -replace '\s+', ' ')"
    }
    $b = $base[$kind]
    if ($b.version.Code -ne 0 -or $b.capture.Out -notmatch 'frames [1-9]' -or $b.tls.Code -ne 1 -or $b.assist.Code -ne 'running') {
        throw "$kind farsight.exe does not run as expected with nothing planted"
    }
}
# Every name either build loaded, and every delay loaded one, whether or not these
# commands reached it.
$delayed = [regex]::Matches((Get-Content -Raw "$root\crates\agent\build.rs"), '\(\s*"(\w+)",\s*&\[') | ForEach-Object { "$($_.Groups[1].Value).dll" }
if ($delayed.Count -lt 5) { throw "found only $($delayed.Count) delay loaded DLLs in build.rs" }
$names = @($loaded) + @($delayed) | Sort-Object -Unique | Where-Object { $_ -notin $known }
"Planting $($names.Count) names that are not KnownDLLs: $($names -join ' ')"
# A real x64 DLL that the agent does not load, so its exports match nothing it needs.
$bait = @('wer.dll', 'cabinet.dll', 'resutils.dll') | Where-Object { $_ -notin $loaded -and (Test-Path "$sys\$_") } | Select-Object -First 1
$results = @{}
foreach ($kind in 'fixed', 'unfixed') {
    $results[$kind] = @()
    foreach ($name in $names) {
        $dir = Join-Path $work "$kind-$name"
        New-Item -ItemType Directory $dir | Out-Null
        Copy-Item $exes[$kind] "$dir\farsight.exe"
        Copy-Item "$sys\$bait" "$dir\$name"
        foreach ($c in $commands.Keys) {
            $r = Run "$dir\farsight.exe" $commands[$c]
            $b = $base[$kind][$c]
            # Capture timings vary; the other commands must say exactly what they said before.
            $same = $r.Code -eq $b.Code -and ($c -eq 'capture' -or $r.Out -eq $b.Out)
            if (-not $same) { $results[$kind] += '{0} in {1} (exit {2})' -f $name, $c, $r.Code }
        }
        Remove-Item -Recurse -Force $dir
    }
    "$kind farsight.exe took these planted DLLs (planted copies of $bait): $($results[$kind] -join ', ')"
}
Remove-Item -Recurse -Force $work
if (Test-Path "$env:ProgramFiles\Farsight") { throw 'the failing install changed something' }

if ($results.unfixed.Count -eq 0) { throw 'no planted DLL loaded even without the hardening, so this test detects nothing' }
if ($results.fixed.Count -ne 0) { throw "planted DLLs loaded: $($results.fixed -join ', ')" }
'No planted DLL loaded.'
