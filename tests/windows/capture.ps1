# selftest-capture on the real screen: frames must arrive and must not all be black.
$ErrorActionPreference = 'Stop'
$out = & "$PSScriptRoot\..\..\dist\farsight.exe" selftest-capture | Out-String
$code = $LASTEXITCODE
"exit $code`n$out"
if ($code -ne 0) { throw "selftest-capture exited with $code" }
if ($out -notmatch 'frames (\d+) in') { throw 'no frame count in the output' }
if ([int]$Matches[1] -lt 1) { throw 'no frames' }
if ($out -notmatch 'non-black ([\d.]+)%') { throw 'no non-black share in the output' }
if ([double]$Matches[1] -lt 1) { throw "frames are black ($($Matches[1])% lit)" }
