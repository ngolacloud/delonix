# Drives the Windows client against a real WSL2 guest. Exits 1 when a check fails.
param([Parameter(Mandatory)][string]$Bin, [string]$Engine)
$ErrorActionPreference = 'Continue'
$PSNativeCommandUseErrorActionPreference = $false
$Bin = (Resolve-Path $Bin).Path
$env:DELONIX_ROOT = Join-Path $env:RUNNER_TEMP 'dlx'
$script:failed = 0

# Every command has a limit, and a command that ENDED while its output stayed open
# is a verdict of its own: whoever captures that output waits forever.
# What is going on, on both sides, when a command does not end.
function Show-State {
  '    -- processes on Windows'
  Get-CimInstance Win32_Process -Filter "Name like '%wsl%' or Name like 'delonix%'" | ForEach-Object { "    $($_.ProcessId) <- $($_.ParentProcessId) $($_.CommandLine)" }
  foreach ($c in 'ps -eo pid,etimes,args --sort=etimes | grep -v "\[" | tail -n 25', 'systemctl is-system-running; systemctl list-jobs --no-pager; systemctl --failed --no-pager') {
    "    -- guest: $c"
    $j = Start-Job { param($c) wsl --distribution delonix-default --user root --exec sh -c $c 2>&1 | Out-String } -ArgumentList $c
    if (Wait-Job $j -Timeout 20) { (Receive-Job $j) -replace "`0", '' -split "`n" | ForEach-Object { "    $_" } } else { '    (no answer in 20 s)' }
    Remove-Job $j -Force
  }
}

function Run-Client([string[]]$Argv, [int]$Limit = 120, [bool]$Live = $false) {
  $i = [Diagnostics.ProcessStartInfo]::new($Bin)
  foreach ($a in $Argv) { $i.ArgumentList.Add($a) }
  $i.RedirectStandardOutput = $true; $i.RedirectStandardError = $true; $i.RedirectStandardInput = $true
  $i.WorkingDirectory = $PWD.Path
  $o = [Text.StringBuilder]::new(); $sync = [Collections.ArrayList]::Synchronized([Collections.ArrayList]::new())
  $p = [Diagnostics.Process]::new(); $p.StartInfo = $i
  [void]$p.Start(); $p.StandardInput.Close()
  $readers = @($p.StandardOutput, $p.StandardError) | ForEach-Object {
    [pscustomobject]@{ r = $_; b = [char[]]::new(4096); t = $null; open = $true }
  }
  $clock = [Diagnostics.Stopwatch]::StartNew(); $ended = $null
  while ($true) {
    foreach ($x in $readers) {
      if (-not $x.open) { continue }
      if ($null -eq $x.t) { $x.t = $x.r.ReadAsync($x.b, 0, 4096) }
      while ($x.open -and $x.t.IsCompleted) {
        $n = $x.t.Result
        if ($n -eq 0) { $x.open = $false } else { [void]$o.Append($x.b, 0, $n); if ($Live) { [Console]::Write(('[{0:n0}s] ' -f $clock.Elapsed.TotalSeconds) + [string]::new($x.b, 0, $n) + "`n") }; $x.t = $x.r.ReadAsync($x.b, 0, 4096) }
      }
    }
    $open = @($readers | Where-Object open).Count
    if ($p.HasExited -and $null -eq $ended) { $ended = $clock.Elapsed.TotalSeconds }
    if ($null -ne $ended -and ($open -eq 0 -or $clock.Elapsed.TotalSeconds - $ended -gt 5)) { break }
    if ($null -eq $ended -and $clock.Elapsed.TotalSeconds -gt $Limit) { Show-State | Out-Host; $p.Kill($true); break }
    Start-Sleep -Milliseconds 50
  }
  [pscustomobject]@{
    rc = if ($null -eq $ended) { 'timeout' } else { $p.ExitCode }
    out = $o.ToString() -replace "`0", ''; leaked = ($null -ne $ended -and $open -gt 0)
    secs = if ($null -eq $ended) { $Limit } else { $ended }
  }
}

function Check([string]$Name, $Want, [string]$Match, [string[]]$Argv, [int]$Limit = 120, [bool]$Live = $false) {
  $r = Run-Client $Argv $Limit $Live
  $ok = ("$($r.rc)" -eq "$Want") -and ((-not $Match) -or ($r.out -match $Match)) -and (-not $r.leaked)
  '{0} rc={1}/{2} {3:n1}s | {4}{5}' -f $(if ($ok) { 'PASS' } else { 'FAIL' }), $r.rc, $Want, $r.secs, $Name, $(if ($r.leaked) { ' (its output never closes)' })
  if (-not $ok) { $script:failed++; $r.out.TrimEnd() -split "`n" | Select-Object -Last 25 | ForEach-Object { "    $_" } }
  $script:ok = "$($r.rc)" -eq "$Want"
}

