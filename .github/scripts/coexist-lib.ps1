# Helpers for the Handy/Shengxie coexistence smoke in build.yml (plan T0b).
# Dot-source from a pwsh step. Evidence goes to $env:RUNNER_TEMP\coexist.

$CoexistDir = Join-Path $env:RUNNER_TEMP "coexist"
New-Item -ItemType Directory -Force -Path $CoexistDir | Out-Null
$HandyDataDirs = @(
  (Join-Path $env:APPDATA "com.pais.handy"),
  (Join-Path $env:LOCALAPPDATA "com.pais.handy")
)
$ShengxieDataDirs = @(
  (Join-Path $env:APPDATA "com.anjou.shengxie"),
  (Join-Path $env:LOCALAPPDATA "com.anjou.shengxie")
)
# Seconds an app must stay up to count as "started".
$StartupSeconds = 20

function Log([string]$msg) {
  $line = "[{0:HH:mm:ss}] {1}" -f (Get-Date), $msg
  Write-Host $line
  Add-Content -Path (Join-Path $CoexistDir "coexist.log") -Value $line
}

# Install dir and exe of a per-user NSIS install, by uninstall DisplayName.
function Get-AppInstall([string]$displayName, [string]$exeName) {
  $entry = Get-ChildItem "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall" |
    ForEach-Object { Get-ItemProperty $_.PSPath } |
    Where-Object { $_.DisplayName -eq $displayName } | Select-Object -First 1
  if (-not $entry) { throw "No HKCU uninstall entry with DisplayName '$displayName'" }
  $dir = if ($entry.InstallLocation) { $entry.InstallLocation.Trim('"') }
         else { Split-Path -Parent ($entry.UninstallString.Trim('"')) }
  $exe = Join-Path $dir $exeName
  if (-not (Test-Path $exe)) { throw "$exeName not found in $dir" }
  [pscustomobject]@{ Dir = $dir; Exe = $exe; DisplayVersion = $entry.DisplayVersion }
}

# Kill the given app processes plus any WebView2 helpers, then let file
# handles settle so snapshots are stable.
# Helper processes (e.g. the transcription worker) are matched by exe path.
function Stop-Apps([System.Diagnostics.Process[]]$procs, [string[]]$exes) {
  foreach ($p in $procs) {
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
  }
  Get-Process -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and ($exes -contains $_.Path) } |
    ForEach-Object { Log "stopping leftover $($_.Name) pid=$($_.Id)"; Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }
  Get-Process -Name "msedgewebview2" -ErrorAction SilentlyContinue |
    Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Seconds 5
}

function Assert-StartsTogether([hashtable[]]$apps) {
  $procs = @()
  foreach ($a in $apps) {
    $p = Start-Process -FilePath $a.Exe -PassThru
    Log "started $($a.Name) pid=$($p.Id)"
    $procs += $p
  }
  Start-Sleep -Seconds $StartupSeconds
  $failed = @()
  for ($i = 0; $i -lt $apps.Count; $i++) {
    $p = $procs[$i]
    $p.Refresh()
    if ($p.HasExited) {
      Log "$($apps[$i].Name) EXITED early, code $($p.ExitCode)"
      $failed += $apps[$i].Name
    } else {
      Log "$($apps[$i].Name) still running after ${StartupSeconds}s (pid=$($p.Id), path=$($p.Path))"
    }
  }
  Stop-Apps $procs @($apps | ForEach-Object { $_.Exe })
  if ($failed.Count -gt 0) { throw "Did not stay running: $($failed -join ', ')" }
}

function Assert-Starts([string]$name, [string]$exe) {
  Assert-StartsTogether @(@{ Name = $name; Exe = $exe })
}

# Relative path, size and SHA-256 of every file under the dirs (missing dirs
# are recorded as such), sorted, written to $CoexistDir\$file.
function Save-Snapshot([string[]]$dirs, [string]$file) {
  $lines = foreach ($d in $dirs) {
    if (-not (Test-Path $d)) { "MISSING`t$d"; continue }
    Get-ChildItem -LiteralPath $d -Recurse -File -Force | Sort-Object FullName | ForEach-Object {
      $h = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLower()
      "{0}`t{1}`t{2}" -f $_.FullName, $_.Length, $h
    }
  }
  $out = Join-Path $CoexistDir $file
  if (-not $lines) { $lines = @("EMPTY") }
  $lines | Set-Content -Path $out -Encoding utf8
  Log "snapshot $file : $(@($lines).Count) entries"
}

function Assert-SameSnapshot([string]$before, [string]$after) {
  $a = Get-Content (Join-Path $CoexistDir $before)
  $b = Get-Content (Join-Path $CoexistDir $after)
  $diff = Compare-Object -ReferenceObject $a -DifferenceObject $b
  if ($diff) {
    $diff | ForEach-Object { Log ("  {0} {1}" -f $_.SideIndicator, $_.InputObject) }
    throw "Snapshot changed: $before -> $after"
  }
  Log "unchanged: $before == $after"
}
