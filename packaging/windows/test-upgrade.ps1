# Installs the MSI `cargo xtask package --format msi` made, then another build of the same version
# over it, and uninstalls. A release candidate and its final release have the same MSI version
# (`msi_version`), so the second must replace the first and not stand beside it (issue #108).
#
# For a throwaway machine (CI): it installs and removes rawDAWg for all users, and needs an
# administrator. It refuses to run where rawDAWg is installed.
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$out = Join-Path $root 'target/package'
$work = Join-Path $root 'target/msi-upgrade'
$installed = Join-Path $env:ProgramFiles 'rawDAWg'

function Assert($ok, $what) {
    if (-not $ok) { throw "FAILED: $what" }
    Write-Host "ok: $what"
}

# what Settings > Apps lists
function Get-Listed {
    @(Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' | Where-Object { $_.PSObject.Properties['DisplayName'] -and $_.DisplayName -eq 'rawDAWg' })
}

function Invoke-Msi($what, $arguments) {
    $log = Join-Path $work "$what.log"
    $p = Start-Process msiexec.exe -ArgumentList "$arguments /qn /norestart /l*v `"$log`"" -Wait -PassThru
    if ($p.ExitCode -ne 0) {
        Get-Content $log -Tail 60 | Write-Host
        throw "FAILED: $what, msiexec exit code $($p.ExitCode)"
    }
}

Assert (@(Get-Listed).Count -eq 0 -and -not (Test-Path $installed)) 'rawDAWg is not installed yet'
$first = @(Get-ChildItem $out -Filter 'rawdawg-*-x86_64.msi')
Assert ($first.Count -eq 1) 'one MSI was packaged'
$version = $first[0].Name -replace '^rawdawg-(\d+\.\d+\.\d+).*$', '$1'

# the later build: the same version and definition, another user guide
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
$payload = Join-Path $work 'payload'
New-Item $work -ItemType Directory | Out-Null
Copy-Item (Join-Path $out 'windows-payload') $payload -Recurse
$mark = 'The later build of the same version.'
Add-Content (Join-Path $payload 'docs/USER_GUIDE.md') $mark
$second = Join-Path $work 'later.msi'
wix build -arch x64 -o $second -d "Payload=$payload" -d "Version=$version" (Join-Path $PSScriptRoot 'rawdawg.wxs')
if ($LASTEXITCODE -ne 0) { throw "FAILED: wix exit code $LASTEXITCODE" }

$guide = Join-Path $installed 'docs/USER_GUIDE.md'
Invoke-Msi 'install' "/i `"$($first[0].FullName)`""
$before = @(Get-Listed)
Assert ($before.Count -eq 1) "the first build is installed: $($before.DisplayVersion)"
Assert (-not (Select-String $guide -Pattern $mark -SimpleMatch -Quiet)) 'with its own files'

Invoke-Msi 'install-later' "/i `"$second`""
$after = @(Get-Listed)
Assert ($after.Count -eq 1) "one rawDAWg is listed after the later build of the same version ($($after.Count) found)"
Assert ($after[0].DisplayVersion -eq $before[0].DisplayVersion) "both are version $version for Windows"
Assert ($after[0].PSChildName -ne $before[0].PSChildName) 'it is the later one'
Assert (Select-String $guide -Pattern $mark -SimpleMatch -Quiet) 'with the later files'
$exe = Join-Path $installed 'rawdawg.exe'
$plugins = @((Join-Path $env:CommonProgramFiles 'CLAP/rawDAWg.clap'), (Join-Path $env:CommonProgramFiles 'VST3/rawDAWg.vst3/Contents/x86_64-win/rawDAWg.vst3'))
Assert ((Test-Path $exe) -and -not ($plugins | Where-Object { -not (Test-Path $_) })) 'the program and both plugins are there'
# piped: PowerShell does not wait for a GUI program otherwise, nor take its output (ADR 0026)
$reported = (& $exe --version | Out-String).Trim()
Assert ($LASTEXITCODE -eq 0) "the program runs: $reported"

Invoke-Msi 'uninstall' "/x $($after[0].PSChildName)"
Assert (@(Get-Listed).Count -eq 0) 'none is listed after uninstalling'
Assert (-not (@($exe) + $plugins | Where-Object { Test-Path $_ })) 'and the program and plugins are gone'