wsl --version *> $null
if ($LASTEXITCODE -ne 0) {
  'no WSL on this host: only the refusals are measured'
  Check 'doctor says WSL is missing' 69 'MISS\s+WSL' @('machine', 'doctor')
  Check 'init is refused' 69 'not installed|no .wsl.exe.' @('machine', 'init') 30
  if (Test-Path $env:DELONIX_ROOT) { 'FAIL init downloaded or wrote something first'; $script:failed++ } else { 'PASS init wrote nothing first' }
  "failed: $script:failed"
  exit [int]($script:failed -gt 0)
}
Check 'doctor' 0 '' @('machine', 'doctor')
Check 'no machine yet' 4 'no such machine' @('container', 'ls')
Check 'init --cpus is refused, WSL owns it' 1 'wslconfig' @('machine', 'init', '--cpus', '2')
Check 'init' 0 'is ready' @('machine', 'init') 300 $true
if (-not $script:ok) { 'the guest never came up: nothing after this can be measured'; exit 1 }
if ($Engine) {
  $e = (Resolve-Path $Engine).Path
  $e = '/mnt/' + $e.Substring(0, 1).ToLower() + $e.Substring(2).Replace('\', '/')
  Check 'the engine of this commit goes in' 0 '' @('machine', 'ssh', '--', 'sh', '-c', "install -m 0755 '$e' ~/.local/bin/delonix && ~/.local/bin/delonix --version")
}
Check 'init twice is a conflict' 5 'already exists' @('machine', 'init')
Check 'ls' 0 'Running' @('machine', 'ls')
Check 'status' 0 '' @('machine', 'status')
$img = 'docker.io/library/alpine:3.19'
Check 'pull' 0 '' @('pull', $img)
Check 'the engine sees what it needs' 0 '' @('system', 'info')
Check 'run' 0 'hello' @('container', 'run', '--rm', $img, 'echo', 'hello')
Check 'exit code' 42 '' @('container', 'run', '--rm', $img, 'sh', '-c', 'exit 42')
# Read in the guest: an ordinary container has no view of its own cgroup.
Check 'a container with limits' 0 '' @('container', 'run', '-d', '--name', 'lim', '-m', '128M', '--cpus', '0.5', $img, 'sleep', '300')
Check 'its limits reach the kernel' 0 '134217728\s+50000 100000' @('machine', 'ssh', '--', 'sh', '-c', 'cd /sys/fs/cgroup/user.slice/user-*.slice/user@*.service/dlx-containers/dlx-*/ && cat memory.max cpu.max')
Check 'and it goes' 0 '' @('container', 'rm', '-f', 'lim')
$share = Join-Path $env:RUNNER_TEMP 'share dir'
New-Item -ItemType Directory -Force $share | Out-Null
[IO.File]::WriteAllText((Join-Path $share 'f'), 'from-windows')
if (-not (Test-Path (Join-Path $share 'f'))) { 'FAIL the test could not write its own file'; $script:failed++ }
Check 'bind mount of a Windows directory' 0 'from-windows' @('container', 'run', '--rm', '-v', "${share}:/m", $img, 'cat', '/m/f')
Check 'named volume write' 0 '' @('container', 'run', '--rm', '-v', 'v1:/d', $img, 'sh', '-c', 'echo kept > /d/a')
Check 'web server up' 0 '' @('container', 'run', '-d', '--name', 'web', '-p', '18080:80', '--security-opt', 'seccomp=unconfined', 'docker.io/library/nginx:alpine')
$body = ''
foreach ($i in 1..20) { try { $body = (Invoke-WebRequest -UseBasicParsing -TimeoutSec 3 http://localhost:18080).Content; break } catch { Start-Sleep 1 } }
if ($body -match 'nginx') { 'PASS localhost:18080 answers on Windows' } else { 'FAIL localhost:18080 answers on Windows'; $script:failed++ }
$job = '/mnt/' + $PWD.Path.Substring(0, 1).ToLower() + $PWD.Path.Substring(2).Replace('\', '/') + '/examples/compute/job.yaml'
Check 'manifest' 0 '' @('stack', 'apply', '-f', $job)
Check 'network of our own' 0 '' @('network', 'create', 'n1')
Check 'a container on it' 0 '' @('container', 'run', '--rm', '--net', 'n1', $img, 'ip', 'addr', 'show', 'eth0')
Check 'stop' 0 'is stopped' @('machine', 'stop')
Check 'exec while stopped' 3 '' @('container', 'ls')
Check 'start' 0 'is ready' @('machine', 'start') 120 $true
Check 'volume survives a restart' 0 'kept' @('container', 'run', '--rm', '-v', 'v1:/d', $img, 'cat', '/d/a')
Check 'rm of a running machine is refused' 5 '' @('machine', 'rm')
Check 'rm --force' 0 'removed' @('machine', 'rm', '--force')
$left = (wsl --list --quiet | Out-String) -replace "`0", ''
if ($left -match 'delonix-default') { 'FAIL the distribution is gone'; $script:failed++ } else { 'PASS the distribution is gone' }
"failed: $script:failed"
exit [int]($script:failed -gt 0)
